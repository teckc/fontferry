//! Disposable native installation test. Neither the local endpoint nor the
//! temporary test key is accepted by the packaged application.
#[path = "../src/app_update.rs"]
mod app_update;

use anyhow::{Context, Result, ensure};
use app_update::PendingUpdate;
use std::{env, fs, path::PathBuf};
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_updater::UpdaterExt;

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(env::var("RUNNER_ENVIRONMENT")? == "github-hosted");
    let executable = PathBuf::from(env::var_os("FF_PREVIOUS").context("missing previous app")?);
    let port: u16 = env::var("FF_PORT")?.parse()?;
    let target = env!("CARGO_PKG_VERSION");
    let mut context = mock_context(noop_assets());
    context.package_info_mut().version = "0.2.0-alpha.8".parse()?;
    let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))?;
    let mut plugin = config["plugins"]["updater"].clone();
    plugin["dangerousInsecureTransportProtocol"] = true.into();
    context
        .config_mut()
        .plugins
        .0
        .insert("updater".into(), plugin);
    let app = mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .build(context)?;
    let key = env::var("FF_TEST_PUBLIC_KEY")?;
    ensure!(key != config["plugins"]["updater"]["pubkey"]);
    let updater = |path: &str, use_test_key: bool| -> Result<_> {
        let mut builder = app
            .updater_builder()
            .executable_path(&executable)
            .no_proxy()
            .timeout(std::time::Duration::from_secs(45))
            .endpoints(vec![format!("http://127.0.0.1:{port}/{path}").parse()?])?;
        if use_test_key {
            builder = builder.pubkey(&key);
        }
        Ok(builder.build()?)
    };
    let mut pending = PendingUpdate::default();
    let before = fs::read(&executable)?;
    for path in ["equal", "older"] {
        let offer = pending
            .check("stable".into(), updater(path, true)?)
            .await
            .map_err(anyhow::Error::msg)?;
        ensure!(offer.version.is_none());
    }
    let error = pending
        .check("stable".into(), updater("preview", true)?)
        .await
        .err()
        .context("preview offered on stable")?;
    ensure!(error.contains("预发布"));
    println!("PASS equal, downgrade and pre-release not offered on stable");
    for path in [
        "wrong-channel",
        "wrong-version",
        "wrong-key",
        "truncated",
        "corrupt",
        "busy",
        "valid",
    ] {
        let offer = pending
            .check("stable".into(), updater(path, path != "wrong-key")?)
            .await
            .map_err(anyhow::Error::msg)?;
        ensure!(offer.version.as_deref() == Some(target));
        let channel = if path == "wrong-channel" {
            "beta"
        } else {
            "stable"
        };
        let requested = if path == "wrong-version" {
            "0.2.9"
        } else {
            target
        };
        let mut verified = false;
        let result = pending
            .install(channel.into(), requested.into(), || {
                verified = true;
                if path == "busy" {
                    Err("busy".into())
                } else {
                    Ok(())
                }
            })
            .await;
        if path == "valid" {
            result.map_err(anyhow::Error::msg)?;
            ensure!(verified && fs::read(&executable)? != before);
            println!("PASS candidate installed");
        } else {
            let error = result.err().context("unexpected installation")?;
            ensure!(verified == (path == "busy"), "{path}: {error}");
            ensure!(fs::read(&executable)? == before);
            println!("PASS {path}: old application intact ({error})");
        }
    }
    Ok(())
}
