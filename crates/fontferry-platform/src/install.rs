use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
};

use crate::AppPaths;
use async_trait::async_trait;
use fontferry_core::{
    FontDefinition, FontFerryError, FontInstaller, InstallOutcome, InstalledFont, PreparedFont,
    Result, RollbackSnapshot, StateRepository, filesystem,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct PlatformFontInstaller {
    paths: AppPaths,
    system: std::sync::Arc<dyn FontSystem>,
}

trait FontSystem: std::fmt::Debug + Send + Sync {
    fn check_ready(&self) -> Result<()> {
        Ok(())
    }
    fn directory(&self) -> Result<PathBuf>;
    fn check_conflicts(
        &self,
        _prepared: &[PreparedFont],
        _owned: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        Ok(())
    }
    fn copy(&self, source: &Path, target: &Path) -> Result<()> {
        copy_new(source, target)
    }
    fn register(&self, paths: &[PathBuf]) -> Result<()>;
    fn unregister(&self, paths: &[PathBuf]) -> Result<()>;
    fn refresh(&self) -> Result<()>;
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        fs::remove_file(path)
    }
}
#[derive(Debug)]
struct NativeFontSystem;
impl FontSystem for NativeFontSystem {
    fn check_ready(&self) -> Result<()> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            run(std::process::Command::new("fc-cache").arg("--version"))?;
        }
        Ok(())
    }
    fn directory(&self) -> Result<PathBuf> {
        platform::install_directory()
    }
    fn check_conflicts(&self, prepared: &[PreparedFont], owned: &BTreeSet<PathBuf>) -> Result<()> {
        let mut wanted = BTreeSet::new();
        for font in prepared {
            wanted.extend(crate::font::font_names(&font.path)?);
        }
        for root in crate::scan::font_directories()
            .into_iter()
            .filter(|root| root.is_dir())
        {
            for entry in walkdir::WalkDir::new(root).follow_links(false) {
                let entry = entry.map_err(|error| FontFerryError::Platform(error.to_string()))?;
                let path = entry.path();
                if !entry.file_type().is_file()
                    || !crate::font::is_font_path(path)
                    || owned.contains(path)
                {
                    continue;
                }
                if crate::font::font_names(path).is_ok_and(|names| !names.is_disjoint(&wanted)) {
                    let filename = entry.file_name().to_string_lossy();
                    return Err(FontFerryError::FontRejected(format!(
                        "系统中已有同名字体（{filename}）。请先在系统字体设置中处理冲突，再重试"
                    )));
                }
            }
        }
        Ok(())
    }
    fn register(&self, paths: &[PathBuf]) -> Result<()> {
        platform::register(paths)
    }
    fn unregister(&self, paths: &[PathBuf]) -> Result<()> {
        platform::unregister(paths)
    }
    fn refresh(&self) -> Result<()> {
        platform::refresh()
    }
}

/// Written before touching installed files; retained until all cleanup succeeds.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Operation {
    #[serde(default)]
    operation_id: Option<String>,
    font_id: String,
    version: Option<String>,
    old: Option<InstalledFont>,
    backup: Option<RollbackSnapshot>,
    old_hashes: BTreeMap<PathBuf, String>,
    target: BTreeMap<PathBuf, String>,
}

impl Operation {
    fn matches_target(&self, installed: Option<&InstalledFont>) -> bool {
        match (&self.version, installed) {
            (None, None) => true,
            (Some(version), Some(installed)) => {
                installed.font_id == self.font_id
                    && installed.version == *version
                    && installed
                        .owned_files
                        .iter()
                        .cloned()
                        .collect::<BTreeSet<_>>()
                        == self.target.keys().cloned().collect()
                    && installed.previous == self.backup
            }
            _ => false,
        }
    }
}

