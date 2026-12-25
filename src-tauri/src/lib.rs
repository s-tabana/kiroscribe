mod ai;
mod background;
mod commands;
mod companion;
mod debug;
#[cfg(feature = "e2e")]
mod e2e;
mod error;
mod help;
#[cfg(test)]
mod ipc_tests;
mod lifecycle;
mod log_submit;
mod meeting_signals;
mod meeting_watch;
mod native_host;
mod recording;
mod recording_check;
mod runtime;
mod startup;
mod state;
mod update;

use kiroscribe_core::debug_log::{ConfirmWithdrawReason, ExitReason, LogEvent, RestartKind};
use kiroscribe_core::time::now_ms;
use tauri::{Manager, RunEvent, WindowEvent};

use crate::ai::AiState;
use crate::background::{BackgroundState, AUTOSTART_ARG, MAIN_LABEL, POPUP_LABEL};
use crate::companion::COMPANION_LABEL;
use crate::lifecycle::LifecycleState;
use crate::meeting_watch::MeetingState;
use crate::recording::RecorderState;
use crate::runtime::Runtime;
use crate::state::AppState;
use crate::update::{UpdateState, UpdateTrust};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::<Runtime>::new()
        // 2 つ目を起動しようとしたら、常駐中のウィンドウを出すだけにする（会議の検出が二重にならないように）
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            background::show_main(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        // 長い録音を答えがなく止めたときの知らせ（recording_check.rs）。Rust 側からだけ出す
        .plugin(tauri_plugin_notification::init())
        // 更新の確認とインストールは Rust 側（update.rs）から呼ぶ。画面には権限を渡さない
        .plugin(tauri_plugin_updater::Builder::new().build());
    // 起動時に起動する登録は、Windows では自前で行う（background.rs の set_launch_at_login）。
    // 自動起動のライブラリは、ほかの OS でだけ使う
    #[cfg(not(windows))]
    let builder = builder.plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        Some(vec![AUTOSTART_ARG]),
    ));
    let builder = builder
        .setup(|app| {
            // ウィンドウを閉じる操作の扱い（下の on_window_event）が使うので、最初に用意する
            app.manage(BackgroundState::default());
            let lifecycle = LifecycleState::default();
            let panic_counters = lifecycle.counters();
            app.manage(lifecycle);
            let data_dir = app.path().app_data_dir()?;
            let started_at_ms = now_ms();
            let started_uptime_ms = kiroscribe_core::debug_log::os_uptime_ms();
            // デバッグ用のログは、データを開く前に用意する（開けなかった理由も書けるように）
            let prev_log = if let Some(log) = debug::open(&data_dir) {
                let prev = log.inspect_previous_session();
                lifecycle::install_panic_hook(
                    log.clone(),
                    panic_counters,
                    std::thread::current().id(),
                );
                app.manage(log);
                prev
            } else {
                None
            };
            let version = app.package_info().version.to_string();
            let autostart = std::env::args().any(|a| a == AUTOSTART_ARG);
            log_started(app.handle(), autostart);
            #[cfg(windows)]
            lifecycle::install_session_end_watcher(app.handle());
            let startup::Opened {
                db,
                settings,
                secrets,
                settings_migration_error,
            } = match startup::open_data(&data_dir) {
                Ok(opened) => opened,
                Err(failure) => {
                    debug::record(app.handle(), failure.to_log_event());
                    lifecycle::set_exit_reason(app.handle(), ExitReason::StartupFailed);
                    // 空のデータベースでは始めない。理由を知らせて、ダイアログが閉じられたら終了する
                    // （メインウィンドウは出さない。トレイや会議の検出も始めない）
                    startup::report_failure(app.handle(), &failure.user_message);
                    return Ok(());
                }
            };
            if let Some(diagnostic) = settings_migration_error {
                debug::record(
                    app.handle(),
                    LogEvent::SettingsMigrationFailed { diagnostic },
                );
            }
            if let Some(log) = app.try_state::<kiroscribe_core::debug_log::DebugLog>() {
                debug::restore_verbose(&log, &db, kiroscribe_core::time::Moment::now());
            }
            // アプリ内更新で再起動した直後か（下で、ウィンドウを出すかどうかを決める）
            let restart = update::take_restart(&db, &version, now_ms());
            let search_folders = db.load_search_folders().unwrap_or_default();
            if let Some(restart) = restart {
                let kind = match restart {
                    update::Restart::Manual => RestartKind::Manual,
                    update::Restart::Auto => RestartKind::Auto,
                };
                debug::record(app.handle(), LogEvent::AppRestartedAfterUpdate { kind });
            }
            lifecycle::on_startup_db_opened(
                app.handle(),
                &db,
                prev_log.as_ref(),
                restart.is_some(),
                started_at_ms,
                started_uptime_ms,
            );
            app.manage(UpdateState::new(
                settings.auto_update,
                update::auto_skip_version(&db),
            ));
            let trust = UpdateTrust::product();
            // E2E テスト用のビルドでだけ、追加の署名の公開鍵を試験用のものに替えられる（src/e2e.rs）
            #[cfg(feature = "e2e")]
            let trust = e2e::update_trust_override().unwrap_or(trust);
            app.manage(trust);
            app.manage(AppState::new(db, secrets));
            app.manage(RecorderState::default());
            app.manage(AiState::default());
            app.manage(MeetingState::default());

            let handle = app.handle().clone();
            // 会議の相棒の資料の索引（相棒がオンなら、裏で作り始める）
            companion::setup(&handle, &data_dir, &settings, search_folders);
            // トレイが使えない環境でも起動は続ける
            if let Err(err) = background::setup_tray(&handle, &settings) {
                eprintln!("タスクトレイを作成できませんでした: {err}");
            }
            background::apply_autostart(&handle, &settings);
            native_host::register_on_startup(&handle);
            meeting_watch::spawn(handle.clone());
            recording_check::spawn(handle.clone());
            update::spawn_auto_check(handle.clone());

            // Windows の起動時に自動で起動したときは、ウィンドウを出さずトレイに常駐する。
            // 更新による再起動では更新前と同じ引数で起動されるので、引数ではなく更新の種類で決める
            let show = update::show_window_on_launch(autostart, restart);
            if show {
                background::show_main(&handle);
            }
            #[cfg(feature = "e2e")]
            e2e::log_setup_done(&version, show);
            Ok(())
        })
        // メインウィンドウを閉じてもトレイに残す（会議の検出と録音を続けるため）。
        // ポップアップが OS 側から閉じられたときも、録音前の確認を取り下げる。
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                let quitting = window.state::<BackgroundState>().is_quitting();
                if window.label() == MAIN_LABEL && !quitting {
                    api.prevent_close();
                    let _ = window.hide();
                } else if window.label() == POPUP_LABEL {
                    meeting_watch::cancel_pending_confirm(
                        window.app_handle(),
                        ConfirmWithdrawReason::WindowClosed,
                    );
                } else if window.label() == COMPANION_LABEL {
                    companion::window::on_window_close_requested(window.app_handle());
                }
            }
            WindowEvent::Destroyed if window.label() == POPUP_LABEL => {
                meeting_watch::cancel_pending_confirm(
                    window.app_handle(),
                    ConfirmWithdrawReason::WindowDestroyed,
                );
            }
            WindowEvent::Destroyed if window.label() == COMPANION_LABEL => {
                companion::window::on_window_destroyed(window.app_handle());
            }
            _ => {}
        });
    #[allow(unused_mut)]
    let mut context = tauri::generate_context!();
    // E2E テスト用のビルドでだけ、データの場所や OS に出ていくものを差し替える（src/e2e.rs）
    #[cfg(feature = "e2e")]
    let builder = {
        e2e::prepare(&mut context);
        e2e::plugins(builder)
    };
    register_commands(builder)
        .build(context)
        .expect("Kiroscribe の起動に失敗しました")
        .run(|app, event| on_run_event(app, &event));
}

