//! Native per-user smoke test for disposable Linux and macOS profiles.
use async_trait::async_trait;
use fontferry_core::{
    ArtifactProvider, ArtifactSource, DownloadedArtifact, FontDefinition, FontEngine,
    InstallRequest, Release, ReleaseAsset, ReleaseSource, Result, StateRepository, VersionProvider,
};
use fontferry_platform::{
    AppPaths, PlatformFontInstaller, SafeFontPreparer, SqliteState, parse_catalog,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

struct FiraFixtures {
    root: PathBuf,
    // Simulate a release page for the newer archive, pinned by native-font-smoke.sh.
    update_digest: String,
}

#[async_trait]
impl ReleaseSource for FiraFixtures {
    async fn releases(&self, _: &FontDefinition, _: &VersionProvider) -> Result<Vec<Release>> {
        Ok(["6.1", "6.2"]
            .into_iter()
            .map(|v| Release {
                version: v.into(),
                published_at: time::OffsetDateTime::UNIX_EPOCH,
                prerelease: false,
                assets: vec![ReleaseAsset {
                    id: None,
                    name: format!("Fira_Code_v{v}.zip"),
                    size: 0,
                    digest: (v == "6.2").then(|| self.update_digest.clone()),
                    url: "https://example.invalid/fixture".into(),
                }],
            })
            .collect())
    }
}

#[async_trait]
impl ArtifactSource for FiraFixtures {
    async fn download(
        &self,
        font: &FontDefinition,
        _: &ArtifactProvider,
        release: &Release,
        _: &[String],
        staging: &Path,
    ) -> Result<Vec<DownloadedArtifact>> {
        let name = format!("{}.zip", release.version);
        let path = staging.join(&name);
        std::fs::copy(self.root.join(name), &path)
            .map_err(|err| fontferry_core::FontFerryError::State(err.to_string()))?;
        Ok(vec![DownloadedArtifact {
            path,
            include_all: false,
            required_members: font.variants[0].archive_members.clone(),
        }])
    }
}

fn visible() -> std::io::Result<bool> {
    let output = if cfg!(target_os = "macos") {
        Command::new("swift")
            .args([
                "-e",
                "import CoreText; print(CTFontManagerCopyAvailableFontFamilyNames() as! [String])",
            ])
            .output()?
    } else {
        Command::new("fc-list").arg(":").arg("family").output()?
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).contains("Fira Code"))
}

fn assert_visible(expected: bool) -> std::io::Result<()> {
    // Font services propagate asynchronously. Check from a fresh process each time.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let found = visible()?;
        if found == expected {
            return Ok(());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Fira Code: expected visibility {expected}, got {found}"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(
        std::env::var_os("FONTFERRY_SMOKE_ROOT").ok_or("use the native smoke runner")?,
    );
    if !root.is_absolute() || !root.join("fixtures").is_dir() {
        return Err("missing isolated fixture directory".into());
    }
    if cfg!(target_os = "linux") {
        assert_eq!(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            Some(root.join("data").as_os_str())
        );
    } else if !cfg!(target_os = "macos")
        || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
    {
        return Err("requires an isolated Linux profile or hosted macOS runner".into());
    }
    let paths = AppPaths::discover()?;
    assert!(
        !paths.database().exists() && !visible()?,
        "not a clean test profile"
    );
    let state = Arc::new(SqliteState::open(&paths.database())?);
    use sha2::{Digest, Sha256};
    let fixtures = root.join("fixtures");
    let digest = Sha256::digest(std::fs::read(fixtures.join("6.2.zip"))?);
    let source = Arc::new(FiraFixtures {
        root: fixtures,
        update_digest: format!("sha256:{}", hex::encode(digest)),
    });
    let catalog = parse_catalog(include_bytes!("../../../catalog/builtin/catalog.json"))?;
    let engine = FontEngine::new(
        catalog.fonts,
        source.clone(),
        source,
        Arc::new(SafeFontPreparer),
        Arc::new(PlatformFontInstaller::new(paths.clone())),
        state.clone(),
        paths.staging.clone(),
    )
    .with_operation_lock(paths.data.join("operations.lock"));
    let id = "fira-code";
    let request = InstallRequest {
        font_id: id.into(),
        version: Some("6.1".into()),
        variant_ids: vec!["standard".into()],
        accept_license: false,
    };
    let first = engine.install(request).await?;
    assert_eq!(first.owned_files.len(), 5);
    assert_visible(true)?;
    let update = engine.check_font(id).await?;
    assert!(update.update_available);
    assert!(update.candidate_id.is_some());
    assert!(engine.update_installed(&update).await?.is_none());
    engine.set_automatic(id, true).await?;
    let second = engine
        .update_installed(&update)
        .await?
        .ok_or("automatic update skipped")?;
    assert_eq!(second.version, "6.2");
    assert_visible(true)?;
    let restored = engine.rollback(id).await?;
    assert_eq!(first.owned_files, restored.owned_files);
    assert_eq!(restored.version, "6.1");
    assert_visible(true)?;
    assert_eq!(engine.update_mode(id).await?, "paused");
    assert!(engine.update_installed(&update).await?.is_none());
    engine.uninstall(id).await?;
    assert_visible(false)?;
    assert!(state.list_installed().await?.is_empty());
    assert!(
        first
            .owned_files
            .iter()
            .chain(&second.owned_files)
            .all(|file| !file.exists())
    );
    println!("PASS Fira Code: 6.1 → 6.2 → 6.1; paused, uninstalled; system enumeration verified");
    Ok(())
}