impl PlatformFontInstaller {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            system: std::sync::Arc::new(NativeFontSystem),
        }
    }
    fn journal(&self) -> PathBuf {
        self.paths.data.join("font-operation.json")
    }

    fn owned_hashes(&self, previous: &InstalledFont) -> Result<BTreeMap<PathBuf, String>> {
        let directory = self.system.directory()?;
        let mut hashes = BTreeMap::new();
        for path in &previous.owned_files {
            if path.parent() != Some(directory.as_path()) || !crate::font::is_font_path(path) {
                return Err(FontFerryError::State(
                    "字体路径不属于当前用户的安装目录，未改动文件".into(),
                ));
            }
            let hash = file_hash(path)?;
            check_owned_name(&previous.font_id, path, &hash)?;
            hashes.insert(path.clone(), hash);
        }
        if hashes.is_empty() || hashes.len() != previous.owned_files.len() {
            return Err(FontFerryError::State(
                "受管字体的文件记录为空或含有重复路径".into(),
            ));
        }
        Ok(hashes)
    }

    fn backup(
        &self,
        previous: &InstalledFont,
        hashes: &BTreeMap<PathBuf, String>,
    ) -> Result<RollbackSnapshot> {
        filesystem::require_directory(&self.paths.backups).map_err(platform_error)?;
        let directory = self.paths.backups.join(Uuid::new_v4().to_string());
        fs::create_dir(&directory).map_err(platform_error)?;
        for (source, hash) in hashes {
            let name = source
                .file_name()
                .ok_or_else(|| FontFerryError::Platform("owned file has no name".into()))?;
            let destination = directory.join(name);
            copy_new(source, &destination)?;
            if file_hash(&destination)? != *hash {
                return Err(FontFerryError::Platform(
                    "backup verification failed".into(),
                ));
            }
        }
        let mut manifest =
            File::create_new(directory.join("manifest.json")).map_err(platform_error)?;
        serde_json::to_writer(&mut manifest, &hashes)
            .map_err(|e| FontFerryError::State(e.to_string()))?;
        manifest.sync_all().map_err(platform_error)?;
        Ok(RollbackSnapshot {
            version: previous.version.clone(),
            variant_ids: previous.variant_ids.clone(),
            backup_directory: directory,
        })
    }

    fn write_journal(&self, operation: &Operation) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.paths.data).map_err(platform_error)?;
        serde_json::to_writer(&mut temp, operation)
            .map_err(|e| FontFerryError::State(e.to_string()))?;
        if temp.as_file().metadata().map_err(platform_error)?.len() > RECORD_LIMIT {
            return Err(FontFerryError::State(
                "recovery record exceeds limit".into(),
            ));
        }
        temp.as_file().sync_all().map_err(platform_error)?;
        temp.persist_noclobber(self.journal())
            .map_err(|e| platform_error(e.error))?;
        Ok(())
    }

    fn begin(
        &self,
        font_id: &str,
        version: Option<&str>,
        prepared: &[PreparedFont],
        old: Option<&InstalledFont>,
    ) -> Result<InstallOutcome> {
        if filesystem::plain_metadata(&self.journal())
            .map_err(platform_error)?
            .is_some()
        {
            return Err(FontFerryError::State(
                "unfinished font operation; preserve recovery data and resolve it before retrying"
                    .into(),
            ));
        }
        self.system.check_ready()?;
        let directory = self.system.directory()?;
        filesystem::create_directories(&directory).map_err(platform_error)?;
        // Read each managed file once before any mutation. A path alone
        // does not prove ownership if another program has replaced its bytes.
        let old_hashes = old
            .map(|item| self.owned_hashes(item))
            .transpose()?
            .unwrap_or_default();
        let old_files: BTreeSet<_> = old_hashes.keys().cloned().collect();
        let by_hash: BTreeMap<_, _> = old_hashes.iter().map(|(path, hash)| (hash, path)).collect();
        self.system.check_conflicts(prepared, &old_files)?;
        let mut target = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for item in prepared {
            let hash = file_hash(&item.path)?;
            if hash != item.sha256 {
                return Err(FontFerryError::FontRejected("prepared font changed".into()));
            }
            if target.values().any(|value| *value == hash) {
                continue;
            }
            let extension = item
                .path
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or("ttf")
                .to_ascii_lowercase();
            // Full digest avoids prefix collisions; identical payloads share one managed path.
            let mut path = directory.join(format!("{font_id}-{hash}.{extension}"));
            // Reuse legacy managed names when their full content matches.
            if let Some(&existing) = by_hash.get(&hash) {
                path = existing.clone();
            }
            if fs::symlink_metadata(&path).is_ok() && !old_files.contains(&path) {
                return Err(FontFerryError::Platform(format!(
                    "refusing to overwrite unmanaged file: {}",
                    path.display()
                )));
            }
            target.insert(path.clone(), hash);
            sources.insert(path, item.path.clone());
        }
        let backup = old.map(|item| self.backup(item, &old_hashes)).transpose()?;
        let operation = Operation {
            operation_id: Some(Uuid::new_v4().to_string()),
            font_id: font_id.to_owned(),
            version: version.map(str::to_owned),
            old: old.cloned(),
            backup: backup.clone(),
            old_hashes,
            target,
        };
        self.validate_operation(&operation)?;
        self.write_journal(&operation)?;
        // No old file is removed before the state commit. Any failure leaves the journal recoverable.
        let added: Vec<_> = operation
            .target
            .keys()
            .filter(|p| !old_files.contains(*p))
            .cloned()
            .collect();
        for path in &added {
            self.system.copy(&sources[path], path)?;
        }
        let removed: Vec<_> = old_files
            .iter()
            .filter(|p| !operation.target.contains_key(*p))
            .cloned()
            .collect();
        // CoreText won't activate a replacement with the same PostScript name.
        // Keep old files until commit, but release their registration first.
        #[cfg(target_os = "macos")]
        self.system.unregister(&removed)?;
        self.system.register(&added)?;
        #[cfg(not(target_os = "macos"))]
        self.system.unregister(&removed)?;
        self.system.refresh()?;
        Ok(InstallOutcome {
            owned_files: operation.target.keys().cloned().collect(),
            previous_snapshot: backup,
            restart_recommended: cfg!(target_os = "macos"),
            warnings: Vec::new(),
        })
    }

    fn validate_operation(&self, operation: &Operation) -> Result<()> {
        let invalid = || {
            FontFerryError::State(
                "invalid recovery journal invariants; preserve journal and files for manual repair"
                    .into(),
            )
        };
        let directory = self.system.directory()?;
        if !fontferry_core::valid_font_id(&operation.font_id)
            || operation.version.is_some() == operation.target.is_empty()
            || operation.old.is_some() != operation.backup.is_some()
            || operation
                .old
                .as_ref()
                .is_some_and(|old| old.font_id != operation.font_id)
        {
            return Err(invalid());
        }
        let owned: BTreeSet<_> = operation
            .old
            .iter()
            .flat_map(|old| old.owned_files.iter())
            .collect();
        if owned != operation.old_hashes.keys().collect() {
            return Err(invalid());
        }
        for (path, hash) in operation.old_hashes.iter().chain(&operation.target) {
            if path.parent() != Some(directory.as_path())
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                || hash.len() != 64
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || !crate::font::is_font_path(path)
            {
                return Err(invalid());
            }
            check_owned_name(&operation.font_id, path, hash)?;
        }
        for (path, hash) in &operation.target {
            if operation
                .old_hashes
                .get(path)
                .is_some_and(|old| old != hash)
            {
                return Err(invalid());
            }
        }
        if let (Some(old), Some(backup)) = (&operation.old, &operation.backup)
            && (backup.version != old.version
                || backup.variant_ids != old.variant_ids
                || old
                    .previous
                    .as_ref()
                    .is_some_and(|previous| previous.backup_directory == backup.backup_directory))
        {
            return Err(invalid());
        }
        for snapshot in operation
            .backup
            .iter()
            .chain(operation.old.iter().filter_map(|old| old.previous.as_ref()))
        {
            let relative = snapshot
                .backup_directory
                .strip_prefix(&self.paths.backups)
                .map_err(|_| invalid())?;
            let current_layout = relative
                .to_str()
                .is_some_and(|name| Uuid::parse_str(name).is_ok());
            let legacy_layout = relative.parent() == Some(Path::new(&operation.font_id));
            if (!current_layout && !legacy_layout)
                || relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err(invalid());
            }
            if filesystem::plain_metadata(&snapshot.backup_directory)
                .map_err(platform_error)?
                .is_some_and(|meta| !meta.is_dir())
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn discard_snapshot(
        &self,
        snapshot: &RollbackSnapshot,
        font_id: &str,
        expected: Option<&BTreeMap<PathBuf, String>>,
    ) -> Result<()> {
        let directory = &snapshot.backup_directory;
        let manifest = directory.join("manifest.json");
        if filesystem::plain_metadata(directory)
            .map_err(platform_error)?
            .is_none()
        {
            return Ok(());
        }
        let hashes = read_manifest(&manifest)?;
        if hashes.is_empty() || expected.is_some_and(|value| value != &hashes) {
            return Err(FontFerryError::State("unexpected backup manifest".into()));
        }
        let system = self.system.directory()?;
        let mut obsolete = Vec::new();
        for (path, digest) in &hashes {
            if path.parent() != Some(system.as_path())
                || !crate::font::is_font_path(path)
                || digest.len() != 64
            {
                return Err(FontFerryError::State("unexpected backup path".into()));
            }
            check_owned_name(font_id, path, digest)?;
            let name = path
                .file_name()
                .ok_or_else(|| FontFerryError::State("invalid backup filename".into()))?;
            let file = directory.join(name);
            if verify_existing(&file, digest)? {
                obsolete.push((file, digest));
            }
        }
        if read_manifest(&manifest)? != hashes {
            return Err(FontFerryError::State(
                "backup manifest changed during cleanup".into(),
            ));
        }
        for (file, digest) in obsolete {
            if verify_existing(&file, digest)? {
                fs::remove_file(&file).map_err(platform_error)?;
            }
        }
        fs::remove_file(manifest).map_err(platform_error)?;
        // A user-added file is not part of the snapshot and must survive cleanup.
        match fs::remove_dir(directory) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
            Err(e) => Err(platform_error(e)),
        }
    }

    fn resolve_committed(&self, operation: &Operation) -> Result<()> {
        self.system.check_ready()?;
        self.validate_operation(operation)?;
        let old: BTreeSet<_> = operation.old_hashes.keys().cloned().collect();
        let target: BTreeSet<_> = operation.target.keys().cloned().collect();
        let obsolete: Vec<_> = old.difference(&target).cloned().collect();
        // Preflight the entire plan before any registration or deletion.
        for path in &obsolete {
            verify_existing(path, &operation.old_hashes[path])?;
        }
        for (path, hash) in &operation.target {
            if !verify_existing(path, hash)? {
                return Err(FontFerryError::State(
                    "committed font is missing; preserve journal and backups for repair".into(),
                ));
            }
        }
        self.system.unregister(&obsolete)?;
        for path in &obsolete {
            if !verify_existing(path, &operation.old_hashes[path])? {
                continue;
            }
            match self.system.remove(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(platform_error(e)),
            }
        }
        self.system.refresh()?;
        // A damaged retired snapshot is not needed to finish a committed operation.
        let retired = operation.old.as_ref().and_then(|old| old.previous.as_ref());
        let uninstalled = operation
            .backup
            .as_ref()
            .filter(|_| operation.version.is_none());
        for (snapshot, expected) in retired
            .map(|s| (s, None))
            .into_iter()
            .chain(uninstalled.map(|s| (s, Some(&operation.old_hashes))))
        {
            if let Err(error) = self.discard_snapshot(snapshot, &operation.font_id, expected) {
                tracing::warn!(?snapshot, %error, "preserved unverified backup");
            }
        }
        fs::remove_file(self.journal()).map_err(platform_error)
    }
}

