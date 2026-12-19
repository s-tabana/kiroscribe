//! デバッグ用のログ（`kiroscribe_core::debug_log`）を、アプリの各所から書く入口と、画面から呼ぶコマンド。
//!
//! ログは、アプリのデータの場所の `logs/` に書く。書き出し（「デバッグ用のログを保存…」）は
//! [`build_bundle`] でまとめる（後で「提出」から送るときも、同じ関数を使う）。

use std::path::Path;

use chrono::{DateTime, Local};
use kiroscribe_core::debug_bundle::{self, BundleInput, Environment, SafeSettings};
use kiroscribe_core::debug_log::{self, format_ms, DebugLog, LogEvent, VERBOSE_MS};
use kiroscribe_core::secrets::api_key_status_for_origin;
use kiroscribe_core::settings::custom_base_url_origin;
use kiroscribe_core::time::now_ms;
use kiroscribe_core::Database;
use serde::Serialize;
use serde_json::Value;
use tauri::{Manager, State};

use crate::error::{CmdResult, CommandError};
use crate::runtime::AppHandle;
use crate::state::AppState;

/// 「詳しい記録」の期限（UNIX ミリ秒）を保存するキー（settings テーブル）。
const VERBOSE_KEY: &str = "debugVerboseUntil";

/// アプリのデータの場所の `logs/` を開く。開けなくても、アプリは動かす（ログを書かないだけ）。
pub fn open(data_dir: &Path) -> Option<DebugLog> {
    match DebugLog::open(data_dir.join(debug_log::DIR_NAME)) {
        Ok(log) => Some(log),
        Err(err) => {
            eprintln!("デバッグ用のログのフォルダを作れませんでした: {err}");
            None
        }
    }
}

/// 保存してある「詳しい記録」の期限を読み込む（起動したときに呼ぶ）。
/// アプリを止めている間に期限が過ぎていたら、オフに戻したことをいまの日のログに書き、保存した期限を消す
/// （次に起動したときに、もう一度書かないように）。
pub fn restore_verbose(log: &DebugLog, db: &Database, now_ms: i64) {
    let saved = db.get_value(VERBOSE_KEY).ok().flatten();
    let until = saved.as_deref().and_then(|value| value.parse::<i64>().ok());
    log.set_verbose_until(until);
    let at = DateTime::from_timestamp_millis(now_ms).unwrap_or_else(|| Local::now().into());
    log.expire_verbose_at(at);
    let expired = log.take_expired();
    // 読めない値は、期限が過ぎたものと同じく消す
    if saved.is_some() && (expired.is_some() || until.is_none()) {
        let _ = db.delete_value(VERBOSE_KEY);
    }
}

/// アプリを動かしている間に「詳しい記録」の期限が過ぎてオフに戻ったら、保存した期限を消す
/// （次に起動したときに、オフに戻したことをもう一度書かないように）。
/// 書く側がデータベースの鍵を持ったまま書くこともあるので、別のスレッドで消す。
/// その間に利用者がオンにし直していたら（保存した期限が違えば）、消さない。
fn forget_expired(app: &AppHandle, log: &DebugLog) {
    let Some(until) = log.take_expired() else {
        return;
    };
    let app = app.clone();
    std::thread::spawn(move || {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        let db = state.db();
        if db.get_value(VERBOSE_KEY).ok().flatten() == Some(until.to_string()) {
            let _ = db.delete_value(VERBOSE_KEY);
        }
    });
}

/// 型付きの出来事をログに書き、「詳しい記録」の期限が過ぎていたら、保存した期限も消す。
fn record_log(app: &AppHandle, log: &DebugLog, event: LogEvent) {
    log.record(event);
    forget_expired(app, log);
}

/// 型付きの出来事を書く（ログを用意していなければ、何もしない）。
pub fn record(app: &AppHandle, event: LogEvent) {
    if let Some(log) = app.try_state::<DebugLog>() {
        record_log(app, &log, event);
    }
}

/// 設定を読み込む。OpenAI の文字起こしモデルの移行書き込みに失敗したときは、
/// 読み込みを続けつつエラー分類だけをデバッグ用のログに記録する（SET-008）。
pub fn load_settings(
    app: &AppHandle,
    db: &Database,
) -> kiroscribe_core::error::Result<kiroscribe_core::settings::Settings> {
    let (settings, migration_error) = db.load_settings_with_migration_error()?;
    if let Some(err) = migration_error {
        record(
            app,
            LogEvent::SettingsMigrationFailed {
                diagnostic: kiroscribe_core::error::ErrorDiagnostic::from_core(&err),
            },
        );
        eprintln!(
            "文字起こしのモデルを {} へ移して保存できませんでした。次に設定を保存するときに書き込みます: {err}",
            kiroscribe_core::settings::DEFAULT_TRANSCRIPTION_MODEL
        );
    }
    Ok(settings)
}