/// 起動したことを、アプリと OS のバージョンと一緒に、デバッグ用のログに書く。
fn log_started(app: &runtime::AppHandle, autostart: bool) {
    debug::record(
        app,
        LogEvent::AppStarted {
            app_version: app.package_info().version.to_string(),
            os: kiroscribe_core::debug_bundle::os_description(),
            os_build: kiroscribe_core::debug_bundle::windows_build(),
            arch: std::env::consts::ARCH,
            autostart,
        },
    );
}

/// アプリ全体の出来事。終了時は、録音中・仕上げ中なら上限時間まで停止と保存を待ってから終了を記録する。
fn on_run_event(app: &runtime::AppHandle, event: &RunEvent) {
    on_run_event_with_exit_wait(app, event, background::EXIT_RECORDING_WAIT);
}

fn on_run_event_with_exit_wait(
    app: &runtime::AppHandle,
    event: &RunEvent,
    recording_wait: std::time::Duration,
) {
    if let RunEvent::Exit = event {
        // `mark_quitting` より先に終了理由を確定する（未設定の終了が `TrayQuit` に上書きされないようにする）
        let reason = lifecycle::resolve_exit_reason(app);
        let exit_started = std::time::Instant::now();
        let prepared = app
            .try_state::<BackgroundState>()
            .is_some_and(|state| state.is_quitting());
        background::mark_quitting(app);
        companion::window::close_on_quit(app);
        let _exit_wait = background::begin_exit_wait(app);
        meeting_watch::shutdown(app);
        // 録音停止の待機と並行して、索引スレッドへ先に停止要求を送る
        companion::request_shutdown(app);
        let outcome = background::stop_recording_on_exit(app, recording_wait, prepared);
        let companion_wait = companion::shutdown_wait_for_exit(
            outcome != recording::StopOutcome::Idle,
            recording_wait,
            exit_started.elapsed(),
        );
        companion::shutdown_within(app, companion_wait);
        debug::record(
            app,
            LogEvent::AppExit {
                reason: Some(reason),
            },
        );
        lifecycle::mark_clean_exit_for_app(app, reason);
    }
}

