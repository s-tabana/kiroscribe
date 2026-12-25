//! 起動のたびに、同梱の Native Messaging のホストを登録する。
//! 失敗しても起動は続ける。デバッグビルドは、利用者の登録を書き換えない。
//!
//! 実行中で消せなかった古い版があるあいだは、起動したまま 1 分ごとに消し直す。

use std::path::PathBuf;
use std::time::Duration;

use kiroscribe_core::debug_log::{DeferredHostEntry, HostFailureKind, HostOp, LogEvent};
use kiroscribe_meeting_host::{HostCleanup, HostError};
use tauri::Manager;

use crate::debug;
use crate::runtime::AppHandle;

/// 消し残したホストを、もう一度消すまでの間隔。
const CLEANUP_RETRY: Duration = Duration::from_secs(60);

/// 登録に失敗した操作、失敗の種類、エラーの文。
type RegisterFailure = (HostOp, HostFailureKind, String);

pub fn register_on_startup(app: &AppHandle) {
    if !enabled() {
        return;
    }
    let version = app.package_info().version.to_string();
    let local = match app.path().local_data_dir() {
        Ok(local) => local,
        Err(_) => {
            debug::record(
                app,
                LogEvent::MeetingHostRegisterFailed {
                    op: HostOp::LocateLocalDataDir,
                    kind: HostFailureKind::NotFound,
                },
            );
            return;
        }
    };
    let registered = try_register(app, &version, &local);
    handle_registration(app, registered, |cleanup| {
        spawn_cleanup_retry(app.clone(), version, local, cleanup);
    });
}

/// 登録の結果をログに書く。実行中で消せなかった古い版があるときだけ、`retry` を呼ぶ。
pub(crate) fn handle_registration(
    app: &AppHandle,
    registered: Result<HostCleanup, RegisterFailure>,
    retry: impl FnOnce(HostCleanup),
) {
    match registered {
        Ok(cleanup) => {
            log_cleanup(app, &HostCleanup::default(), &cleanup);
            if !cleanup.deferred.is_empty() {
                retry(cleanup);
            }
        }
        Err((op, kind, detail)) => {
            debug::record(app, LogEvent::MeetingHostRegisterFailed { op, kind });
            eprintln!("会議の検出のホストを登録できませんでした: {detail}");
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

fn host_error_codes(err: &HostError) -> (HostOp, HostFailureKind) {
    let (op, kind) = err.log_codes();
    (HostOp::from_code(op), HostFailureKind::from_code(kind))
}

fn try_register(
    app: &AppHandle,
    version: &str,
    local: &std::path::Path,
) -> Result<HostCleanup, RegisterFailure> {
    let resource = app.path().resource_dir().map_err(|_| {
        (
            HostOp::LocateResourceDir,
            HostFailureKind::NotFound,
            "同梱のホストの場所が分かりません".to_string(),
        )
    })?;
    let bundled = resource
        .join("browser-host")
        .join(kiroscribe_meeting_host::HOST_EXE_NAME);
    kiroscribe_meeting_host::install_bundled_host(&bundled, version, local).map_err(|err| {
        let (op, kind) = host_error_codes(&err);
        (op, kind, err.to_string())
    })
}

fn spawn_cleanup_retry(app: AppHandle, version: String, local: PathBuf, previous: HostCleanup) {
    tauri::async_runtime::spawn(async move {
        retry_cleanup(&app, previous, || {
            kiroscribe_meeting_host::cleanup_old_hosts(&local, &version)
        })
        .await;
    });
}

/// 実行中で消せない古い版が無くなるか、ホストのフォルダを読めなくなるまで、`cleanup` を 1 分ごとに呼ぶ。
pub(crate) async fn retry_cleanup(
    app: &AppHandle,
    mut previous: HostCleanup,
    mut cleanup: impl FnMut() -> Result<HostCleanup, HostError>,
) {
    loop {
        tokio::time::sleep(CLEANUP_RETRY).await;
        match cleanup() {
            Ok(cleanup) => {
                let done = cleanup.deferred.is_empty();
                log_cleanup(app, &previous, &cleanup);
                if done {
                    break;
                }
                previous = cleanup;
            }
            Err(err) => {
                let (op, kind) = host_error_codes(&err);
                debug::record(
                    app,
                    LogEvent::MeetingHostCleanupFailed {
                        version: None,
                        op: Some(op),
                        kind,
                    },
                );
                break;
            }
        }
    }
}

/// 消した版、まだ消せない版、別の理由で失敗した版を、前回と違うときだけ書く。パスは書かない。
fn log_cleanup(app: &AppHandle, previous: &HostCleanup, cleanup: &HostCleanup) {
    if !kiroscribe_meeting_host::cleanup_should_log(previous, cleanup) {
        return;
    }
    if !cleanup.removed.is_empty() {
        debug::record(
            app,
            LogEvent::MeetingHostCleanupRemoved {
                versions: cleanup.removed.clone(),
            },
        );
    }
    if !cleanup.deferred.is_empty() {
        let versions: Vec<DeferredHostEntry> = cleanup
            .deferred
            .iter()
            .map(|item| DeferredHostEntry {
                version: item.version.clone(),
                kind: HostFailureKind::from_code(item.kind),
            })
            .collect();
        debug::record(app, LogEvent::MeetingHostCleanupDeferred { versions });
    }
    for item in &cleanup.failed {
        debug::record(
            app,
            LogEvent::MeetingHostCleanupFailed {
                version: Some(item.version.clone()),
                op: None,
                kind: HostFailureKind::from_code(item.kind),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::HostOp;
    use kiroscribe_meeting_host::REGISTRY_OP_CODES;

    #[test]
    fn every_registry_operation_code_maps_to_a_specific_host_operation() {
        assert_eq!(
            REGISTRY_OP_CODES.map(HostOp::from_code),
            [
                HostOp::ReadRegistry,
                HostOp::CreateRegistryKey,
                HostOp::WriteRegistry,
                HostOp::RemoveRegistry,
            ]
        );
    }
}
