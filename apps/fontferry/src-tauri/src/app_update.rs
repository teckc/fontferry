use serde::Serialize;
use tauri_plugin_updater::{Update, Updater};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppUpdate {
    available: bool,
    pub(crate) version: Option<String>,
    notes: Option<String>,
}

#[derive(Default)]
pub(crate) struct PendingUpdate(Option<(String, Update)>);

impl PendingUpdate {
    pub(crate) async fn check(
        &mut self,
        channel: String,
        updater: Updater,
    ) -> Result<AppUpdate, String> {
        self.0 = None;
        let Some(mut update) = updater.check().await.map_err(app_update_error)? else {
            return Ok(AppUpdate {
                available: false,
                version: None,
                notes: None,
            });
        };
        if channel == "stable"
            && update
                .version
                .split('+')
                .next()
                .is_some_and(|version| version.contains('-'))
        {
            return Err("稳定通道返回了预发布版本，已停止更新".into());
        }
        // The locked updater does not carry the manifest timeout over to the payload.
        update.timeout = Some(std::time::Duration::from_secs(30 * 60));
        let offer = AppUpdate {
            available: true,
            version: Some(update.version.clone()),
            notes: update.body.clone(),
        };
        // Keep the exact download URL and signature shown by this check. Never
        // replace the user's selection with a fresh /latest at install time.
        self.0 = Some((channel, update));
        Ok(offer)
    }

    pub(crate) async fn install<G>(
        &mut self,
        channel: String,
        version: String,
        lock: impl FnOnce() -> Result<G, String>,
    ) -> Result<(), String> {
        let (_, update) = self
            .0
            .take()
            .filter(|(selected, update)| selected == &channel && update.version == version)
            .ok_or_else(|| "更新版本或通道已变更，请重新检查程序更新".to_owned())?;
        let bytes = update
            .download(|_, _| {}, || {})
            .await
            .map_err(|e| e.to_string())?;

        let _guard = lock()?;
        update.install(bytes).map_err(|e| e.to_string())
    }
}
fn app_update_error(error: tauri_plugin_updater::Error) -> String {
    use tauri_plugin_updater::Error::*;
    match error {
        ReleaseNotFound | Serialization(_) => "更新通道暂无可用清单，请前往发行页获取安装包".into(),
        TargetNotFound(_) | TargetsNotFound(_) => {
            "此更新通道暂无适用于本机的安装包，请查看发行页".into()
        }
        _ => error.to_string(),
    }
}