/// 画面から呼べるコマンドを登録する（テストでも同じ一覧を登録して、画面側との食い違いを確かめる）。
fn register_commands(builder: tauri::Builder<Runtime>) -> tauri::Builder<Runtime> {
    builder.invoke_handler(tauri::generate_handler![
        commands::list_notes,
        commands::search_notes,
        commands::create_note,
        commands::get_note,
        commands::update_note,
        commands::delete_note,
        commands::get_settings,
        commands::dialog::save_settings,
        commands::get_api_key_status,
        commands::set_api_key,
        commands::get_model_list,
        commands::refresh_model_list,
        commands::export_markdown,
        companion::get_search_index_status,
        companion::add_search_folder,
        companion::remove_search_folder,
        companion::set_search_folder_no_content,
        companion::rebuild_search_index,
        companion::get_companion_state,
        companion::open_companion_file,
        companion::open_companion_note,
        companion::open_companion_page,
        companion::get_browser_profiles,
        companion::append_companion_result,
        companion::window::get_companion_window_state,
        companion::window::expand_companion_window,
        companion::window::collapse_companion_window,
        companion::window::close_companion_window,
        companion::window::resize_companion_window,
        companion::open_companion_note_in_main,
        companion::open_companion_detail,
        commands::save_markdown,
        recording::list_audio_devices,
        recording::list_segments,
        recording::list_transcript_breaks,
        recording::get_recording_status,
        recording::start_recording,
        recording::pause_recording,
        recording::resume_recording,
        recording::stop_recording,
        recording_check::answer_recording_check,
        recording::get_recording_check_remaining,
        meeting_watch::answer_meeting_confirm,
        ai::enhance_note,
        ai::cancel_ai,
        ai::list_chat_messages,
        ai::clear_chat_messages,
        ai::send_chat_message,
        background::get_popup_state,
        background::close_popup,
        background::open_note_from_popup,
        background::open_settings_from_popup,
        meeting_signals::get_meeting_signal_status,
        meeting_signals::open_meeting_extension,
        debug::get_debug_log_status,
        debug::set_debug_verbose,
        debug::write_debug_log,
        debug::save_debug_bundle,
        log_submit::submit_debug_logs,
        help::get_guide,
        help::get_release_notes,
        help::open_external,
        update::get_app_version,
        update::get_update_status,
        update::check_for_update,
        update::install_update,
        update::take_update_notice,
    ])
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn read_json(path: &Path) -> serde_json::Value {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("{} を読めません: {err}", path.display()));
        serde_json::from_str(&text)
            .unwrap_or_else(|err| panic!("{} が JSON ではありません: {err}", path.display()))
    }

    /// バージョンは package.json を正とし、Cargo（ワークスペース）と tauri.conf.json がそれに合っていること。
    /// ずれると、画面に出るバージョン・インストーラ・更新の判定が食い違う。
    // [UPD-017]
    #[test]
    fn versions_are_consistent() {
        let tauri_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = tauri_dir.parent().unwrap();

        let package = read_json(&root.join("package.json"));
        let version = package["version"]
            .as_str()
            .expect("package.json の version");
        assert_eq!(
            env!("CARGO_PKG_VERSION"),
            version,
            "Cargo.toml（workspace.package.version）と package.json"
        );

        // tauri.conf.json は package.json を参照する（参照先がこの package.json であること）
        let conf = read_json(&tauri_dir.join("tauri.conf.json"));
        let reference = conf["version"]
            .as_str()
            .expect("tauri.conf.json の version");
        assert!(
            reference.ends_with("package.json"),
            "tauri.conf.json の version は package.json への参照にする（現在: {reference}）"
        );
        assert_eq!(
            tauri_dir.join(reference).canonicalize().unwrap(),
            root.join("package.json").canonicalize().unwrap()
        );

        let lock = read_json(&root.join("package-lock.json"));
        assert_eq!(lock["version"].as_str(), Some(version), "package-lock.json");
        assert_eq!(
            lock["packages"][""]["version"].as_str(),
            Some(version),
            "package-lock.json（packages）"
        );
    }

    /// 待ち時間の本来の値。E2E テスト用のビルド（feature `e2e`）では設定で縮められるので、
    /// 製品の値はここで確かめておく（会議の開始・終了の確定は meetings、API の再試行は retry のテストにある）。
    // [UPD-001][MTG-007][MTG-008][MTG-137][ERR-006][TRY-014][POP-024]
    #[cfg(not(feature = "e2e"))]
    #[test]
    fn waits_have_their_product_values() {
        use std::time::Duration;
        assert_eq!(
            crate::update::first_check_delay(),
            Duration::from_secs(20),
            "起動から最初の更新の確認まで"
        );
        assert_eq!(
            crate::meeting_watch::poll_interval(),
            Duration::from_secs(2),
            "会議の検出を調べる間隔"
        );
        assert_eq!(
            crate::meeting_watch::CONFIRM_TIMEOUT_MS,
            60_000,
            "録音前の確認を取り下げるまで"
        );
        assert_eq!(
            crate::background::EXIT_RECORDING_WAIT,
            Duration::from_secs(4),
            "終了時の録音停止の待機上限"
        );
        let tracker = kiroscribe_core::meetings::MeetingTracker::default();
        assert_eq!(tracker.start_confirm_ms, 4_000, "会議の開始を確定するまで");
        assert_eq!(
            tracker.end_grace_ms, 20_000,
            "会議が見えなくなってから録音を止めるまで"
        );
        assert_eq!(
            tracker.capture_only_end_grace_ms,
            kiroscribe_core::meetings::CAPTURE_ONLY_END_GRACE_MS,
            "録音セッションだけを根拠にした会議を録音しているときの終了の猶予"
        );
        assert_eq!(
            kiroscribe_core::meetings::CAPTURE_ONLY_END_GRACE_MS,
            5 * 60 * 1_000
        );
        let retry = kiroscribe_core::retry::RetryPolicy::default();
        assert_eq!(retry.max_attempts, 4);
        assert_eq!(
            (retry.base_delay, retry.max_delay),
            (Duration::from_secs(1), Duration::from_secs(8))
        );
    }

    /// アプリ内更新の配布元と公開鍵が設定されていること（欠けると更新の確認が常に失敗する）。
    // [UPD-003][REL-007]
    #[test]
    fn updater_is_configured() {
        let conf = read_json(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json"));
        assert_eq!(conf["bundle"]["createUpdaterArtifacts"], true);
        let updater = &conf["plugins"]["updater"];
        assert_eq!(
            updater["endpoints"],
            serde_json::json!([
                "https://github.com/s-tabana/kiroscribe/releases/latest/download/latest.json"
            ])
        );
        assert_eq!(updater["windows"]["installMode"], "passive");
        let pubkey = updater["pubkey"].as_str().expect("公開鍵");
        assert!(
            pubkey.len() > 100 && !pubkey.contains(char::is_whitespace),
            "公開鍵は 1 行の base64 文字列"
        );
    }
}
