//! Exercise the locked updater against an existing signed release, without
//! touching the desktop app, release credentials, tags, or update channels.
use anyhow::{Context, Result, ensure};
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_updater::UpdaterExt;

#[tokio::main]
async fn main() -> Result<()> {
    let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))?;
    let mut context = mock_context(noop_assets());
    context.package_info_mut().version = "0.2.0-alpha.7".parse()?;
    context
        .config_mut()
        .plugins
        .0
        .insert("updater".into(), config["plugins"]["updater"].clone());
    let app = mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .build(context)?;
    let dir = tempfile::tempdir()?;
    let executable = dir.path().join("FontFerry.AppImage");
    #[cfg(target_os = "linux")]
    {
        let old = std::env::args_os()
            .nth(1)
            .context("expected verified alpha.7 AppImage")?;
        std::fs::copy(old, &executable)?;
    }
    let updater = app
        .updater_builder()
        .executable_path(&executable)
        .endpoints(vec![
            "https://github.com/teckc/fontferry/releases/download/v0.2.0-alpha.8/latest.json"
                .parse()?,
        ])?
        .build()?;
    let update = updater.check().await?.context("missing upgrade")?;
    ensure!(update.version == "0.2.0-alpha.8");
    let bytes = update.download(|_, _| {}, || {}).await?;
    ensure!(!bytes.is_empty() && update.verify(&bytes[1..]).is_err());
    println!(
        "PASS signed updater download and rejection of truncated payload: {}",
        update.version
    );
    #[cfg(target_os = "linux")]
    {
        let before = std::fs::read(&executable)?;
        ensure!(update.install(&bytes[1..]).is_err());
        ensure!(std::fs::read(&executable)? == before);
        update.install(&bytes)?;
        ensure!(std::fs::read(&executable)? == bytes);
        println!("PASS disposable AppImage replacement; original retained on rejection");
    }
    Ok(())
}
