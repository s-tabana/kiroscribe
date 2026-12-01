//! 起動のたびに、同梱の Native Messaging のホストを登録する。
//! 失敗しても起動は続ける。デバッグビルドは、利用者の登録を書き換えない。
//!
//! 実行中で消せなかった古い版は、起動したまま 1 分ごとに消し直す。

use std::path::PathBuf;
use std::time::Duration;

use kiroscribe_meeting_host::HostCleanup;
use tauri::Manager;

use crate::debug;
use crate::runtime::AppHandle;

/// 消し残したホストを、もう一度消すまでの間隔。
const CLEANUP_RETRY: Duration = Duration::from_secs(60);

pub fn register_on_startup(app: &AppHandle) {
    if !enabled() {
        return;
    }
    let version = app.package_info().version.to_string();
    let local = match app.path().local_data_dir() {
        Ok(local) => local,
        Err(_) => {
            debug::error(app, "meeting_host.register_failed", serde_json::json!({ "reason": "ローカルのアプリデータの場所が分かりません" }));
            return;
        }
    };
    match try_register(app, &version, &local) {
        Ok(cleanup) => {
            log_cleanup(app, &HostCleanup::default(), &cleanup);
            if !cleanup.deferred.is_empty() {
                spawn_cleanup_retry(app.clone(), version, local, cleanup);
            }
        }
        Err(err) => {
            debug::error(app, "meeting_host.register_failed", serde_json::json!({ "reason": err }));
            eprintln!("会議の検出のホストを登録できませんでした: {err}");
        }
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

fn try_register(app: &AppHandle, version: &str, local: &std::path::Path) -> Result<HostCleanup, String> {
    let resource = app.path().resource_dir().map_err(|_| "同梱のホストの場所が分かりません")?;
    let bundled = resource.join("browser-host").join(kiroscribe_meeting_host::HOST_EXE_NAME);
    kiroscribe_meeting_host::install_bundled_host(&bundled, version, local).map_err(|err| err.to_string())
}

fn spawn_cleanup_retry(app: AppHandle, version: String, local: PathBuf, mut previous: HostCleanup) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(CLEANUP_RETRY).await;
            match kiroscribe_meeting_host::cleanup_old_hosts(&local, &version) {
                Ok(cleanup) => {
                    let done = cleanup.deferred.is_empty();
                    log_cleanup(&app, &previous, &cleanup);
                    if done {
                        break;
                    }
                    previous = cleanup;
                }
                Err(err) => {
                    debug::error(&app, "meeting_host.cleanup_failed", serde_json::json!({ "reason": err.to_string() }));
                    break;
                }
            }
        }
    });
}

/// 消した版、まだ消せない版、別の理由で失敗した版を、前回と違うときだけ書く。パスは書かない。
fn log_cleanup(app: &AppHandle, previous: &HostCleanup, cleanup: &HostCleanup) {
    if !kiroscribe_meeting_host::cleanup_should_log(previous, cleanup) {
        return;
    }
    if !cleanup.removed.is_empty() {
        debug::info(app, "meeting_host.cleanup_removed", serde_json::json!({ "versions": cleanup.removed }));
    }
    if !cleanup.deferred.is_empty() {
        let versions: Vec<_> = cleanup
            .deferred
            .iter()
            .map(|item| serde_json::json!({ "version": item.version, "kind": item.kind }))
            .collect();
        debug::info(app, "meeting_host.cleanup_deferred", serde_json::json!({ "versions": versions }));
    }
    for item in &cleanup.failed {
        debug::error(app, "meeting_host.cleanup_failed", serde_json::json!({ "version": item.version, "kind": item.kind }));
    }
}
