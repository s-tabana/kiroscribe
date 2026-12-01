//! 設定の「会議の自動検出」が読む、信号の源の状態と、拡張機能のフォルダを開くコマンド。

use std::path::{Path, PathBuf};

use kiroscribe_core::meeting_status::{self, MeetingSignalStatus, OpenInstallError};
use tauri::{Manager, State};

use crate::error::{CmdResult, CommandError};
use crate::meeting_watch::MeetingState;
use crate::runtime::AppHandle;

/// 信号の源ごとの状態。検出のスレッドが入れ替えた、いまのスナップショットを返す。
#[tauri::command]
pub fn get_meeting_signal_status(state: State<'_, MeetingState>) -> MeetingSignalStatus {
    state.signal_status()
}

/// Chromium 系に読み込むフォルダと、Firefox 系の署名済み xpi のフォルダを開く。
/// どちらかが無くても、もう片方は開く。パスは画面へ返さない。
#[tauri::command]
pub fn open_meeting_extension(app: AppHandle) -> CmdResult<()> {
    let root = extension_root(&app).map_err(install_error)?;
    meeting_status::open_install_dirs(&root, open_dir).map_err(install_error)
}

/// `hello` と比べる、同梱の拡張機能の版。manifest が読めなければ、アプリの版を使う。
pub(crate) fn bundled_extension_version(app: &AppHandle) -> String {
    let fallback = app.package_info().version.to_string();
    let Ok(root) = extension_root(app) else {
        return fallback;
    };
    let Ok(text) = std::fs::read_to_string(root.join("manifest.json")) else {
        return fallback;
    };
    meeting_status::manifest_version(&text).unwrap_or(fallback)
}

fn install_error(err: OpenInstallError) -> CommandError {
    CommandError(err.message().to_string())
}

/// 同梱の `browser-extension`。開発時に同梱が無ければ、リポジトリのフォルダを使う。
fn extension_root(app: &AppHandle) -> Result<PathBuf, OpenInstallError> {
    if let Ok(resource) = app.path().resource_dir() {
        let bundled = resource.join("browser-extension");
        if bundled.join("manifest.json").is_file() {
            return Ok(bundled);
        }
    }
    #[cfg(debug_assertions)]
    {
        let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../browser-extension");
        if dev.join("manifest.json").is_file() {
            return Ok(dev);
        }
    }
    Err(OpenInstallError::MissingChromium)
}

fn open_dir(path: &Path) -> Result<(), ()> {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::record_opened_path(path);
        return Ok(());
    }
    #[cfg(all(not(feature = "e2e"), test))]
    {
        let _ = path;
        return Ok(());
    }
    #[cfg(all(not(feature = "e2e"), not(test)))]
    {
        tauri_plugin_opener::open_path(path, None::<&str>).map_err(|_| ())
    }
}
