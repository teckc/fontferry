use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use fontferry_core::{
    Activity, ActivityLevel, FontDefinition, FontFerryError, InstalledFont, ObservedFont, Result,
    StateRepository, UpdatePolicy, filesystem,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

#[derive(Debug)]
pub struct SqliteState {
    connection: Mutex<Connection>,
}

#[derive(Debug, Default)]
pub struct UserSources {
    pub stored_ids: Vec<String>,
    pub definitions: Vec<FontDefinition>,
    pub conflicting_ids: BTreeSet<String>,
    /// Startup diagnostics, not new activity rows on every launch.
    pub warnings: Vec<Activity>,
}

impl UserSources {
    /// Neither source may inherit an installation keyed only by the shared ID.
    pub fn merge_into(&mut self, catalog: &mut Vec<FontDefinition>) {
        catalog.retain(|font| !self.conflicting_ids.contains(&font.id));
        catalog.append(&mut self.definitions);
    }
}

impl SqliteState {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_evidence(
            path,
            &path.with_file_name("staging"),
            &path.with_file_name("backups"),
        )
    }

    pub fn open_app(paths: &crate::AppPaths) -> Result<Self> {
        Self::open_with_evidence(&paths.database(), &paths.staging, &paths.backups)
    }

    fn open_with_evidence(path: &Path, staging: &Path, backups: &Path) -> Result<Self> {
        let state_error = |e: std::io::Error| FontFerryError::State(e.to_string());
        let file = |p: &Path| -> Result<Option<u64>> {
            match filesystem::plain_metadata(p).map_err(state_error)? {
                None => Ok(None),
                Some(meta) if meta.is_file() => Ok(Some(meta.len())),
                Some(_) => Err(FontFerryError::State(
                    "expected an ordinary ledger file".into(),
                )),
            }
        };
        let mut pending = file(&path.with_file_name("font-operation.json"))?.is_some();
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            pending |= file(Path::new(&sidecar))?.is_some();
        }
        for directory in [staging, backups] {
            if filesystem::plain_metadata(directory)
                .map_err(state_error)?
                .is_some()
            {
                pending |= fs::read_dir(directory)
                    .map_err(state_error)?
                    .next()
                    .transpose()
                    .map_err(state_error)?
                    .is_some();
            }
        }
        let size = file(path)?;
        if pending && size.unwrap_or_default() == 0 {
            return Err(FontFerryError::State(
                "recovery evidence without a font ledger; preserve database, journal, staging and backups".into(),
            ));
        }
        // Missing ownership must not be mistaken for a committed uninstall.
        let flags = if pending {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        let connection = Connection::open_with_flags(path, flags).map_err(|error| {
            FontFerryError::State(format!(
                "cannot open font ledger; preserve database, journal and backups: {error}"
            ))
        })?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| FontFerryError::State(e.to_string()))?;
        if pending {
            let has_ledger: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='installed_fonts')",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| FontFerryError::State(error.to_string()))?;
            if !has_ledger {
                return Err(FontFerryError::State(
                    "recovery journal exists without an initialized font ledger; preserve all recovery data for repair".into(),
                ));
            }
            // Verify the columns recovery actually reads before any schema writes.
            // This is not an identity check for the ledger or its ownership records.
            connection
                .prepare("SELECT font_id, record_json FROM installed_fonts LIMIT 0")
                .map_err(|error| {
                    FontFerryError::State(format!(
                        "recovery ledger is not readable; preserve all recovery data: {error}"
                    ))
                })?;
        }
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        connection
            .execute_batch(
                r#"
                BEGIN IMMEDIATE;
                CREATE TABLE IF NOT EXISTS schema_migrations (
                  version INTEGER PRIMARY KEY
                );
                CREATE TABLE IF NOT EXISTS operation_receipts (
                  operation_id TEXT PRIMARY KEY,
                  journal_digest TEXT NOT NULL,
                  font_id TEXT NOT NULL,
                  after_json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS installed_fonts (
                  font_id TEXT PRIMARY KEY,
                  record_json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS license_acceptance (
                  font_id TEXT NOT NULL,
                  revision TEXT NOT NULL,
                  accepted_at TEXT NOT NULL,
                  PRIMARY KEY (font_id, revision)
                );
                CREATE TABLE IF NOT EXISTS activity (
                  id TEXT PRIMARY KEY,
                  font_id TEXT,
                  level TEXT NOT NULL,
                  message TEXT NOT NULL,
                  created_at TEXT NOT NULL,
                  activity_json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS settings (
                  key TEXT PRIMARY KEY,
                  value_json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS user_sources (
                  font_id TEXT PRIMARY KEY,
                  definition_json TEXT NOT NULL,
                  updated_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS catalog_cache (
                  cache_key TEXT PRIMARY KEY,
                  body BLOB NOT NULL,
                  signature TEXT NOT NULL,
                  verified_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS observed_fonts (
                  font_id TEXT PRIMARY KEY,
                  record_json TEXT NOT NULL
                );
                INSERT OR IGNORE INTO schema_migrations(version) VALUES (1);
                COMMIT;
                "#,
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    pub(crate) fn cached_catalog(&self) -> Result<Option<(Vec<u8>, String)>> {
        read_catalog_row(&*self.lock()?)
    }

    pub(crate) fn replace_catalog(
        &self,
        body: &[u8],
        signature: &str,
        check_current: impl FnOnce(&[u8], &str) -> Result<()>,
    ) -> Result<()> {
        // Compare and publish in one writer transaction, including across GUI processes.
        let mut connection = self.lock()?;
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| FontFerryError::State(e.to_string()))?;
        if let Some((previous, sig)) = read_catalog_row(&tx)? {
            check_current(&previous, &sig)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO catalog_cache(cache_key, body, signature, verified_at)
             VALUES ('remote-v1', ?1, ?2, ?3)",
            params![body, signature, time::OffsetDateTime::now_utc().to_string()],
        )
        .map_err(|e| FontFerryError::State(e.to_string()))?;
        tx.commit()
            .map_err(|e| FontFerryError::State(e.to_string()))
    }

    pub fn list_activity(&self, limit: usize) -> Result<Vec<Activity>> {
        let connection = self.lock()?;
        let mut statement = connection
            .prepare("SELECT activity_json FROM activity ORDER BY created_at DESC LIMIT ?1")
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        let rows = statement
            .query_map([limit.min(500) as i64], |row| row.get::<_, String>(0))
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        rows.map(|row| {
            let json = row.map_err(|error| FontFerryError::State(error.to_string()))?;
            serde_json::from_str(&json).map_err(|error| FontFerryError::State(error.to_string()))
        })
        .collect()
    }

    pub fn get_setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let connection = self.lock()?;
        let json: Option<String> = connection
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        json.map(|value| {
            serde_json::from_str(&value).map_err(|error| FontFerryError::State(error.to_string()))
        })
        .transpose()
    }

    pub fn set_setting<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let json = serde_json::to_string(value)
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        self.lock()?
            .execute(
                "INSERT INTO settings(key, value_json) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                params![key, json],
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(())
    }

    pub fn save_user_source(&self, definition: &fontferry_core::FontDefinition) -> Result<()> {
        definition.validate()?;
        let json = serde_json::to_string(definition)
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        let mut connection = self.lock()?;
        let transaction = connection
            .transaction()
            .map_err(|e| FontFerryError::State(e.to_string()))?;
        // A reused ID is not proof that the new source has the same license or versions.
        let error = |e: rusqlite::Error| FontFerryError::State(e.to_string());
        let changed: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM user_sources WHERE font_id=?1 AND definition_json<>?2)",
            params![definition.id, json], |row| row.get(0),
        ).map_err(error)?;
        if changed {
            for query in [
                "DELETE FROM observed_fonts WHERE font_id=?1",
                "DELETE FROM license_acceptance WHERE font_id=?1",
            ] {
                transaction
                    .execute(query, [&definition.id])
                    .map_err(error)?;
            }
            transaction.execute(
                "DELETE FROM settings WHERE key IN (
                    'update-status:'||?1,'update-policy:'||?1,'last-notified:'||?1,'release-cache:'||?1
                )", [&definition.id],
            ).map_err(error)?;
        }
        transaction
            .execute(
                "INSERT INTO user_sources(font_id, definition_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(font_id) DO UPDATE SET
                   definition_json = excluded.definition_json,
                   updated_at = excluded.updated_at",
                params![
                    definition.id,
                    json,
                    time::OffsetDateTime::now_utc().to_string()
                ],
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        transaction
            .commit()
            .map_err(|e| FontFerryError::State(e.to_string()))
    }

    pub fn load_user_sources(&self, catalog_ids: &BTreeSet<String>) -> Result<UserSources> {
        let connection = self.lock()?;
        let mut statement = connection
            .prepare("SELECT font_id, definition_json FROM user_sources ORDER BY font_id")
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        let sql_error = |error: rusqlite::Error| FontFerryError::State(error.to_string());
        let mut rows = statement.query([]).map_err(sql_error)?;
        let mut sources = UserSources::default();
        // A failed query is fatal; a bad definition must not hide other rows or prevent recovery.
        while let Some(row) = rows.next().map_err(sql_error)? {
            let id = row.get::<_, String>(0);
            if let Ok(key) = &id {
                sources.stored_ids.push(key.clone());
            }
            let mut decode = || -> Result<FontDefinition> {
                let id = id
                    .as_ref()
                    .map_err(|e| FontFerryError::State(e.to_string()))?;
                // The ledger key reserves the ID even if its definition no longer decodes.
                if catalog_ids.contains(id) {
                    sources.conflicting_ids.insert(id.clone());
                    return Err(FontFerryError::InvalidCatalog(
                        "来源 ID 与目录冲突；为避免误用历史安装记录，同 ID 的目录项也已隔离，冲突解决前暂停自动更新".into(),
                    ));
                }
                let json: String = row.get(1).map_err(sql_error)?;
                let definition: FontDefinition = serde_json::from_str(&json)
                    .map_err(|e| FontFerryError::InvalidCatalog(e.to_string()))?;
                if *id != definition.id {
                    return Err(FontFerryError::State(
                        "source ID does not match ledger key".into(),
                    ));
                }
                definition.validate()?;
                Ok(definition)
            };
            match decode() {
                Ok(definition) => sources.definitions.push(definition),
                Err(error) => {
                    let font_id = id.ok();
                    let label = font_id.as_deref().unwrap_or("<invalid ID>");
                    sources.warnings.push(Activity {
                        id: uuid::Uuid::new_v4().to_string(),
                        message: format!("自定义字体源 {label:?} 已跳过，原记录已保留：{error}"),
                        font_id,
                        level: ActivityLevel::Warning,
                        created_at: time::OffsetDateTime::now_utc(),
                    });
                }
            }
        }
        Ok(sources)
    }

    pub fn save_observed(&self, observed: &ObservedFont) -> Result<()> {
        let json = serde_json::to_string(observed)
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        self.lock()?
            .execute(
                "INSERT INTO observed_fonts(font_id, record_json) VALUES (?1, ?2)
                 ON CONFLICT(font_id) DO UPDATE SET record_json = excluded.record_json",
                params![observed.font_id, json],
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(())
    }

    pub fn save_scan_result(&self, mut observed: ObservedFont) -> Result<()> {
        if let Some(existing) = self.get_observed_sync(&observed.font_id)? {
            observed.manual_version = existing.manual_version;
        }
        self.save_observed(&observed)
    }

    pub fn set_observed_manual_version(
        &self,
        font_id: &str,
        version: Option<String>,
    ) -> Result<()> {
        let mut observed = self
            .get_observed_sync(font_id)?
            .unwrap_or_else(|| ObservedFont {
                font_id: font_id.to_owned(),
                detected_version: None,
                manual_version: None,
                observed_files: Vec::new(),
                scanned_at: time::OffsetDateTime::now_utc(),
            });
        observed.manual_version = version;
        self.save_observed(&observed)
    }

    fn get_observed_sync(&self, font_id: &str) -> Result<Option<ObservedFont>> {
        let connection = self.lock()?;
        let json: Option<String> = connection
            .query_row(
                "SELECT record_json FROM observed_fonts WHERE font_id = ?1",
                [font_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        json.map(|value| {
            serde_json::from_str(&value).map_err(|error| FontFerryError::State(error.to_string()))
        })
        .transpose()
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| FontFerryError::State("database mutex is poisoned".into()))
    }
}

fn read_catalog_row(connection: &Connection) -> Result<Option<(Vec<u8>, String)>> {
    connection
        .query_row(
            "SELECT substr(body, 1, ?1), substr(signature, 1, 1025)
         FROM catalog_cache WHERE cache_key = 'remote-v1'",
            [crate::catalog::MAX_CATALOG_BYTES as i64 + 1],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| FontFerryError::State(e.to_string()))
}

fn decode_installed(id: &str, json: &str) -> Result<InstalledFont> {
    let record: InstalledFont =
        serde_json::from_str(json).map_err(|e| FontFerryError::State(e.to_string()))?;
    if id != record.font_id || !fontferry_core::valid_font_id(id) {
        return Err(FontFerryError::State(
            "ownership ID does not match ledger key".into(),
        ));
    }
    Ok(record)
}

#[async_trait]
impl StateRepository for SqliteState {
    async fn policy(&self, font_id: &str) -> Result<UpdatePolicy> {
        Ok(self
            .get_setting(&format!("update-policy:{font_id}"))?
            .unwrap_or_default())
    }

    async fn set_policy(&self, font_id: &str, policy: UpdatePolicy) -> Result<()> {
        self.set_setting(&format!("update-policy:{font_id}"), &policy)
    }

    async fn commit_operation(
        &self,
        operation_id: &str,
        journal_digest: &str,
        font_id: &str,
        before: Option<&InstalledFont>,
        after: Option<&InstalledFont>,
    ) -> Result<()> {
        let error = |e: rusqlite::Error| FontFerryError::State(e.to_string());
        if operation_id.is_empty()
            || after.is_some_and(|r| r.font_id != font_id)
            || before.is_some_and(|r| r.font_id != font_id)
        {
            return Err(FontFerryError::State(
                "invalid operation receipt identity".into(),
            ));
        }
        let mut connection = self.lock()?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(error)?;
        let current: Option<String> = transaction
            .query_row(
                "SELECT record_json FROM installed_fonts WHERE font_id = ?1",
                [font_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(error)?;
        let current: Option<InstalledFont> = current
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| FontFerryError::State(e.to_string()))?;
        if current.as_ref() != before {
            return Err(FontFerryError::State(
                "ownership changed before commit; preserve recovery data".into(),
            ));
        }
        let after_json =
            serde_json::to_string(&after).map_err(|e| FontFerryError::State(e.to_string()))?;
        match after {
            Some(_) => {
                transaction.execute("INSERT INTO installed_fonts(font_id, record_json) VALUES (?1, ?2) ON CONFLICT(font_id) DO UPDATE SET record_json=excluded.record_json", params![font_id, after_json]).map_err(error)?;
            }
            None => {
                transaction
                    .execute("DELETE FROM installed_fonts WHERE font_id = ?1", [font_id])
                    .map_err(error)?;
            }
        }
        // Reinstalling the same catalog ID is a new grant, never an implicit opt-in.
        if before.is_none() || after.is_none() {
            transaction
                .execute(
                    "DELETE FROM settings WHERE key IN (?1, ?2)",
                    params![
                        format!("update-policy:{font_id}"),
                        format!("last-notified:{font_id}")
                    ],
                )
                .map_err(error)?;
        }
        transaction.execute("INSERT INTO operation_receipts(operation_id, journal_digest, font_id, after_json) VALUES (?1, ?2, ?3, ?4)", params![operation_id, journal_digest, font_id, after_json]).map_err(error)?;
        transaction.commit().map_err(error)
    }

    async fn has_operation_receipt(
        &self,
        operation_id: &str,
        journal_digest: &str,
        font_id: &str,
        after: Option<&InstalledFont>,
    ) -> Result<bool> {
        let connection = self.lock()?;
        let row: Option<(String, String, String)> = connection.query_row("SELECT journal_digest, font_id, after_json FROM operation_receipts WHERE operation_id = ?1", [operation_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(|e| FontFerryError::State(e.to_string()))?;
        let Some((digest, id, json)) = row else {
            return Ok(false);
        };
        let recorded: Option<InstalledFont> =
            serde_json::from_str(&json).map_err(|e| FontFerryError::State(e.to_string()))?;
        Ok(digest == journal_digest && id == font_id && recorded.as_ref() == after)
    }

    async fn list_installed(&self) -> Result<Vec<InstalledFont>> {
        let connection = self.lock()?;
        let mut statement = connection
            .prepare("SELECT font_id, record_json FROM installed_fonts ORDER BY font_id")
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        rows.map(|row| {
            let (id, json) = row.map_err(|error| FontFerryError::State(error.to_string()))?;
            decode_installed(&id, &json)
        })
        .collect()
    }

    async fn get_installed(&self, font_id: &str) -> Result<Option<InstalledFont>> {
        let connection = self.lock()?;
        let json: Option<String> = connection
            .query_row(
                "SELECT record_json FROM installed_fonts WHERE font_id = ?1",
                [font_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        json.map(|value| decode_installed(font_id, &value))
            .transpose()
    }

    async fn save_installed(&self, installed: &InstalledFont) -> Result<()> {
        let json = serde_json::to_string(installed)
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        self.lock()?
            .execute(
                "INSERT INTO installed_fonts(font_id, record_json) VALUES (?1, ?2)
                 ON CONFLICT(font_id) DO UPDATE SET record_json = excluded.record_json",
                params![installed.font_id, json],
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(())
    }

    async fn remove_installed(&self, font_id: &str) -> Result<()> {
        self.lock()?
            .execute("DELETE FROM installed_fonts WHERE font_id = ?1", [font_id])
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(())
    }

    async fn is_license_accepted(&self, font_id: &str, revision: &str) -> Result<bool> {
        let count: i64 = self
            .lock()?
            .query_row(
                "SELECT COUNT(*) FROM license_acceptance
                 WHERE font_id = ?1 AND revision = ?2",
                params![font_id, revision],
                |row| row.get(0),
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(count > 0)
    }

    async fn accept_license(&self, font_id: &str, revision: &str) -> Result<()> {
        self.lock()?
            .execute(
                "INSERT OR REPLACE INTO license_acceptance(font_id, revision, accepted_at)
                 VALUES (?1, ?2, ?3)",
                params![
                    font_id,
                    revision,
                    time::OffsetDateTime::now_utc().to_string()
                ],
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(())
    }

    async fn append_activity(&self, activity: &Activity) -> Result<()> {
        let json = serde_json::to_string(activity)
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        self.lock()?
            .execute(
                "INSERT INTO activity(id, font_id, level, message, created_at, activity_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    activity.id,
                    activity.font_id,
                    format!("{:?}", activity.level).to_ascii_lowercase(),
                    activity.message,
                    activity.created_at.to_string(),
                    json
                ],
            )
            .map_err(|error| FontFerryError::State(error.to_string()))?;
        Ok(())
    }

    async fn get_observed(&self, font_id: &str) -> Result<Option<ObservedFont>> {
        self.get_observed_sync(font_id)
    }
}

#[cfg(test)]
mod recovery_open_tests {
    use super::*;
    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn installed(root: &Path) -> InstalledFont {
        InstalledFont {
            font_id: "test-font".into(),
            version: "2.0".into(),
            variant_ids: vec!["regular".into()],
            installed_at: time::OffsetDateTime::UNIX_EPOCH,
            owned_files: vec![root.join("fonts").join("test-font-regular.ttf")],
            previous: Some(fontferry_core::RollbackSnapshot {
                version: "1.0".into(),
                variant_ids: vec!["bold".into()],
                backup_directory: root.join("backups").join("old"),
            }),
            manual_version: Some("2.1".into()),
        }
    }

    fn source(id: &str, repository: &str) -> String {
        serde_json::json!({
            "id": id, "name": "Sample", "description": "", "homepage": "https://example.org",
            "license": { "name": "Test", "url": "https://example.org/license",
                "revision": "1", "requiresAcceptance": false, "redistributionAllowed": true },
            "versionProvider": {"type": "githubRelease", "channel": "stable", "repository": repository},
            "deliveryPolicy": "notifyOnly"
        }).to_string()
    }

    #[tokio::test]
    async fn catalog_conflict_quarantines_historical_install_and_keeps_other_sources() -> TestResult
    {
        let root = tempfile::tempdir()?;
        let state = SqliteState::open(&root.path().join("fontferry.db"))?;
        let record = installed(root.path());
        state.save_installed(&record).await?;
        let custom = serde_json::from_str(&source(&record.font_id, "custom/font"))?;
        let other_custom = serde_json::from_str(&source("other-custom", "custom/other"))?;
        state.save_user_source(&custom)?;
        state.save_user_source(&other_custom)?;

        let mut remote: FontDefinition =
            serde_json::from_str(&source(&record.font_id, "new/font"))?;
        remote.delivery_policy = fontferry_core::DeliveryPolicy::AutoInstall;
        remote.artifact_provider = Some(fontferry_core::ArtifactProvider::GitHubAsset {
            repository: "new/font".into(),
        });
        remote.validate()?;
        let other_catalog: FontDefinition =
            serde_json::from_str(&source("other-catalog", "new/other"))?;
        let mut fonts = vec![remote, other_catalog.clone()];
        let catalog_ids = fonts.iter().map(|font| font.id.clone()).collect();
        let mut sources = state.load_user_sources(&catalog_ids)?;
        assert_eq!(
            sources.conflicting_ids,
            BTreeSet::from([record.font_id.clone()])
        );
        assert_eq!(sources.warnings.len(), 1);
        let warning = &sources.warnings[0];
        assert_eq!(warning.level, ActivityLevel::Warning);
        assert_eq!(warning.font_id.as_ref(), Some(&record.font_id));
        assert!(warning.message.contains(&record.font_id));
        assert!(warning.message.contains("冲突解决前暂停自动更新"));

        sources.merge_into(&mut fonts);
        assert_eq!(fonts, [other_catalog, other_custom]);
        assert_eq!(state.list_installed().await?, [record]);
        assert!(
            state
                .load_user_sources(&BTreeSet::new())?
                .definitions
                .contains(&custom)
        );
        Ok(())
    }

    #[tokio::test]
    async fn upgrade_preserves_invalid_sources_without_activating_them() -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        let connection = Connection::open(&database)?;
        connection.execute_batch(
            "CREATE TABLE installed_fonts (font_id TEXT PRIMARY KEY, record_json TEXT NOT NULL);
             CREATE TABLE user_sources (font_id TEXT PRIMARY KEY, definition_json TEXT NOT NULL,
                                        updated_at TEXT NOT NULL);",
        )?;
        let mut record = installed(root.path());
        record.previous = None;
        fs::create_dir(root.path().join("fonts"))?;
        let bytes = crate::test_support::font("Sample");
        fs::write(&record.owned_files[0], &bytes)?;
        connection.execute(
            "INSERT INTO installed_fonts VALUES (?1, ?2)",
            params![record.font_id, serde_json::to_string(&record)?],
        )?;
        let valid = source("test-font", "owner/repo");
        let invalid = source("legacy-font", "owner/repo/");
        for (id, json) in [("test-font", &valid), ("legacy-font", &invalid)] {
            connection.execute(
                "INSERT INTO user_sources VALUES (?1, ?2, 'original')",
                params![id, json],
            )?;
        }
        drop(connection);

        let state = SqliteState::open(&database)?;
        let sources = state.load_user_sources(&BTreeSet::new())?;
        assert_eq!(
            sources.definitions,
            [serde_json::from_str::<FontDefinition>(&valid)?]
        );
        assert_eq!(sources.warnings.len(), 1);
        let warning = &sources.warnings[0];
        assert_eq!(warning.font_id.as_deref(), Some("legacy-font"));
        assert!(warning.message.contains("owner/repository"));
        assert_eq!(fs::read(&record.owned_files[0])?, bytes);
        assert_eq!(state.list_installed().await?, [record]);
        assert!(
            state
                .save_user_source(&serde_json::from_str(&invalid)?)
                .is_err()
        );
        let preserved: (String, String) = state.lock()?.query_row(
            "SELECT definition_json, updated_at FROM user_sources WHERE font_id='legacy-font'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(preserved, (invalid, "original".into()));

        state.lock()?.execute(
            "INSERT INTO user_sources VALUES ('broken', '{', 'original')",
            [],
        )?;
        let sources = state.load_user_sources(&BTreeSet::from(["test-font".into()]))?;
        assert!(sources.definitions.is_empty());
        assert_eq!(sources.warnings.len(), 3);
        assert!(
            sources
                .warnings
                .iter()
                .any(|w| w.font_id.as_deref() == Some("test-font")
                    && w.message.contains("来源 ID 与目录冲突"))
        );
        let broken = BTreeSet::from(["broken".into()]);
        assert_eq!(state.load_user_sources(&broken)?.conflicting_ids, broken);
        Ok(())
    }

    #[test]
    fn missing_or_empty_ledger_preserves_sidecars_and_work_directories() -> TestResult {
        for name in [
            "fontferry.db-wal",
            "fontferry.db-shm",
            "fontferry.db-journal",
            "backups/entry",
            "staging/entry",
        ] {
            for exists in [false, true] {
                let root = tempfile::tempdir()?;
                let database = root.path().join("fontferry.db");
                let evidence = root.path().join(name);
                if exists {
                    fs::write(&database, [])?;
                }
                fs::create_dir_all(evidence.parent().ok_or("parent")?)?;
                fs::write(&evidence, b"retained")?;
                assert!(
                    SqliteState::open(&database).is_err(),
                    "{name} exists={exists}"
                );
                assert_eq!(fs::read(evidence)?, b"retained");
                assert_eq!(database.exists(), exists);
                if exists {
                    assert_eq!(fs::metadata(database)?.len(), 0);
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn replacing_a_source_clears_only_its_permissions_and_cached_versions() -> TestResult {
        let root = tempfile::tempdir()?;
        let state = SqliteState::open(&root.path().join("state.sqlite"))?;
        let mut definition =
            crate::parse_catalog(include_bytes!("../../../catalog/builtin/catalog.json"))?
                .fonts
                .remove(0);
        definition.id = "my-source".into();
        state.save_user_source(&definition)?;
        state.accept_license(&definition.id, "1").await?;
        state.set_observed_manual_version(&definition.id, Some("1.2".into()))?;
        state.set_setting("update-status:my-source", &"old")?;
        state.set_setting("update-status:other", &"keep")?;
        state.save_user_source(&definition)?;
        assert!(state.is_license_accepted(&definition.id, "1").await?);
        definition.homepage = url::Url::parse("https://example.org/changed")?;
        state.save_user_source(&definition)?;
        assert!(!state.is_license_accepted(&definition.id, "1").await?);
        assert!(state.get_observed(&definition.id).await?.is_none());
        assert!(
            state
                .get_setting::<String>("update-status:my-source")?
                .is_none()
        );
        assert_eq!(
            state
                .get_setting::<String>("update-status:other")?
                .as_deref(),
            Some("keep")
        );
        Ok(())
    }

    #[test]
    fn retained_snapshot_without_database_is_not_a_first_run() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("backups/previous"))?;
        let db = root.path().join("fontferry.db");
        assert!(SqliteState::open(&db).is_err());
        assert!(!db.exists());
        Ok(())
    }

    #[test]
    fn pending_journal_does_not_create_missing_database() -> TestResult {
        let root = tempfile::tempdir()?;
        let journal = root.path().join("font-operation.json");
        std::fs::write(&journal, b"recovery evidence")?;
        let database = root.path().join("fontferry.db");
        assert!(SqliteState::open(&database).is_err());
        assert!(!database.exists());
        assert_eq!(std::fs::read(journal)?, b"recovery evidence");
        Ok(())
    }

    #[test]
    fn pending_journal_rejects_empty_database_without_initializing_schema() -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        drop(Connection::open(&database)?);
        std::fs::write(root.path().join("font-operation.json"), b"evidence")?;
        assert!(SqliteState::open(&database).is_err());
        let connection = Connection::open(&database)?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_database_without_pending_journal_migrates_without_losing_ownership()
    -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        let connection = Connection::open(&database)?;
        connection.execute_batch(
            "CREATE TABLE installed_fonts (font_id TEXT PRIMARY KEY, record_json TEXT NOT NULL);",
        )?;
        let installed = InstalledFont {
            font_id: "legacy-font".into(),
            version: "1".into(),
            variant_ids: vec![],
            installed_at: time::OffsetDateTime::UNIX_EPOCH,
            owned_files: vec![],
            previous: None,
            manual_version: None,
        };
        connection.execute(
            "INSERT INTO installed_fonts VALUES (?1, ?2)",
            params![installed.font_id, serde_json::to_string(&installed)?],
        )?;
        drop(connection);
        let state = SqliteState::open(&database)?;
        state.set_setting("schedule-enabled", &true)?;
        assert_eq!(state.policy("legacy-font").await?, UpdatePolicy::Manual);
        state
            .set_policy("legacy-font", UpdatePolicy::Paused)
            .await?;
        drop(state);
        let state = SqliteState::open(&database)?;
        assert_eq!(
            state.get_installed(&installed.font_id).await?,
            Some(installed.clone())
        );
        assert_eq!(state.policy("legacy-font").await?, UpdatePolicy::Paused);
        assert_eq!(state.get_setting::<bool>("schedule-enabled")?, Some(true));
        state
            .commit_operation("uninstall", "digest", "legacy-font", Some(&installed), None)
            .await?;
        assert_eq!(state.policy("legacy-font").await?, UpdatePolicy::Manual);
        assert!(
            !state
                .has_operation_receipt("absent", "digest", "legacy-font", None)
                .await?
        );
        Ok(())
    }

    #[test]
    fn initialized_ledger_can_reopen_for_pending_recovery() -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        let state = SqliteState::open(&database)?;
        state.set_setting("update-channel", &"beta")?;
        drop(state);
        std::fs::write(root.path().join("font-operation.json"), b"evidence")?;
        let state = SqliteState::open(&database)?;
        assert_eq!(
            state.get_setting::<String>("update-channel")?,
            Some("beta".into())
        );
        Ok(())
    }

    #[test]
    fn corrupt_database_preserves_recovery_evidence() -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        let journal = root.path().join("font-operation.json");
        let backup = root.path().join("backups");
        std::fs::create_dir(&backup)?;
        std::fs::write(backup.join("font.ttf"), b"saved font")?;
        std::fs::write(&database, b"not a SQLite database")?;
        std::fs::write(&journal, b"recovery evidence")?;
        assert!(SqliteState::open(&database).is_err());
        assert_eq!(std::fs::read(database)?, b"not a SQLite database");
        assert_eq!(std::fs::read(journal)?, b"recovery evidence");
        assert_eq!(std::fs::read(backup.join("font.ttf"))?, b"saved font");
        Ok(())
    }

    #[test]
    fn wrong_ledger_columns_rejected_before_schema_initialization() -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        let connection = Connection::open(&database)?;
        connection.execute_batch("CREATE TABLE installed_fonts (unrelated TEXT);")?;
        std::fs::write(root.path().join("font-operation.json"), b"evidence")?;
        assert!(SqliteState::open(&database).is_err());
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[test]
    fn pending_recovery_reads_schema_and_ownership_from_live_wal() -> TestResult {
        let root = tempfile::tempdir()?;
        let database = root.path().join("fontferry.db");
        let writer = Connection::open(&database)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        writer.pragma_update(None, "wal_autocheckpoint", 0)?;
        writer.execute_batch(
            "CREATE TABLE installed_fonts (font_id TEXT PRIMARY KEY, record_json TEXT NOT NULL);
             INSERT INTO installed_fonts VALUES ('test-font', 'retained ownership');",
        )?;
        let wal = root.path().join("fontferry.db-wal");
        assert!(std::fs::metadata(wal)?.len() > 0);
        std::fs::write(root.path().join("font-operation.json"), b"evidence")?;
        // Keep the writer alive: dropping it could checkpoint and hide a WAL read bug.
        let state = SqliteState::open(&database)?;
        let retained: String = state.lock()?.query_row(
            "SELECT record_json FROM installed_fonts WHERE font_id='test-font'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(retained, "retained ownership");
        drop(state);
        drop(writer);
        Ok(())
    }
}