/// 「詳しい記録」がオンか。
pub fn verbose(app: &AppHandle) -> bool {
    app.try_state::<DebugLog>()
        .is_some_and(|log| log.verbose_until(now_ms()).is_some())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugLogStatus {
    /// 「詳しい記録」の期限（UNIX ミリ秒）。オフなら `null`
    pub verbose_until: Option<i64>,
}

fn status(app: &AppHandle) -> DebugLogStatus {
    DebugLogStatus {
        verbose_until: app.try_state::<DebugLog>().and_then(|log| log.verbose_until(now_ms())),
    }
}

#[tauri::command]
pub fn get_debug_log_status(app: AppHandle) -> DebugLogStatus {
    status(&app)
}

/// 「詳しい記録」を切り替える。オンにすると、いまから 24 時間だけ細かい出来事も書く。
#[tauri::command]
pub fn set_debug_verbose(app: AppHandle, state: State<'_, AppState>, enabled: bool) -> CmdResult<DebugLogStatus> {
    let log = app
        .try_state::<DebugLog>()
        .ok_or_else(|| CommandError("デバッグ用のログを書けない状態です".into()))?;
    let now = now_ms();
    let until = enabled.then_some(now + VERBOSE_MS);
    {
        let db = state.db();
        match until {
            Some(until) => db.set_value(VERBOSE_KEY, &until.to_string())?,
            None => db.delete_value(VERBOSE_KEY)?,
        }
    }
    log.set_verbose_until(until);
    let event = if enabled {
        LogEvent::LogVerboseStarted { until_ms: until }
    } else {
        LogEvent::LogVerboseStopped
    };
    record_log(&app, &log, event);
    Ok(status(&app))
}

/// 画面の出来事を書く。許可リスト（[`LogEvent::from_ui_ipc`]）で検証した定義済みの出来事と欄だけを残す。
#[tauri::command]
pub fn write_debug_log(app: AppHandle, level: String, event: String, fields: Option<Value>) {
    let Some(log) = app.try_state::<DebugLog>() else {
        return;
    };
    record_log(&app, &log, LogEvent::from_ui_ipc(&level, &event, fields));
}

/// 書き出す環境の情報。
fn environment(app: &AppHandle) -> Environment {
    let state = app.state::<AppState>();
    let settings = load_settings(app, &state.db()).ok();
    let custom_origin = settings
        .as_ref()
        .and_then(|s| custom_base_url_origin(&s.transcription_base_url));
    let keys = api_key_status_for_origin(state.secrets.as_ref(), custom_origin.as_deref()).ok();
    let now = now_ms();
    Environment {
        app_version: app.package_info().version.to_string(),
        os: debug_bundle::os_description(),
        os_build: debug_bundle::windows_build(),
        arch: std::env::consts::ARCH.to_string(),
        created_at: format_ms(now),
        verbose_until: app
            .try_state::<DebugLog>()
            .and_then(|log| log.verbose_until(now))
            .map(format_ms),
        settings: settings.map(|settings| SafeSettings::new(&settings, keys.as_ref())),
    }
}

/// ログのファイル・会議の検出の記録・環境の情報を、1 つの zip にまとめる（ファイルには書かない）。
/// zip の中身と、入れたものの名前を返す。「デバッグ用のログを保存…」と、後で作る「提出」の両方から使う。
pub fn build_bundle(app: &AppHandle) -> std::io::Result<(Vec<u8>, Vec<String>)> {
    let environment = environment(app);
    let record = crate::meeting_watch::export_record(app);
    let log_files = app.try_state::<DebugLog>().map(|log| log.files()).unwrap_or_default();
    debug_bundle::build_bundle(&BundleInput {
        log_files: &log_files,
        environment: &environment,
        meeting_record: &record,
    })
}

/// デバッグ用のログを、保存ダイアログで選ばれた場所に zip で保存する。zip に入れたファイルの数を返す。
/// 誤って他の種類のファイルを上書きしないよう、拡張子は .zip だけを受け付ける。
#[tauri::command(async)]
pub fn save_debug_bundle(app: AppHandle, path: String) -> CmdResult<usize> {
    let path = std::path::PathBuf::from(path);
    let is_zip = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip {
        return Err(CommandError("保存できるのは .zip ファイルだけです".into()));
    }
    record(&app, LogEvent::LogBundleSaving);
    let (bytes, names) =
        build_bundle(&app).map_err(|e| CommandError(format!("デバッグ用のログをまとめられませんでした: {e}")))?;
    std::fs::write(&path, bytes).map_err(|e| CommandError(format!("ファイルを保存できませんでした: {e}")))?;
    Ok(names.len())
}