#[async_trait]
impl FontInstaller for PlatformFontInstaller {
    async fn recover(&self, state: &dyn StateRepository) -> Result<()> {
        let journal = self.journal();
        if filesystem::plain_metadata(&journal)
            .map_err(platform_error)?
            .is_none()
        {
            return Ok(());
        }
        let bytes = read_record(&self.journal())?;
        let operation: Operation = serde_json::from_slice(&bytes).map_err(|e| {
            FontFerryError::State(format!(
                "invalid recovery journal; preserve files and restore journal: {e}"
            ))
        })?;
        let installed = state.get_installed(&operation.font_id).await?;
        self.validate_operation(&operation)?;
        let operation_id = operation.operation_id.as_deref().ok_or_else(|| {
            FontFerryError::State("legacy recovery journal has no commit receipt; preserve journal, backups and fonts for repair".into())
        })?;
        if !state
            .has_operation_receipt(
                operation_id,
                &hex::encode(Sha256::digest(&bytes)),
                &operation.font_id,
                installed.as_ref(),
            )
            .await?
        {
            return Err(FontFerryError::State(
                "no matching committed operation receipt; preserve journal, backups and fonts for repair; restarting alone cannot establish whether this operation committed".into(),
            ));
        }
        if !operation.matches_target(installed.as_ref()) {
            return Err(FontFerryError::State(
                "committed ownership does not match recovery journal; preserve all recovery data"
                    .into(),
            ));
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.resolve_committed(&operation))
            .await
            .map_err(|e| FontFerryError::State(e.to_string()))?
    }

    async fn commit(
        &self,
        state: &dyn StateRepository,
        font_id: &str,
        installed: Option<&InstalledFont>,
    ) -> Result<()> {
        let bytes = read_record(&self.journal())?;
        let operation: Operation =
            serde_json::from_slice(&bytes).map_err(|e| FontFerryError::State(e.to_string()))?;
        self.validate_operation(&operation)?;
        if operation.font_id != font_id || !operation.matches_target(installed) {
            return Err(FontFerryError::State(
                "ownership commit does not match the pending journal".into(),
            ));
        }
        let operation_id = operation.operation_id.as_deref().ok_or_else(|| {
            FontFerryError::State("legacy journal cannot be committed automatically".into())
        })?;
        state
            .commit_operation(
                operation_id,
                &hex::encode(Sha256::digest(&bytes)),
                font_id,
                operation.old.as_ref(),
                installed,
            )
            .await
    }

    async fn install(
        &self,
        font: &FontDefinition,
        version: &str,
        prepared: &[PreparedFont],
        previous: Option<&InstalledFont>,
    ) -> Result<InstallOutcome> {
        if prepared.is_empty() {
            return Err(FontFerryError::FontRejected(
                "the artifact contains no supported fonts".into(),
            ));
        }
        let (this, font, version, prepared, previous) = (
            self.clone(),
            font.clone(),
            version.to_owned(),
            prepared.to_vec(),
            previous.cloned(),
        );
        tokio::task::spawn_blocking(move || {
            this.begin(&font.id, Some(&version), &prepared, previous.as_ref())
        })
        .await
        .map_err(|e| FontFerryError::State(e.to_string()))?
    }

    async fn uninstall(&self, installed: &InstalledFont) -> Result<()> {
        let (this, installed) = (self.clone(), installed.clone());
        tokio::task::spawn_blocking(move || {
            // The definition is irrelevant to uninstall; only a journal and backup are needed.
            if filesystem::plain_metadata(&this.journal())
                .map_err(platform_error)?
                .is_some()
            {
                return Err(FontFerryError::State(
                    "unfinished operation requires recovery".into(),
                ));
            }
            this.system.check_ready()?;
            let old_hashes = this.owned_hashes(&installed)?;
            let backup = this.backup(&installed, &old_hashes)?;
            let operation = Operation {
                operation_id: Some(Uuid::new_v4().to_string()),
                font_id: installed.font_id.clone(),
                version: None,
                old: Some(installed.clone()),
                backup: Some(backup),
                old_hashes,
                target: BTreeMap::new(),
            };
            this.validate_operation(&operation)?;
            this.write_journal(&operation)?;
            this.system.unregister(&installed.owned_files)?;
            this.system.refresh()
        })
        .await
        .map_err(|e| FontFerryError::State(e.to_string()))?
    }

    async fn restore(
        &self,
        snapshot: &RollbackSnapshot,
        current: &InstalledFont,
    ) -> Result<InstallOutcome> {
        let (this, snapshot, current) = (self.clone(), snapshot.clone(), current.clone());
        tokio::task::spawn_blocking(move || {
            let directory = &snapshot.backup_directory;
            let legacy =
                directory.parent() == Some(this.paths.backups.join(&current.font_id).as_path());
            if current.previous.as_ref() != Some(&snapshot)
                || (!legacy && directory.parent() != Some(this.paths.backups.as_path()))
            {
                return Err(FontFerryError::State("恢复快照与当前字体记录不符".into()));
            }
            filesystem::require_directory(directory).map_err(platform_error)?;
            let manifest_path = directory.join("manifest.json");
            let manifest: Option<BTreeMap<PathBuf, String>> = if !legacy
                || filesystem::plain_metadata(&manifest_path)
                    .map_err(platform_error)?
                    .is_some()
            {
                Some(read_manifest(&manifest_path)?)
            } else {
                None
            }; // Legacy snapshots remain readable; font parsing is still mandatory.
            if let Some(manifest) = &manifest {
                if manifest.is_empty() {
                    return Err(FontFerryError::NoRollbackSnapshot);
                }
                for (path, expected) in manifest {
                    let name = path
                        .file_name()
                        .ok_or_else(|| FontFerryError::State("invalid snapshot manifest".into()))?;
                    if file_hash(&snapshot.backup_directory.join(name))? != *expected {
                        return Err(FontFerryError::FontRejected(
                            "corrupt rollback snapshot".into(),
                        ));
                    }
                }
            }
            let mut prepared = Vec::new();
            for entry in fs::read_dir(&snapshot.backup_directory).map_err(platform_error)? {
                let entry = entry.map_err(platform_error)?;
                if entry.file_name() == "manifest.json" {
                    continue;
                }
                if let Some(manifest) = &manifest
                    && !manifest
                        .keys()
                        .any(|path| path.file_name() == Some(entry.file_name().as_os_str()))
                {
                    return Err(FontFerryError::FontRejected(
                        "unexpected file in rollback snapshot".into(),
                    ));
                }
                if !entry.file_type().map_err(platform_error)?.is_file() {
                    return Err(FontFerryError::FontRejected(
                        "backup contains non-regular file".into(),
                    ));
                }
                let font = crate::inspect_font_file(&entry.path())?;
                check_owned_name(&current.font_id, &font.path, &font.sha256)?;
                prepared.push(font);
            }
            if prepared.is_empty() {
                return Err(FontFerryError::NoRollbackSnapshot);
            }
            this.begin(
                &current.font_id,
                Some(&snapshot.version),
                &prepared,
                Some(&current),
            )
        })
        .await
        .map_err(|e| FontFerryError::State(e.to_string()))?
    }
}

// alpha.5 stored a 12-digit digest and optionally a numeric collision suffix.
fn check_owned_name(font_id: &str, path: &Path, hash: &str) -> Result<()> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(font_id))
        .and_then(|s| s.strip_prefix('-'));
    if stem.is_some_and(|s| {
        let (digest, suffix) = s
            .split_once('-')
            .map_or((s, None), |(digest, suffix)| (digest, Some(suffix)));
        (digest == hash && suffix.is_none())
            || (digest.len() == 12
                && hash.starts_with(digest)
                && suffix.is_none_or(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())))
    }) {
        return Ok(());
    }
    Err(FontFerryError::State(format!(
        "文件 {} 已被替换或与管理记录不符，已停止操作并保留原文件。请先备份并恢复字渡安装的版本。",
        path.file_name().unwrap_or_default().to_string_lossy()
    )))
}

