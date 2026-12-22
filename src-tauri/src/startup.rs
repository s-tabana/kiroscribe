//! 起動時のデータの用意: 以前のアプリ（Kiroku）からの引き継ぎ、データベース、API キーの保存先。

use std::path::Path;

use kiroscribe_core::debug_log::{AppFixedFile, ExitReason, LogEvent, StartupOp, StartupTarget};
use kiroscribe_core::error::ErrorDiagnostic;
use kiroscribe_core::legacy;
use kiroscribe_core::secrets::{migrate_legacy_api_keys, platform_store, SecretStore};
use kiroscribe_core::settings::Settings;
use kiroscribe_core::Database;

use crate::runtime::AppHandle;

/// データベースのファイル名（アプリのデータフォルダの中）。
pub const DB_FILE: &str = "kiroscribe.db";

/// 起動時に開いたデータ。
pub struct Opened {
    pub db: Database,
    pub settings: Settings,
    pub secrets: Box<dyn SecretStore>,
    pub settings_migration_error: Option<ErrorDiagnostic>,
}

/// 起動時の失敗。利用者向けダイアログの文と、パスや外部エラー文を含まないログ用の構造化情報を分けて持つ。
#[derive(Debug, Clone)]
pub struct StartupFailure {
    pub user_message: String,
    pub op: StartupOp,
    pub target: StartupTarget,
    pub file: Option<AppFixedFile>,
    pub diagnostic: ErrorDiagnostic,
}

impl StartupFailure {
    pub fn to_log_event(&self) -> LogEvent {
        LogEvent::AppStartFailed {
            op: self.op,
            target: self.target,
            file: self.file,
            diagnostic: self.diagnostic,
        }
    }
}

/// アプリのデータフォルダを開く。
///
/// 改名前（Kiroku）のデータは、Kiroscribe のデータベースがまだない初回起動のときだけ引き継ぐ
/// （毎回引き継ぐと、Kiroscribe で消した API キーが旧アプリの分から戻ってしまう）。
/// 失敗したら、空のデータベースでは始めずに理由を返す（次回の起動でやり直せる）。
pub fn open_data(data_dir: &Path) -> Result<Opened, StartupFailure> {
    let db_path = data_dir.join(DB_FILE);
    let first_launch = !db_path.exists();
    if first_launch {
        if let Some(legacy_db) = legacy::legacy_database_path(data_dir) {
            legacy::migrate_database(&legacy_db, &db_path).map_err(|err| {
                let (target, file) = match err.side {
                    legacy::MigrateSide::Read => {
                        (StartupTarget::LegacyDatabase, AppFixedFile::KirokuDb)
                    }
                    legacy::MigrateSide::Write => {
                        (StartupTarget::Database, AppFixedFile::KiroscribeDb)
                    }
                };
                StartupFailure {
                    user_message: format!(
                        "以前のアプリ（Kiroku）のデータを引き継げませんでした: {err}"
                    ),
                    op: StartupOp::LegacyMigrate,
                    target,
                    file: Some(file),
                    diagnostic: ErrorDiagnostic::from_core(&err.source),
                }
            })?;
        }
    }
    let db = Database::open(&db_path).map_err(|err| StartupFailure {
        user_message: format!(
            "データベース（{}）を開けませんでした: {err}",
            db_path.display()
        ),
        op: StartupOp::DbOpen,
        target: StartupTarget::Database,
        file: Some(AppFixedFile::KiroscribeDb),
        diagnostic: ErrorDiagnostic::from_core(&err),
    })?;
    let (settings, migration_error) =
        db.load_settings_with_migration_error()
            .map_err(|err| StartupFailure {
                user_message: format!("設定を読み込めませんでした: {err}"),
                op: StartupOp::SettingsLoad,
                target: StartupTarget::Settings,
                file: None,
                diagnostic: ErrorDiagnostic::from_core(&err),
            })?;
    let settings_migration_error = migration_error.map(|err| {
        eprintln!(
            "文字起こしのモデルを {} へ移して保存できませんでした。次に設定を保存するときに書き込みます: {err}",
            kiroscribe_core::settings::DEFAULT_TRANSCRIPTION_MODEL
        );
        ErrorDiagnostic::from_core(&err)
    });
    let secrets = platform_store(data_dir).map_err(|err| StartupFailure {
        user_message: format!("API キーの保存先を開けませんでした: {err}"),
        op: StartupOp::SecretStoreOpen,
        target: StartupTarget::SecretStore,
        file: None,
        diagnostic: ErrorDiagnostic::from_core(&err),
    })?;
    if first_launch {
        // API キーは入力し直せるので、引き継げなくても起動は続ける
        if let Err(err) = migrate_legacy_api_keys(data_dir, secrets.as_ref()) {
            eprintln!("以前の Kiroku の API キーを引き継げませんでした: {err}");
        }
    }
    Ok(Opened {
        db,
        settings,
        secrets,
        settings_migration_error,
    })
}

/// 起動できなかったことを知らせるダイアログの題名。
pub const FAILURE_TITLE: &str = "Kiroscribe";

/// 起動できなかったことを、利用者に知らせる文。
pub fn failure_message(reason: &str) -> String {
    format!(
        "Kiroscribe を起動できませんでした。\n\n{reason}\n\n\
         データは変更していません。原因を取り除いてから、もう一度起動してください。"
    )
}

/// 起動時の失敗を、理由を知らせるダイアログで伝えてから、アプリを終了する。
/// リリース用のビルドにはコンソールがないので、ダイアログを出さないと、何も表示されないまま終了してしまう。
pub fn report_failure(app: &AppHandle, reason: &str) {
    crate::lifecycle::set_exit_reason(app, ExitReason::StartupFailed);
    let message = failure_message(reason);
    eprintln!("{message}");
    // E2E テスト用のビルドでは、ふつうは OS のダイアログは出さずに、出そうとしたことを記録して終了する（src/e2e.rs）。
    // 作業フォルダの設定で求められたときは、製品と同じダイアログを出す（UI オートメーションで確かめるテスト用）
    #[cfg(feature = "e2e")]
    if !crate::e2e::native_startup_dialog() {
        crate::e2e::record_message_dialog(FAILURE_TITLE, &message, "error");
        crate::debug::record(
            app,
            LogEvent::AppExit {
                reason: Some(ExitReason::StartupFailed),
            },
        );
        std::process::exit(1);
    }
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    let handle = app.clone();
    app.dialog()
        .message(message)
        .title(FAILURE_TITLE)
        .kind(MessageDialogKind::Error)
        .show(move |_| handle.exit(1));
}
