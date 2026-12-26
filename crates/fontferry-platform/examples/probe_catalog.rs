//! Resolve upstream assets and parse fonts in temporary storage, without registration.
use fontferry_core::{
    ArtifactSource, FontDefinition, FontPreparer, ReleaseSource, VersionProvider, select_latest,
    select_release_assets,
};
use fontferry_platform::{HttpClient, SafeFontPreparer, parse_catalog};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn probe(client: &HttpClient, font: &FontDefinition, all: bool) -> Result<()> {
    let VersionProvider::GitHubRelease { channel, .. } = font.version_provider else {
        return Err("not a GitHub source".into());
    };
    let releases = if let Some(dir) = std::env::var_os("FONTFERRY_RELEASE_FIXTURES") {
        let file = std::path::PathBuf::from(dir).join(format!("{}.json", font.id));
        serde_json::from_slice(&std::fs::read(file)?)?
    } else {
        client.releases(font, &font.version_provider).await?
    };
    let release =
        select_latest(&releases, channel, &font.version_policy).ok_or("no eligible release")?;
    let mut ids = Vec::new();
    for variant in font.variants.iter().filter(|v| !v.web_only) {
        select_release_assets(font, release, std::slice::from_ref(&variant.id))?;
        if all || variant.default {
            ids.push(variant.id.clone());
        }
    }
    let staging = tempfile::tempdir()?;
    let files = client
        .download(
            font,
            font.artifact_provider.as_ref().ok_or("no artifact")?,
            release,
            &ids,
            staging.path(),
        )
        .await?;
    let prepared = SafeFontPreparer.prepare(&files, staging.path()).await?;
    if let Some(dir) = std::env::var_os("FONTFERRY_SPECIMENS") {
        let renderer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/render-specimen.sh");
        let status = std::process::Command::new("bash")
            .arg(renderer)
            .arg(dir)
            .arg(&font.id)
            .arg(&release.version)
            .args(prepared.iter().map(|f| &f.path))
            .status()?;
        if !status.success() {
            return Err("could not render font specimen".into());
        }
    }
    let families: std::collections::BTreeSet<_> = prepared.iter().map(|f| &f.family).collect();
    println!(
        "{} {}: {} files, {:?}",
        font.id,
        release.version,
        prepared.len(),
        families
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let catalog = parse_catalog(include_bytes!("../../../catalog/builtin/catalog.json"))?;
    let port = std::env::var_os("FONTFERRY_GITHUB_PROXY_PORT")
        .map(|value| value.to_string_lossy().parse())
        .transpose()?;
    let client = HttpClient::with_github_proxy(port)?;
    let mut ids = std::env::args().skip(1).peekable();
    let all = ids.next_if(|id| id == "--all-variants").is_some();
    if ids.peek().is_none() {
        return Err("provide one or more catalog IDs".into());
    }
    let mut failed = false;
    for id in ids {
        let font = catalog
            .fonts
            .iter()
            .find(|f| f.id == id)
            .ok_or_else(|| format!("unknown font {id}"))?;
        if let Err(error) = probe(&client, font, all).await {
            eprintln!("{id}: {error}");
            failed = true;
        }
    }
    if failed {
        return Err("catalog verification failed".into());
    }
    Ok(())
}
