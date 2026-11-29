//! 起動のたびに、同梱の Native Messaging のホストを登録する。
//! 失敗しても起動は続ける。デバッグビルドは、利用者の登録を書き換えない。

use tauri::Manager;

use crate::debug;
use crate::runtime::AppHandle;

pub fn register_on_startup(app: &AppHandle) {
    if !enabled() {
        return;
    }
    if let Err(err) = try_register(app) {
        debug::error(app, "meeting_host.register_failed", serde_json::json!({ "reason": err }));
        eprintln!("会議の検出のホストを登録できませんでした: {err}");
    }
}

fn enabled() -> bool {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::register_native_host()
    }
    #[cfg(not(feature = "e2e"))]
    {
        !cfg!(debug_assertions)
    }
}

fn try_register(app: &AppHandle) -> Result<(), String> {
    let version = app.package_info().version.to_string();
    let resource = app.path().resource_dir().map_err(|_| "同梱のホストの場所が分かりません")?;
    let bundled = resource.join("browser-host").join(kiroscribe_meeting_host::HOST_EXE_NAME);
    let local = app.path().local_data_dir().map_err(|_| "ローカルのアプリデータの場所が分かりません")?;
    kiroscribe_meeting_host::install_bundled_host(&bundled, &version, &local).map_err(|err| err.to_string())
}
