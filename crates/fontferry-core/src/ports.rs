use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    FontDefinition, Release, Result,
    catalog::{ArtifactProvider, VersionProvider},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstalledFont {
    pub font_id: String,
    pub version: String,
    pub variant_ids: Vec<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub installed_at: OffsetDateTime,
    pub owned_files: Vec<PathBuf>,
    pub previous: Option<RollbackSnapshot>,
    pub manual_version: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RollbackSnapshot {
    pub version: String,
    pub variant_ids: Vec<String>,
    pub backup_directory: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObservedFont {
    pub font_id: String,
    pub detected_version: Option<String>,
    pub manual_version: Option<String>,
    pub observed_files: Vec<PathBuf>,
    #[serde(with = "time::serde::rfc3339")]
    pub scanned_at: OffsetDateTime,
}

#[derive(Clone, Debug)]
pub struct DownloadedArtifact {
    pub path: PathBuf,
    pub required_members: Vec<String>,
    pub include_all: bool,
}

#[derive(Clone, Debug)]
pub struct PreparedFont {
    pub path: PathBuf,
    pub family: String,
    pub style: String,
    pub postscript_name: Option<String>,
    pub version: Option<String>,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct InstallOutcome {
    pub owned_files: Vec<PathBuf>,
    pub previous_snapshot: Option<RollbackSnapshot>,
    pub restart_recommended: bool,
    pub warnings: Vec<String>,
}

#[async_trait]
pub trait ReleaseSource: Send + Sync {
    /// Re-fetch an explicit tag without replacing the latest-version cache.
    async fn releases_for(
        &self,
        font: &FontDefinition,
        _tag: Option<&str>,
    ) -> Result<Vec<Release>> {
        self.releases(font, &font.version_provider).await
    }

    async fn releases(
        &self,
        font: &FontDefinition,
        provider: &VersionProvider,
    ) -> Result<Vec<Release>>;
}

#[async_trait]
pub trait ArtifactSource: Send + Sync {
    async fn download(
        &self,
        font: &FontDefinition,
        provider: &ArtifactProvider,
        release: &Release,
        variant_ids: &[String],
        staging_directory: &Path,
    ) -> Result<Vec<DownloadedArtifact>>;
}

#[async_trait]
pub trait FontPreparer: Send + Sync {
    async fn prepare(
        &self,
        downloaded: &[DownloadedArtifact],
        staging_directory: &Path,
    ) -> Result<Vec<PreparedFont>>;
}

#[async_trait]
pub trait FontInstaller: Send + Sync {
    /// Resolve a durable operation using the database as the commit authority.
    async fn recover(&self, _state: &dyn StateRepository) -> Result<()> {
        Ok(())
    }

    /// Complete cleanup only after the database has committed.
    async fn finish(&self, state: &dyn StateRepository) -> Result<()> {
        self.recover(state).await
    }

    /// Commit the ownership change. Durable installers override this to bind
    /// the database transaction to their journal before cleanup is permitted.
    async fn commit(
        &self,
        state: &dyn StateRepository,
        font_id: &str,
        installed: Option<&InstalledFont>,
    ) -> Result<()> {
        match installed {
            Some(installed) => state.save_installed(installed).await,
            None => state.remove_installed(font_id).await,
        }
    }

    async fn install(
        &self,
        font: &FontDefinition,
        version: &str,
        prepared: &[PreparedFont],
        previous: Option<&InstalledFont>,
    ) -> Result<InstallOutcome>;

    async fn uninstall(&self, installed: &InstalledFont) -> Result<()>;

    async fn restore(
        &self,
        snapshot: &RollbackSnapshot,
        current: &InstalledFont,
    ) -> Result<InstallOutcome>;
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePolicy {
    #[default]
    Manual,
    Automatic(String),
    Paused,
}

#[async_trait]
pub trait StateRepository: Send + Sync {
    /// Atomically change ownership and record the exact journal that committed.
    /// Repositories without durable receipts must not silently fall back to save.
    async fn commit_operation(
        &self,
        _operation_id: &str,
        _journal_digest: &str,
        _font_id: &str,
        _before: Option<&InstalledFont>,
        _after: Option<&InstalledFont>,
    ) -> Result<()> {
        Err(crate::FontFerryError::State(
            "durable operation receipts are unsupported".into(),
        ))
    }

    async fn has_operation_receipt(
        &self,
        _operation_id: &str,
        _journal_digest: &str,
        _font_id: &str,
        _after: Option<&InstalledFont>,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn policy(&self, font_id: &str) -> Result<UpdatePolicy>;
    async fn set_policy(&self, font_id: &str, policy: UpdatePolicy) -> Result<()>;
    async fn list_installed(&self) -> Result<Vec<InstalledFont>>;
    async fn get_installed(&self, font_id: &str) -> Result<Option<InstalledFont>>;
    async fn save_installed(&self, installed: &InstalledFont) -> Result<()>;
    async fn remove_installed(&self, font_id: &str) -> Result<()>;
    async fn is_license_accepted(&self, font_id: &str, revision: &str) -> Result<bool>;
    async fn accept_license(&self, font_id: &str, revision: &str) -> Result<()>;
    async fn append_activity(&self, activity: &Activity) -> Result<()>;
    async fn get_observed(&self, _font_id: &str) -> Result<Option<ObservedFont>> {
        Ok(None)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub id: String,
    pub font_id: Option<String>,
    pub level: ActivityLevel,
    pub message: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActivityLevel {
    Info,
    Warning,
    Error,
}