// NotFound is the only benign absence. Symlinks, access errors and changed bytes
// are never treated as an owned file that can be overwritten or removed.
fn verify_existing(path: &Path, expected: &str) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(platform_error(error)),
        Ok(meta) if meta.is_file() && file_hash(path)? == expected => Ok(true),
        Ok(_) => Err(FontFerryError::State(format!(
            "file differs from recovery journal: {}; preserve file and journal for manual recovery",
            path.display()
        ))),
    }
}

fn file_hash(path: &Path) -> Result<String> {
    let mut file = filesystem::open_regular(path).map_err(platform_error)?;
    let mut hash = Sha256::new();
    let mut bytes = [0; 64 * 1024];
    loop {
        let count = file.read(&mut bytes).map_err(platform_error)?;
        if count == 0 {
            break;
        }
        hash.update(&bytes[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}
fn copy_new(source: &Path, destination: &Path) -> Result<()> {
    let mut input = filesystem::open_regular(source).map_err(platform_error)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(platform_error)?;
    std::io::copy(&mut input, &mut output).map_err(platform_error)?;
    output.sync_all().map_err(platform_error)
}
const RECORD_LIMIT: u64 = 32 * 1024 * 1024;
fn read_record(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    filesystem::open_regular(path)
        .and_then(|f| f.take(RECORD_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(platform_error)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(FontFerryError::State(
            "recovery record exceeds limit".into(),
        ));
    }
    let invalid = |e: serde_json::Error| {
        FontFerryError::State(format!("invalid recovery record {}: {e}", path.display()))
    };
    // A duplicate path in a hash map must not silently replace the first digest.
    serde_json::from_slice::<fontferry_core::UniqueObjectKeys>(&bytes).map_err(invalid)?;
    Ok(bytes)
}
fn read_manifest(path: &Path) -> Result<BTreeMap<PathBuf, String>> {
    serde_json::from_slice(&read_record(path)?).map_err(|e| FontFerryError::State(e.to_string()))
}
fn platform_error(error: std::io::Error) -> FontFerryError {
    FontFerryError::Platform(error.to_string())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run(command: &mut std::process::Command) -> Result<()> {
    let output = command.output().map_err(platform_error)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(FontFerryError::Platform(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

#[cfg(any(windows, test))]
fn remove_session_reference(
    add: impl FnOnce() -> bool,
    remove: impl FnOnce() -> Result<usize>,
) -> Result<()> {
    if !add() {
        return Err(FontFerryError::Platform(
            "could not establish font session reference for unregister; preserve journal and retry"
                .into(),
        ));
    }
    if remove()? == 0 {
        return Err(FontFerryError::Platform(
            "font session removal failed; preserve journal and retry after closing font users"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod platform {
    use std::{
        env,
        ffi::OsStr,
        os::windows::ffi::OsStrExt,
        path::{Path, PathBuf},
    };

    use fontferry_core::{FontFerryError, Result};
    use windows_sys::Win32::{
        Graphics::Gdi::{AddFontResourceExW, RemoveFontResourceExW},
        UI::WindowsAndMessaging::{
            HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_FONTCHANGE,
        },
    };
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};

    const FONT_REGISTRY_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Fonts";

    pub fn install_directory() -> Result<PathBuf> {
        let base = env::var_os("LOCALAPPDATA")
            .ok_or_else(|| FontFerryError::Platform("LOCALAPPDATA is not available".into()))?;
        Ok(PathBuf::from(base)
            .join("Microsoft")
            .join("Windows")
            .join("Fonts"))
    }

    pub fn register(paths: &[PathBuf]) -> Result<()> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(FONT_REGISTRY_KEY)
            .map_err(|error| FontFerryError::Platform(error.to_string()))?
            .0;
        for path in paths {
            let name = registry_name(path)?;
            let persisted = registry_matches(&key, &name, path)?;
            let wide = wide_path(path);
            // Registry presence is not evidence that the current session loaded the font.
            // Normalize any references left by a interrupted attempt before adding exactly one.
            unload_session(&wide, 0)?;
            unload_session(&wide, 0x10)?; // FR_PRIVATE, for legacy resources in this process.
            // SAFETY: `wide` is NUL-terminated and live; flags select the public session.
            let added = unsafe { AddFontResourceExW(wide.as_ptr(), 0, std::ptr::null()) };
            if added == 0 {
                return Err(FontFerryError::Platform(format!(
                    "Windows rejected font {}",
                    path.display()
                )));
            }
            if !persisted && let Err(error) = key.set_value(&name, &path.as_os_str()) {
                // SAFETY: same path and flags as the single successful add above.
                let removed = unsafe { RemoveFontResourceExW(wide.as_ptr(), 0, std::ptr::null()) };
                return Err(FontFerryError::Platform(format!(
                    "registry write failed: {error}; session compensation succeeded: {}",
                    removed != 0
                )));
            }
        }
        Ok(())
    }

    pub fn unregister(paths: &[PathBuf]) -> Result<()> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(FONT_REGISTRY_KEY)
            .map_err(|error| FontFerryError::Platform(error.to_string()))?
            .0;
        for path in paths {
            let name = registry_name(path)?;
            let persisted = registry_matches(&key, &name, path)?;
            let wide = wide_path(path);
            if path.exists() {
                // A preceding attempt may have drained GDI but failed deleting the registry
                // value. Establish one known public reference so a zero initial count is
                // not confused with an unregister failure on every subsequent retry.
                super::remove_session_reference(
                    || unsafe { AddFontResourceExW(wide.as_ptr(), 0, std::ptr::null()) } != 0,
                    || unload_session(&wide, 0),
                )?;
                unload_session(&wide, 0x10)?; // Matching legacy FR_PRIVATE flags.
            } else {
                unload_session(&wide, 0)?;
                unload_session(&wide, 0x10)?;
            }
            if persisted {
                key.delete_value(name)
                    .map_err(|error| FontFerryError::Platform(error.to_string()))?;
            }
        }
        Ok(())
    }

    fn registry_matches(key: &RegKey, name: &str, path: &Path) -> Result<bool> {
        match key.get_value::<String, _>(name) {
            Ok(existing) if Path::new(&existing) == path => Ok(true),
            Ok(_) => Err(FontFerryError::Platform(
                "font registry ownership mismatch".into(),
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(FontFerryError::Platform(error.to_string())),
        }
    }

    fn unload_session(wide: &[u16], flags: u32) -> Result<usize> {
        // Microsoft documents repeated removal when outstanding resource references exist.
        // The cap prevents an externally changing resource count from hanging recovery.
        for removed in 0..1024 {
            // SAFETY: callers supply a live NUL-terminated managed path and matching flags.
            if unsafe { RemoveFontResourceExW(wide.as_ptr(), flags, std::ptr::null()) } == 0 {
                return Ok(removed);
            }
        }
        Err(FontFerryError::Platform(
            "font resource references did not drain; recovery required".into(),
        ))
    }

    pub fn refresh() -> Result<()> {
        let mut result = 0_usize;
        // SAFETY: Broadcasting WM_FONTCHANGE requires no pointer payload; the result pointer is valid.
        let sent = unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_FONTCHANGE,
                0,
                0,
                SMTO_ABORTIFHUNG,
                1_000,
                &mut result,
            )
        };
        if sent == 0 {
            return Err(FontFerryError::Platform(
                "WM_FONTCHANGE broadcast failed or timed out".into(),
            ));
        }
        Ok(())
    }

    fn registry_name(path: &Path) -> Result<String> {
        let stem = path
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| FontFerryError::Platform("invalid font filename".into()))?;
        Ok(format!("{stem} (TrueType)"))
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod platform {
    use objc2_core_foundation::{CFRetained, CFURL};
    use objc2_core_text::{
        CTFontManagerGetScopeForURL, CTFontManagerRegisterFontsForURL, CTFontManagerScope as Scope,
        CTFontManagerUnregisterFontsForURL,
    };
    use std::{env, path::PathBuf};

    use fontferry_core::{FontFerryError, Result};

    pub fn install_directory() -> Result<PathBuf> {
        let home = env::var_os("HOME")
            .ok_or_else(|| FontFerryError::Platform("HOME is not available".into()))?;
        Ok(PathBuf::from(home).join("Library").join("Fonts"))
    }

    fn change_registration(paths: &[PathBuf], enable: bool) -> Result<()> {
        for path in paths {
            let url = CFURL::from_file_path(path).ok_or_else(|| {
                FontFerryError::Platform(format!("Invalid font URL: {}", path.display()))
            })?;
            // The directory watcher may already have applied this exact operation.
            // Only accept a matching registration for this URL, not a matching family.
            let desired = if enable {
                Scope::Persistent
            } else {
                Scope::None
            };
            // SAFETY: url is retained across each synchronous call. CoreText writes
            // an owned CFError to the initially null out-parameter on failure.
            let current = unsafe { CTFontManagerGetScopeForURL(&url) };
            if current == desired {
                continue;
            }
            let mut error = std::ptr::null_mut();
            let changed = unsafe {
                if enable {
                    CTFontManagerRegisterFontsForURL(&url, desired, &mut error)
                } else {
                    CTFontManagerUnregisterFontsForURL(&url, current, &mut error)
                }
            };
            let error =
                std::ptr::NonNull::new(error).map(|ptr| unsafe { CFRetained::from_raw(ptr) });
            if !changed && unsafe { CTFontManagerGetScopeForURL(&url) } != desired {
                let action = if enable { "register" } else { "unregister" };
                return Err(FontFerryError::Platform(format!(
                    "CoreText could not {action} {}: {error:?}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub fn register(paths: &[PathBuf]) -> Result<()> {
        change_registration(paths, true)
    }

    pub fn unregister(paths: &[PathBuf]) -> Result<()> {
        change_registration(paths, false)
    }

    pub fn refresh() -> Result<()> {
        // CoreText posts registration changes to other processes.
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::{env, path::PathBuf, process::Command};

    use fontferry_core::{FontFerryError, Result};

    use super::run;

    pub fn install_directory() -> Result<PathBuf> {
        if let Some(data_home) =
            env::var_os("XDG_DATA_HOME").filter(|d| std::path::Path::new(d).is_absolute())
        {
            return Ok(PathBuf::from(data_home).join("fonts").join("fontferry"));
        }
        let home = env::var_os("HOME")
            .ok_or_else(|| FontFerryError::Platform("HOME is not available".into()))?;
        Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("fonts")
            .join("fontferry"))
    }

    pub fn register(_paths: &[PathBuf]) -> Result<()> {
        Ok(())
    }

    pub fn unregister(_paths: &[PathBuf]) -> Result<()> {
        Ok(())
    }

    pub fn refresh() -> Result<()> {
        run(Command::new("fc-cache").arg("-f"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqliteState;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Debug)]
    struct TestSystem {
        root: PathBuf,
        registered: Mutex<BTreeSet<PathBuf>>,
        fail_ready: AtomicBool,
        fail_register: AtomicBool,
        fail_copy: AtomicUsize,
        fail_remove: AtomicBool,
        fail_refresh: AtomicBool,
        fail_unregister: AtomicBool,
    }
    impl FontSystem for TestSystem {
        fn check_ready(&self) -> Result<()> {
            if self.fail_ready.load(Ordering::SeqCst) {
                return Err(FontFerryError::Platform(
                    "injected missing fontconfig".into(),
                ));
            }
            Ok(())
        }
        fn copy(&self, source: &Path, target: &Path) -> Result<()> {
            if self
                .fail_copy
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .ok()
                == Some(1)
            {
                fs::write(target, b"partial").map_err(platform_error)?;
                return Err(FontFerryError::Platform("injected copy failure".into()));
            }
            copy_new(source, target)
        }
        fn directory(&self) -> Result<PathBuf> {
            Ok(self.root.clone())
        }
        fn register(&self, paths: &[PathBuf]) -> Result<()> {
            let mut registered = self
                .registered
                .lock()
                .map_err(|e| FontFerryError::State(e.to_string()))?;
            for path in paths {
                registered.insert(path.clone());
                if self.fail_register.swap(false, Ordering::SeqCst) {
                    return Err(FontFerryError::Platform(
                        "injected partial registration failure".into(),
                    ));
                }
            }
            Ok(())
        }
        fn unregister(&self, paths: &[PathBuf]) -> Result<()> {
            let mut registered = self
                .registered
                .lock()
                .map_err(|e| FontFerryError::State(e.to_string()))?;
            for path in paths {
                registered.remove(path);
                if self.fail_unregister.swap(false, Ordering::SeqCst) {
                    return Err(FontFerryError::Platform(
                        "injected unregister failure".into(),
                    ));
                }
            }
            Ok(())
        }
        fn refresh(&self) -> Result<()> {
            if self.fail_refresh.swap(false, Ordering::SeqCst) {
                return Err(FontFerryError::Platform("injected refresh failure".into()));
            }
            Ok(())
        }
        fn remove(&self, path: &Path) -> std::io::Result<()> {
            if self.fail_remove.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected file in use",
                ));
            }
            fs::remove_file(path)
        }
    }

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
    fn setup(root: &Path) -> Result<(PlatformFontInstaller, Arc<TestSystem>, SqliteState)> {
        let paths = AppPaths {
            data: root.join("data"),
            cache: root.join("cache"),
            logs: root.join("logs"),
            staging: root.join("staging"),
            backups: root.join("backups"),
        };
        for path in [
            &paths.data,
            &paths.cache,
            &paths.logs,
            &paths.staging,
            &paths.backups,
        ] {
            fs::create_dir_all(path).map_err(platform_error)?;
        }
        let state = SqliteState::open(&paths.database())?;
        let system = Arc::new(TestSystem {
            root: root.join("fonts"),
            registered: Mutex::new(BTreeSet::new()),
            fail_ready: AtomicBool::new(false),
            fail_register: AtomicBool::new(false),
            fail_copy: AtomicUsize::new(0),
            fail_remove: AtomicBool::new(false),
            fail_refresh: AtomicBool::new(false),
            fail_unregister: AtomicBool::new(false),
        });
        Ok((
            PlatformFontInstaller {
                paths,
                system: system.clone(),
            },
            system,
            state,
        ))
    }
    fn definition() -> Result<FontDefinition> {
        let catalog: fontferry_core::Catalog =
            serde_json::from_str(include_str!("../../../catalog/builtin/catalog.json"))
                .map_err(|e| FontFerryError::State(e.to_string()))?;
        catalog
            .fonts
            .into_iter()
            .next()
            .ok_or_else(|| FontFerryError::State("empty test catalog".into()))
    }
    fn prepared(root: &Path, name: &str, bytes: &[u8]) -> Result<PreparedFont> {
        let path = root.join(name);
        fs::write(&path, bytes).map_err(platform_error)?;
        Ok(PreparedFont {
            sha256: file_hash(&path)?,
            path,
            family: "test".into(),
            style: "regular".into(),
            postscript_name: None,
            version: None,
        })
    }
    fn record(font: &FontDefinition, version: &str, outcome: InstallOutcome) -> InstalledFont {
        InstalledFont {
            font_id: font.id.clone(),
            version: version.into(),
            variant_ids: vec!["test".into()],
            installed_at: time::OffsetDateTime::now_utc(),
            owned_files: outcome.owned_files,
            previous: outcome.previous_snapshot,
            manual_version: None,
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn native_fontconfig_preflight_rejects_empty_path() -> TestResult {
        const PROBE: &str = "FONTFERRY_EMPTY_FONTCONFIG_PATH_PROBE";
        if std::env::var_os(PROBE).is_some() {
            assert!(NativeFontSystem.check_ready().is_err());
            return Ok(());
        }
        let empty = tempfile::tempdir()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "install::tests::native_fontconfig_preflight_rejects_empty_path",
            ])
            .env(PROBE, "1")
            .env("PATH", empty.path())
            .status()?;
        assert!(status.success());
        Ok(())
    }

    #[tokio::test]
    async fn missing_font_dependency_stops_before_mutation_or_cleanup() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        system.fail_ready.store(true, Ordering::SeqCst);
        assert!(
            installer
                .install(&font, "1", std::slice::from_ref(&a), None)
                .await
                .is_err()
        );
        assert!(!installer.journal().exists());
        assert!(!system.root.exists());
        assert_eq!(fs::read_dir(&installer.paths.backups)?.count(), 0);
        system.fail_ready.store(false, Ordering::SeqCst);
        let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
        installer.commit(&state, &font.id, Some(&first)).await?;
        installer.finish(&state).await?;
        system.fail_ready.store(true, Ordering::SeqCst);
        assert!(installer.uninstall(&first).await.is_err());
        assert!(!installer.journal().exists());
        assert!(first.owned_files.iter().all(|p| p.exists()));
        system.fail_ready.store(false, Ordering::SeqCst);
        installer.uninstall(&first).await?;
        installer.commit(&state, &font.id, None).await?;
        let journal = fs::read(installer.journal())?;
        system.fail_ready.store(true, Ordering::SeqCst);
        assert!(installer.finish(&state).await.is_err());
        assert_eq!(fs::read(installer.journal())?, journal);
        assert!(first.owned_files.iter().all(|p| p.exists()));
        system.fail_ready.store(false, Ordering::SeqCst);
        installer.finish(&state).await?;
        Ok(())
    }

    #[tokio::test]
    async fn receipt_insert_failure_rolls_back_ownership_change() -> TestResult {
        for uninstall in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, _, state) = setup(root.path())?;
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
            installer.commit(&state, &font.id, Some(&first)).await?;
            installer.finish(&state).await?;
            let after = if uninstall {
                installer.uninstall(&first).await?;
                None
            } else {
                let b = prepared(root.path(), "b.ttf", b"b")?;
                Some(record(
                    &font,
                    "2",
                    installer.install(&font, "2", &[b], Some(&first)).await?,
                ))
            };
            let connection = rusqlite::Connection::open(installer.paths.database())?;
            connection.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON operation_receipts BEGIN SELECT RAISE(FAIL, 'injected receipt failure'); END;")?;
            assert!(
                installer
                    .commit(&state, &font.id, after.as_ref())
                    .await
                    .is_err()
            );
            assert_eq!(state.get_installed(&font.id).await?, Some(first.clone()));
            let count: i64 =
                connection
                    .query_row("SELECT COUNT(*) FROM operation_receipts", [], |r| r.get(0))?;
            assert_eq!(count, 1);
            assert!(installer.recover(&state).await.is_err());
            assert!(first.owned_files.iter().all(|p| p.exists()));
            if let Some(after) = after {
                assert!(after.owned_files.iter().all(|p| p.exists()));
            }
            assert!(installer.journal().exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn committed_cleanup_checks_every_obsolete_file_before_deletion() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let b = prepared(root.path(), "b.ttf", b"b")?;
        let first = record(
            &font,
            "1",
            installer.install(&font, "1", &[a, b], None).await?,
        );
        installer.commit(&state, &font.id, Some(&first)).await?;
        installer.finish(&state).await?;
        installer.uninstall(&first).await?;
        installer.commit(&state, &font.id, None).await?;
        let mut paths = first.owned_files.clone();
        paths.sort();
        fs::write(&paths[1], b"external replacement")?;
        let before = system.registered.lock().map_err(|e| e.to_string())?.clone();
        assert!(installer.recover(&state).await.is_err());
        assert!(paths[0].is_file());
        assert_eq!(fs::read(&paths[1])?, b"external replacement");
        assert_eq!(
            *system.registered.lock().map_err(|e| e.to_string())?,
            before
        );
        assert!(installer.journal().exists());
        Ok(())
    }

    #[tokio::test]
    async fn missing_receipt_never_turns_an_empty_ledger_into_uninstall_commit() -> TestResult {
        for replace_database in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, system, state) = setup(root.path())?;
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let installed = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
            installer.commit(&state, &font.id, Some(&installed)).await?;
            installer.finish(&state).await?;
            installer.uninstall(&installed).await?;
            let journal_before = fs::read(installer.journal())?;
            let registered_before = system.registered.lock().map_err(|e| e.to_string())?.clone();
            if replace_database {
                let unrelated = tempfile::tempdir()?;
                let replacement = SqliteState::open(&unrelated.path().join("unrelated.db"))?;
                assert!(installer.recover(&replacement).await.is_err());
            } else {
                // A readable, structurally valid but cleared ownership ledger.
                let connection = rusqlite::Connection::open(installer.paths.database())?;
                connection.execute("DELETE FROM installed_fonts", [])?;
                assert!(installer.recover(&state).await.is_err());
            }
            assert_eq!(fs::read(installer.journal())?, journal_before);
            assert!(installed.owned_files.iter().all(|p| p.exists()));
            assert_eq!(
                *system.registered.lock().map_err(|e| e.to_string())?,
                registered_before
            );
            let operation: Operation = serde_json::from_slice(&journal_before)?;
            assert!(
                operation
                    .backup
                    .ok_or("missing backup")?
                    .backup_directory
                    .exists()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn old_database_snapshot_cannot_undo_a_committed_install_or_finish_uninstall()
    -> TestResult {
        for uninstall in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, system, state) = setup(root.path())?;
            let snapshot = root.path().join("old.db");
            let connection = rusqlite::Connection::open(installer.paths.database())?;
            connection.execute("VACUUM INTO ?1", [snapshot.to_string_lossy().as_ref()])?;
            drop(connection);
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let installed = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
            installer.commit(&state, &font.id, Some(&installed)).await?;
            if uninstall {
                installer.finish(&state).await?;
                installer.uninstall(&installed).await?;
                installer.commit(&state, &font.id, None).await?;
            }
            let journal_before = fs::read(installer.journal())?;
            let registered_before = system.registered.lock().map_err(|e| e.to_string())?.clone();
            drop(state);
            fs::copy(&snapshot, installer.paths.database())?;
            let restored = SqliteState::open(&installer.paths.database())?;
            assert!(installer.recover(&restored).await.is_err());
            assert_eq!(fs::read(installer.journal())?, journal_before);
            assert!(installed.owned_files.iter().all(|p| p.exists()));
            assert_eq!(
                *system.registered.lock().map_err(|e| e.to_string())?,
                registered_before
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_journal_and_modified_committed_journal_are_preserved() -> TestResult {
        for legacy in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, _, state) = setup(root.path())?;
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let installed = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
            installer.commit(&state, &font.id, Some(&installed)).await?;
            let mut journal: serde_json::Value =
                serde_json::from_slice(&fs::read(installer.journal())?)?;
            if legacy {
                journal
                    .as_object_mut()
                    .ok_or("not object")?
                    .remove("operation_id");
            } else {
                journal["operation_id"] = serde_json::Value::String(Uuid::new_v4().to_string());
            }
            let bytes = serde_json::to_vec(&journal)?;
            fs::write(installer.journal(), &bytes)?;
            assert!(installer.recover(&state).await.is_err());
            assert_eq!(fs::read(installer.journal())?, bytes);
            assert!(installed.owned_files.iter().all(|p| p.exists()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn repeated_install_and_partial_upgrade_preserve_shared_files() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"payload a")?;
        let b = prepared(root.path(), "b.ttf", b"payload b")?;
        let first = record(
            &font,
            "1.0",
            installer
                .install(&font, "1.0", &[a.clone(), a.clone()], None)
                .await?,
        );
        assert_eq!(first.owned_files.len(), 1);
        installer
            .commit(&state, &first.font_id, Some(&first))
            .await?;
        installer.finish(&state).await?;
        let repeated = record(
            &font,
            "1.0",
            installer
                .install(&font, "1.0", std::slice::from_ref(&a), Some(&first))
                .await?,
        );
        installer
            .commit(&state, &repeated.font_id, Some(&repeated))
            .await?;
        installer.finish(&state).await?;
        assert_eq!(first.owned_files, repeated.owned_files);
        let second = record(
            &font,
            "2.0",
            installer
                .install(&font, "2.0", &[a, b], Some(&repeated))
                .await?,
        );
        installer
            .commit(&state, &second.font_id, Some(&second))
            .await?;
        installer.finish(&state).await?;
        assert!(second.owned_files.iter().all(|p| p.is_file()));
        assert_eq!(
            system.registered.lock().map_err(|e| e.to_string())?.len(),
            2
        );
        assert!(
            second
                .previous
                .as_ref()
                .is_some_and(|p| p.backup_directory.is_dir())
        );
        Ok(())
    }

    #[tokio::test]
    async fn uncommitted_registration_failure_preserves_files_and_sqlite() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
        installer
            .commit(&state, &first.font_id, Some(&first))
            .await?;
        installer.finish(&state).await?;
        let b = prepared(root.path(), "b.ttf", b"b")?;
        system.fail_register.store(true, Ordering::SeqCst);
        assert!(
            installer
                .install(&font, "2", &[b], Some(&first))
                .await
                .is_err()
        );
        assert!(installer.journal().exists());
        // Reconstruct installer to model a fresh process, preserving only disk and system state.
        let restarted = PlatformFontInstaller {
            paths: installer.paths.clone(),
            system: system.clone(),
        };
        assert!(restarted.recover(&state).await.is_err());
        assert_eq!(state.get_installed(&font.id).await?, Some(first.clone()));
        assert!(first.owned_files.iter().all(|p| p.exists()));
        assert_eq!(fs::read_dir(&system.root)?.count(), 2);
        assert!(restarted.journal().exists());
        Ok(())
    }

    #[tokio::test]
    async fn database_failure_has_no_receipt_and_committed_restart_can_finish() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
        installer
            .commit(&state, &first.font_id, Some(&first))
            .await?;
        installer.finish(&state).await?;
        let b = prepared(root.path(), "b.ttf", b"b")?;
        let uncommitted = record(
            &font,
            "2",
            installer
                .install(&font, "2", std::slice::from_ref(&b), Some(&first))
                .await?,
        );
        // Trigger a real SQLite write failure, without altering the existing record.
        let connection = rusqlite::Connection::open(installer.paths.database())?;
        connection.execute_batch("CREATE TRIGGER fail_update BEFORE UPDATE ON installed_fonts BEGIN SELECT RAISE(FAIL, 'injected commit failure'); END;")?;
        assert!(
            installer
                .commit(&state, &uncommitted.font_id, Some(&uncommitted))
                .await
                .is_err()
        );
        assert!(installer.recover(&state).await.is_err());
        assert!(first.owned_files.iter().all(|p| p.exists()));
        assert!(uncommitted.owned_files.iter().all(|p| p.exists()));
        let count: i64 =
            connection.query_row("SELECT COUNT(*) FROM operation_receipts", [], |r| r.get(0))?;
        assert_eq!(count, 1); // Only the earlier successful install committed.
        connection.execute_batch("DROP TRIGGER fail_update;")?;
        let committed = uncommitted;
        installer
            .commit(&state, &committed.font_id, Some(&committed))
            .await?;
        assert!(first.owned_files.iter().all(|p| p.exists()));
        installer.recover(&state).await?;
        assert!(first.owned_files.iter().all(|p| !p.exists()));
        assert!(committed.owned_files.iter().all(|p| p.exists()));
        assert_eq!(fs::read_dir(&system.root)?.count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn second_copy_failure_preserves_unverified_partial_file_and_journal() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let b = prepared(root.path(), "b.ttf", b"b")?;
        system.fail_copy.store(2, Ordering::SeqCst);
        assert!(installer.install(&font, "1", &[a, b], None).await.is_err());
        assert!(installer.recover(&state).await.is_err());
        assert!(installer.journal().exists());
        assert_eq!(fs::read_dir(&system.root)?.count(), 2);
        assert!(
            fs::read_dir(&system.root)?
                .filter_map(std::result::Result::ok)
                .any(|entry| fs::read(entry.path()).is_ok_and(|bytes| bytes == b"partial"))
        );
        assert!(state.get_installed(&font.id).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_failure_retains_journal_and_retries_after_commit() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let installed = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
        installer
            .commit(&state, &installed.font_id, Some(&installed))
            .await?;
        installer.finish(&state).await?;
        installer.uninstall(&installed).await?;
        installer.commit(&state, &font.id, None).await?;
        system.fail_remove.store(true, Ordering::SeqCst);
        assert!(installer.finish(&state).await.is_err());
        assert!(installer.journal().exists());
        assert!(installed.owned_files.iter().all(|p| p.exists()));
        installer.recover(&state).await?;
        assert!(!installer.journal().exists());
        assert!(installed.owned_files.iter().all(|p| !p.exists()));
        Ok(())
    }

    #[tokio::test]
    async fn unregister_and_refresh_failures_preserve_all_recovery_evidence() -> TestResult {
        for fail_unregister in [true, false] {
            let root = tempfile::tempdir()?;
            let (installer, system, state) = setup(root.path())?;
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
            installer
                .commit(&state, &first.font_id, Some(&first))
                .await?;
            installer.finish(&state).await?;
            let b = prepared(root.path(), "b.ttf", b"b")?;
            if fail_unregister {
                system.fail_unregister.store(true, Ordering::SeqCst);
            } else {
                system.fail_refresh.store(true, Ordering::SeqCst);
            }
            assert!(
                installer
                    .install(&font, "2", &[b], Some(&first))
                    .await
                    .is_err()
            );
            let before = system.registered.lock().map_err(|e| e.to_string())?.clone();
            assert!(installer.recover(&state).await.is_err());
            assert_eq!(
                *system.registered.lock().map_err(|e| e.to_string())?,
                before
            );
            assert!(installer.journal().exists());
            assert_eq!(fs::read_dir(&system.root)?.count(), 2);
            assert!(first.owned_files.iter().all(|p| p.exists()));
        }
        Ok(())
    }

    #[test]
    fn session_cleanup_can_retry_after_gdi_was_drained_before_registry_failure() -> TestResult {
        let references = std::cell::Cell::new(0);
        for _ in 0..2 {
            remove_session_reference(
                || {
                    references.set(references.get() + 1);
                    true
                },
                || Ok(references.replace(0)),
            )?;
            assert_eq!(references.get(), 0);
        }
        assert!(remove_session_reference(|| true, || Ok(0)).is_err());
        assert!(remove_session_reference(|| false, || Ok(1)).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn recovery_preserves_replaced_obsolete_files_in_both_directions() -> TestResult {
        for committed in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, system, state) = setup(root.path())?;
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
            installer
                .commit(&state, &first.font_id, Some(&first))
                .await?;
            installer.finish(&state).await?;
            let b = prepared(root.path(), "b.ttf", b"b")?;
            let next = record(
                &font,
                "2",
                installer.install(&font, "2", &[b], Some(&first)).await?,
            );
            if committed {
                installer.commit(&state, &next.font_id, Some(&next)).await?;
            }
            let obsolete = if committed {
                &first.owned_files[0]
            } else {
                &next.owned_files[0]
            };
            fs::write(obsolete, b"external replacement")?;
            let before = system.registered.lock().map_err(|e| e.to_string())?.clone();
            assert!(installer.recover(&state).await.is_err());
            assert_eq!(fs::read(obsolete)?, b"external replacement");
            assert_eq!(
                *system.registered.lock().map_err(|e| e.to_string())?,
                before
            );
            assert!(installer.journal().exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn uncommitted_recovery_preserves_missing_and_conflicting_files() -> TestResult {
        for conflict in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, system, state) = setup(root.path())?;
            let font = definition()?;
            let a = prepared(root.path(), "a.ttf", b"a")?;
            let b = prepared(root.path(), "b.ttf", b"b")?;
            let first = record(
                &font,
                "1",
                installer.install(&font, "1", &[a, b], None).await?,
            );
            installer
                .commit(&state, &first.font_id, Some(&first))
                .await?;
            installer.finish(&state).await?;
            installer.uninstall(&first).await?;
            let operation: Operation = serde_json::from_slice(&fs::read(installer.journal())?)?;
            let paths: Vec<_> = operation.old_hashes.keys().collect();
            fs::remove_file(paths[0])?;
            if conflict {
                fs::write(paths[1], b"replacement")?;
            } else {
                fs::remove_file(paths[1])?;
                let backup = operation.backup.as_ref().ok_or("missing snapshot")?;
                fs::write(
                    backup
                        .backup_directory
                        .join(paths[1].file_name().ok_or("missing name")?),
                    b"corrupt",
                )?;
            }
            let before = system.registered.lock().map_err(|e| e.to_string())?.clone();
            assert!(installer.recover(&state).await.is_err());
            assert!(!paths[0].exists());
            assert_eq!(
                *system.registered.lock().map_err(|e| e.to_string())?,
                before
            );
            assert!(installer.journal().exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_journal_invariants_do_not_mutate_files() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, _, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        installer.install(&font, "1", &[a], None).await?;
        let mut operation: Operation = serde_json::from_slice(&fs::read(installer.journal())?)?;
        let outside = root.path().join("unmanaged.ttf");
        fs::write(&outside, b"unmanaged")?;
        operation
            .target
            .insert(outside.clone(), file_hash(&outside)?);
        fs::write(installer.journal(), serde_json::to_vec(&operation)?)?;
        assert!(installer.recover(&state).await.is_err());
        assert_eq!(fs::read(outside)?, b"unmanaged");
        assert!(installer.journal().exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn committed_cleanup_refuses_dangling_symlink() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, _, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let b = prepared(root.path(), "b.ttf", b"b")?;
        let first = record(
            &font,
            "1",
            installer.install(&font, "1", &[a, b], None).await?,
        );
        installer
            .commit(&state, &first.font_id, Some(&first))
            .await?;
        installer.finish(&state).await?;
        installer.uninstall(&first).await?;
        installer.commit(&state, &font.id, None).await?;
        for path in &first.owned_files {
            fs::remove_file(path)?;
        }
        std::os::unix::fs::symlink(root.path().join("absent"), &first.owned_files[1])?;
        assert!(installer.recover(&state).await.is_err());
        assert!(!first.owned_files[0].exists());
        assert!(
            fs::symlink_metadata(&first.owned_files[1])?
                .file_type()
                .is_symlink()
        );
        Ok(())
    }

    #[tokio::test]
    async fn externally_replaced_file_blocks_entire_batch_before_mutation() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, system, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let b = prepared(root.path(), "b.ttf", b"b")?;
        let first = record(
            &font,
            "1",
            installer.install(&font, "1", &[a.clone(), b], None).await?,
        );
        installer
            .commit(&state, &first.font_id, Some(&first))
            .await?;
        installer.finish(&state).await?;
        let registration = system.registered.lock().map_err(|_| "lock")?.clone();
        let path = &first.owned_files[1];
        fs::write(path, b"external replacement")?;
        assert!(
            installer
                .install(&font, "2", &[a], Some(&first))
                .await
                .is_err()
        );
        assert!(installer.uninstall(&first).await.is_err());
        assert_eq!(fs::read(path)?, b"external replacement");
        assert_eq!(*system.registered.lock().map_err(|_| "lock")?, registration);
        assert_eq!(state.get_installed(&font.id).await?, Some(first));
        assert_eq!(fs::read_dir(&installer.paths.backups)?.count(), 0);
        assert!(!installer.journal().exists());
        Ok(())
    }

    #[test]
    fn recognizes_only_original_and_legacy_managed_filenames() {
        let hash = "a".repeat(64);
        for suffix in ["aaaaaaaaaaaa", "aaaaaaaaaaaa-1", &hash] {
            assert!(
                check_owned_name(
                    "family-name",
                    Path::new(&format!("family-name-{suffix}.ttf")),
                    &hash
                )
                .is_ok()
            );
        }
        for name in [
            "family-aaaaaaaaaaaa.ttf",
            "family-name-a.ttf",
            "family-name-aaaaaaaaaaaa-other.ttf",
            "family-name-bbbbbbbbbbbb.ttf",
        ] {
            assert!(check_owned_name("family-name", Path::new(name), &hash).is_err());
        }
    }

    #[tokio::test]
    async fn retirement_preserves_foreign_files_and_unverifiable_snapshots() -> TestResult {
        for corrupt in [false, true] {
            let root = tempfile::tempdir()?;
            let (installer, _, state) = setup(root.path())?;
            let font = definition()?;
            let mut current = None;
            for version in ["1", "2"] {
                let source = prepared(root.path(), &format!("{version}.ttf"), version.as_bytes())?;
                let outcome = installer
                    .install(&font, version, &[source], current.as_ref())
                    .await?;
                current = Some(record(&font, version, outcome));
                installer.commit(&state, &font.id, current.as_ref()).await?;
                installer.finish(&state).await?;
            }
            let current = current.ok_or("no installation")?;
            let backup = current.previous.as_ref().ok_or("no snapshot")?;
            let directory = &backup.backup_directory;
            let note = directory.join("mine.txt");
            fs::write(&note, b"keep")?;
            let manifest = directory.join("manifest.json");
            let hashes = read_manifest(&manifest)?;
            let saved = directory.join(
                hashes
                    .keys()
                    .next()
                    .and_then(|path| path.file_name())
                    .ok_or("missing file")?,
            );
            if corrupt {
                fs::write(&manifest, br#"{"bad":"one","bad":"two"}"#)?;
                assert!(read_manifest(&manifest).is_err());
                assert!(installer.restore(backup, &current).await.is_err());
                assert!(current.owned_files.iter().all(|path| path.exists()));
            }
            installer.uninstall(&current).await?;
            installer.commit(&state, &font.id, None).await?;
            installer.finish(&state).await?;
            assert_eq!(fs::read(note)?, b"keep");
            assert_eq!(saved.exists(), corrupt);
            assert_eq!(manifest.exists(), corrupt);
            assert!(!installer.journal().exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_snapshot_is_rejected_before_removing_current_font() -> TestResult {
        let root = tempfile::tempdir()?;
        let (installer, _, state) = setup(root.path())?;
        let font = definition()?;
        let a = prepared(root.path(), "a.ttf", b"a")?;
        let first = record(&font, "1", installer.install(&font, "1", &[a], None).await?);
        installer
            .commit(&state, &first.font_id, Some(&first))
            .await?;
        installer.finish(&state).await?;
        let missing = RollbackSnapshot {
            version: "0".into(),
            variant_ids: Vec::new(),
            backup_directory: root.path().join("missing"),
        };
        assert!(installer.restore(&missing, &first).await.is_err());
        fs::create_dir(&missing.backup_directory)?;
        assert!(installer.restore(&missing, &first).await.is_err());
        fs::write(missing.backup_directory.join("broken.ttf"), b"broken")?;
        assert!(installer.restore(&missing, &first).await.is_err());
        assert!(first.owned_files.iter().all(|p| p.exists()));
        Ok(())
    }
}
