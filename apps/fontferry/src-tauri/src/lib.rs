mod cli;
mod commands;
use cli::{Cli, run_cli};

use std::{fs, num::NonZeroU16, sync::Arc};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use fontferry_core::{
    DeliveryPolicy, FontDefinition, FontEngine, FontFerryError, InstallCandidate, InstallReport,
    InstallRequest, InstallStage, InstalledFont, StateRepository, UpdateStatus,
};
use fontferry_platform::{
    AppPaths, CachedReleaseSource, CatalogVerifier, HttpClient, PlatformFontInstaller,
    SafeFontPreparer, SqliteState, load_embedded_or_cached, local_proxy_url,
    refresh_signed_catalog, saved_schedule_state, scan_font_awesome, update_daily_schedule,
};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};
use tauri_plugin_updater::UpdaterExt;
use tracing_subscriber::EnvFilter;
use url::Url;

const CATALOG_JSON: &str = include_str!("../../../../catalog/builtin/catalog.json");
const CATALOG_PUBLIC_KEY: &str = include_str!("../../../../catalog/public-key.txt");
const REMOTE_CATALOG: &str =
    "https://raw.githubusercontent.com/teckc/fontferry/catalog/catalog.json";
const REMOTE_CATALOG_SIGNATURE: &str =
    "https://raw.githubusercontent.com/teckc/fontferry/catalog/catalog.json.sig";
const GITHUB_PROXY_PORT_SETTING: &str = "github-proxy-port";

pub struct AppState {
    engine: Arc<FontEngine>,
    state: Arc<SqliteState>,
    http: Arc<HttpClient>,
    github_proxy_url: Option<Url>,
    pending_update: tokio::sync::Mutex<Option<(String, tauri_plugin_updater::Update)>>,
    paths: AppPaths,
    _log_guard: tracing_appender::non_blocking::WorkerGuard,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppState")
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Dashboard {
    tracked_ids: Vec<String>,
    user_source_ids: Vec<String>,
    fonts: Vec<FontDefinition>,
    installed: Vec<InstalledFont>,
    statuses: Vec<UpdateStatus>,
    activities: Vec<fontferry_core::Activity>,
    update_modes: std::collections::BTreeMap<String, &'static str>,
    schedule_enabled: Option<bool>,
    update_channel: String,
    github_proxy_port: Option<NonZeroU16>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallInput {
    font_id: String,
    version: Option<String>,
    variant_ids: Vec<String>,
    accept_license: bool,
    candidate: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstallFailure {
    kind: &'static str,
    message: String,
}

impl From<FontFerryError> for InstallFailure {
    fn from(error: FontFerryError) -> Self {
        let kind = match error {
            FontFerryError::CandidateChanged => "candidateChanged",
            FontFerryError::RecoveryRequired(_) => "recovery",
            FontFerryError::Network(_) | FontFerryError::RateLimited(_) => "network",
            _ => "other",
        };
        Self {
            kind,
            message: error.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkProbe {
    releases_error: Option<String>,
    download_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct ScheduleInput {
    enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppUpdate {
    available: bool,
    version: Option<String>,
    notes: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateCheckResult {
    statuses: Vec<UpdateStatus>,
    failures: Vec<String>,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Some(command) = cli.command {
        let runtime = tokio::runtime::Runtime::new().context("create Tokio runtime")?;
        return runtime.block_on(run_cli(command));
    }
    run_gui()
}

fn run_gui() -> Result<()> {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") {
                let _ignored = window.show();
                let _ignored = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            commands::dashboard,
            commands::check_font,
            commands::check_updates,
            commands::prepare_font_install,
            commands::install_font,
            commands::uninstall_font,
            commands::rollback_font,
            commands::save_source,
            commands::set_schedule,
            commands::set_automatic,
            commands::set_manual_version,
            commands::set_update_channel,
            commands::set_github_proxy_port,
            commands::probe_github_network,
            commands::check_app_update,
            commands::install_app_update,
            commands::refresh_catalog
        ])
        .run(tauri::generate_context!())
        .context("run Tauri application")
}

fn create_state() -> Result<AppState> {
    let paths = AppPaths::discover()?;
    let verifier = CatalogVerifier::from_base64(CATALOG_PUBLIC_KEY).ok();
    let catalog = load_embedded_or_cached(
        CATALOG_JSON.as_bytes(),
        &paths.catalog_cache_body(),
        &paths.catalog_cache_signature(),
        verifier.as_ref(),
    )
    .context("load catalog")?;
    let mut fonts = catalog.fonts;
    let _startup = fontferry_core::acquire_operation_lock(&paths.data.join("operations.lock"))?;
    let state = Arc::new(SqliteState::open(&paths.database())?);
    if let Some(observed) = scan_font_awesome() {
        state.save_scan_result(observed)?;
    }
    for source in state.list_user_sources()? {
        // A newly added built-in must not replace an existing user-defined source.
        fonts.retain(|font| font.id != source.id);
        fonts.push(source);
    }
    let github_proxy_port = state
        .get_setting::<Option<NonZeroU16>>(GITHUB_PROXY_PORT_SETTING)?
        .flatten();
    let http = Arc::new(HttpClient::with_github_proxy(github_proxy_port)?);
    let releases = Arc::new(CachedReleaseSource::new((*http).clone(), state.clone()));
    let engine = Arc::new(
        FontEngine::new(
            fonts,
            releases,
            http.clone(),
            Arc::new(SafeFontPreparer),
            Arc::new(PlatformFontInstaller::new(paths.clone())),
            state.clone(),
            paths.staging.clone(),
        )
        .with_operation_lock(paths.data.join("operations.lock")),
    );
    let log_guard = init_logging(&paths)?;
    Ok(AppState {
        engine,
        state,
        http,
        pending_update: tokio::sync::Mutex::new(None),
        github_proxy_url: github_proxy_port.map(local_proxy_url).transpose()?,
        paths,
        _log_guard: log_guard,
    })
}

fn init_logging(paths: &AppPaths) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    let appender = tracing_appender::rolling::daily(&paths.logs, "fontferry.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(writer)
        .finish();
    let _already_initialized = tracing::subscriber::set_global_default(subscriber);

    let mut logs: Vec<_> = fs::read_dir(&paths.logs)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("fontferry.log")
        })
        .collect();
    logs.sort_by_key(|entry| {
        entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
    });
    let remove_count = logs.len().saturating_sub(14);
    for entry in logs.into_iter().take(remove_count) {
        let _ignored = fs::remove_file(entry.path());
    }
    Ok(guard)
}

async fn check_all(engine: &FontEngine) -> Vec<std::result::Result<UpdateStatus, String>> {
    let mut statuses = Vec::new();
    for font in engine.fonts().await {
        statuses.push(
            engine
                .check_font(&font.id)
                .await
                .map_err(|error| format!("{}: {error}", font.id)),
        );
    }
    statuses
}
