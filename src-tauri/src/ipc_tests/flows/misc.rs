//! 書き出し・外部ブラウザ・終了など、そのほかのコマンド。

use kiroscribe_core::transcript::Speaker;
use serde_json::{json, Value};

use super::super::fixture::{wait_until, Harness};

/// ファイルへの保存: 文字コードは UTF-8（BOM なし）で、内容は「Markdown をコピー」と同じ。
/// Markdown・テキスト以外の拡張子には書かない。
// [SHR-009][SHR-010][SHR-011]
#[test]
fn markdown_is_saved_as_utf8_only_to_markdown_or_text_files() {
    let h = Harness::new();
    let note = h.note("週次定例", "- リリース日を決める");
    {
        let state = h.state();
        let db = state.db();
        db.save_enhanced_notes(&note, "## 決定事項\n- リリースは 12/5", None)
            .unwrap();
        db.add_segment(&note, Speaker::Them, 1_000, 2_000, "来週の火曜はどうですか")
            .unwrap();
    }
    let options = json!({ "minutes": true, "notes": true, "transcript": true });
    let exported = h.ok(
        "export_markdown",
        json!({ "noteId": note, "options": options }),
    );
    let markdown = exported["markdown"].as_str().unwrap();
    for part in [
        "# 週次定例",
        "リリースは 12/5",
        "- リリース日を決める",
        "来週の火曜はどうですか",
    ] {
        assert!(
            markdown.contains(part),
            "書き出しに「{part}」がない: {markdown}"
        );
    }
    let dir = h.fixture.file("save-markdown");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 受け付ける拡張子（大文字小文字は問わない）
    for name in [
        "議事録.md",
        "議事録.MD",
        "議事録.markdown",
        "議事録.txt",
        "議事録.Txt",
    ] {
        let path = dir.join(name);
        let saved = h.ok(
            "save_markdown",
            json!({ "noteId": note, "options": options, "path": path }),
        );
        assert_eq!(saved, Value::Null);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            bytes,
            markdown.as_bytes(),
            "{name}: 「Markdown をコピー」と同じ内容を UTF-8 で書く"
        );
        assert!(
            !bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "{name}: BOM を付けている"
        );
    }

    // ほかの拡張子・拡張子なしには書かない
    for name in ["議事録.exe", "議事録.docx", "議事録", "md", "議事録.md.bak"] {
        let path = dir.join(name);
        let err = h
            .call(
                "save_markdown",
                json!({ "noteId": note, "options": options, "path": path }),
            )
            .unwrap_err();
        assert_eq!(
            err, "保存できるのは .md / .markdown / .txt ファイルだけです",
            "{name}"
        );
        assert!(!path.exists(), "{name}: 断ったのにファイルを書いている");
    }

    // 書けなかったときは、理由を返す
    let path = dir.join("ないフォルダ").join("議事録.md");
    let err = h
        .call(
            "save_markdown",
            json!({ "noteId": note, "options": options, "path": path }),
        )
        .unwrap_err();
    assert!(err.starts_with("ファイルを保存できませんでした: "), "{err}");
    assert!(!path.exists());
}

/// 既定のブラウザで開くのは https:// の URL だけ。コマンドの失敗は、1 つの文字列で画面に渡る。
// [SEC-008][KEY-013][IPC-006]
#[test]
fn only_https_links_are_opened_in_the_browser() {
    let h = Harness::new();
    let log = h.fixture.file("opened-urls.log");

    let long = format!("https://example.com/{}", "a".repeat(2048));
    for url in [
        "http://example.com/",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "mailto:someone@example.com",
        "https://user:pass@example.com/",
        "https://example.com@evil.example/",
        "https://",
        "https://example.com/\u{0007}",
        "example.com",
        "",
        long.as_str(),
    ] {
        // 画面の invoke の reject の値が、そのまま 1 つの文字列（JSON の文字列）になっている
        let rejected =
            super::super::invoke(&h.window, "open_external", json!({ "url": url })).unwrap_err();
        assert_eq!(
            rejected,
            Value::String("このリンクは開けません（https:// で始まるリンクだけを開けます）".into()),
            "{url}"
        );
    }
    assert!(!log.exists(), "断った URL を開こうとしている");

    assert_eq!(
        h.ok(
            "open_external",
            json!({ "url": "https://example.com/docs?x=1#top" })
        ),
        Value::Null
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        "https://example.com/docs?x=1#top"
    );
}

/// 終了の前に、録音を止めて、最後の発話の文字起こしが終わるのを待つ。
// [TRY-005]
#[test]
fn quitting_stops_the_recording_and_waits_for_the_last_transcript() {
    let h = Harness::new();
    let note = h.note("終了のテスト", "");
    h.record_until_transcribed(&note);
    // 自分の発話が区切られた直後から 1.2 秒後は、次の発話の途中にあたる
    let known = h.segments(&note).len();
    wait_until("次の自分の発話", || {
        h.segments(&note)
            .into_iter()
            .skip(known)
            .find(|segment| segment["speaker"] == "me")
    });
    std::thread::sleep(std::time::Duration::from_millis(1200));
    *h.fixture.api.transcription_delay.lock().unwrap() = std::time::Duration::from_millis(800);
    let sent = h.transcriptions().len();

    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move { crate::background::prepare_quit(&handle).await });

    // 片づけが済んだ時点で、録音は止まり、話している途中だった発話まで保存されている
    assert_eq!(h.recording_state(), "idle");
    assert!(
        h.transcriptions().len() > sent,
        "話している途中だった発話を、文字起こしに回していない"
    );
    assert_eq!(
        h.segments(&note).len(),
        h.transcriptions().len(),
        "送った発話の文字起こしが保存される前に、終了へ進んでいる"
    );
    use tauri::Manager;
    assert!(h
        .app
        .state::<crate::background::BackgroundState>()
        .is_quitting());
}

/// 録音を止めた直後の文字起こしの仕上げ中に終了しても、仕上げが終わって発話が保存されるまで待つ。
// [TRY-005]
#[test]
fn quitting_during_finishing_waits_for_the_last_transcript() {
    let h = Harness::new();
    let note = h.note("仕上げ中の終了のテスト", "");
    h.record_until_transcribed(&note);

    *h.fixture.api.transcription_delay.lock().unwrap() = std::time::Duration::from_millis(1200);
    let sent = h.transcriptions().len();
    wait_until("仕上げ待ち用の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });

    let segments_while_finishing = h.segments(&note).len();
    assert!(
        segments_while_finishing < h.transcriptions().len(),
        "文字起こしが完了する前に仕上げ中の検証へ入れていない"
    );

    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move { crate::background::prepare_quit(&handle).await });

    // stopping.join() の前に、仕上げが終わって最後の発話の文字起こしまで保存されていること
    assert_eq!(
        h.recording_state(),
        "idle",
        "仕上げの完了を待たずに prepare_quit が戻っている"
    );
    assert!(
        h.segments(&note).len() > segments_while_finishing,
        "仕上げ中の発話が保存されないまま終了へ進んでいる"
    );
    assert_eq!(
        h.segments(&note).len(),
        h.transcriptions().len(),
        "送った発話の文字起こしが保存される前に終了へ進んでいる"
    );
    use tauri::Manager;
    assert!(h
        .app
        .state::<crate::background::BackgroundState>()
        .is_quitting());

    stopping.join().unwrap().unwrap();
    *h.fixture.api.transcription_delay.lock().unwrap() = std::time::Duration::ZERO;
}

/// トレイのメニューの「会議を検出したら自動で録音」は、設定を入れ替えて保存し、開いている画面に知らせる。
// [TRY-004]
#[test]
fn the_tray_toggle_saves_the_setting_and_tells_the_windows() {
    let h = Harness::new();
    assert!(h.settings().auto_record_meetings, "最初はオン");
    h.save_settings(|settings| settings.my_name = "田中".into());

    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    assert!(!h.settings().auto_record_meetings, "オフにして保存する");
    assert_eq!(h.ok("get_settings", json!({}))["autoRecordMeetings"], false);
    // 開いている設定画面が追従できるよう、保存した設定をそのまま知らせる
    let told = h.events("settings-changed");
    assert_eq!(
        told.len(),
        1,
        "設定画面の「設定を保存」では知らせない（知らせるのは、画面の外で変わったとき）"
    );
    assert_eq!(told[0], h.ok("get_settings", json!({})));
    assert_eq!(told[0]["myName"], "田中", "ほかの設定は変えない");

    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    assert!(h.settings().auto_record_meetings);
    assert_eq!(h.events("settings-changed").len(), 2);
    assert_eq!(h.events("settings-changed")[1]["autoRecordMeetings"], true);
}

/// 自動録音の保存値が変わったときと、トレイで保存したときに通し番号を 1 つ進め、設定の読み取り・保存の応答・`settings-changed` の通知に、
/// 値と番号を組で付ける。画面は、持っている番号より新しい値だけを使う。
// [TRY-004][IPC-012][IPC-013][IPC-002][IPC-005]
#[test]
fn settings_replies_and_notices_carry_the_auto_record_value_with_its_revision() {
    let h = Harness::new();
    let first = h.ok("get_settings", json!({}));
    assert_eq!(
        (
            first["autoRecordMeetings"].clone(),
            first["autoRecordRevision"].clone()
        ),
        (json!(true), json!(0))
    );

    // 画面の保存で自動録音を変えないときは、値も番号も進まない。
    let mut draft = h.settings();
    draft.my_name = "試験用".into();
    let saved = h.ok(
        "save_settings",
        json!({ "settings": draft, "autoRecordChanged": false }),
    );
    assert_eq!(
        (
            saved["autoRecordMeetings"].clone(),
            saved["autoRecordRevision"].clone()
        ),
        (json!(true), json!(0))
    );
    assert!(h.events("settings-changed").is_empty());

    // トレイで切り替えると、番号が 1 つ進み、通知と読み取りが同じ組を返す。
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    let told = h.events("settings-changed");
    assert_eq!(told.len(), 1);
    assert_eq!(
        (
            told[0]["autoRecordMeetings"].clone(),
            told[0]["autoRecordRevision"].clone()
        ),
        (json!(false), json!(1))
    );
    assert_eq!(told[0], h.ok("get_settings", json!({})));

    // 画面の保存で自動録音を変えると、番号がもう 1 つ進み、応答と読み取りが同じ組を返す。画面の保存は通知を出さない。
    let mut draft = h.settings();
    draft.auto_record_meetings = true;
    let saved = h.ok(
        "save_settings",
        json!({ "settings": draft, "autoRecordChanged": true }),
    );
    assert_eq!(
        (
            saved["autoRecordMeetings"].clone(),
            saved["autoRecordRevision"].clone()
        ),
        (json!(true), json!(2))
    );
    assert_eq!(saved, h.ok("get_settings", json!({})));
    assert_eq!(h.events("settings-changed").len(), 1);

    // 値が同じ保存では、番号が進まない。
    let saved = h.ok(
        "save_settings",
        json!({ "settings": h.settings(), "autoRecordChanged": true }),
    );
    assert_eq!(saved["autoRecordRevision"], 2);
}

/// 提供を終える文字起こしのモデルが保存されている設定。
const RETIRED_MODEL: &str = r#"{"transcriptionModel":"whisper-1"}"#;

/// 設定画面、録音の開始、議事録と AI チャットの開始は、対象の文字起こしのモデルを移して保存する同じ読み込みを使う。
// [SET-032]
#[test]
fn every_entry_moves_a_retired_transcription_model() {
    let h = Harness::new();
    let note = h.note("モデルを移す入口", "- メモ");
    let retire = || h.state().db().set_value("app", RETIRED_MODEL).unwrap();
    let assert_moved = |entry: &str| {
        let stored = h.settings_value("app").unwrap();
        assert!(
            stored.contains("gpt-transcribe") && !stored.contains("whisper-1"),
            "{entry}: {stored}"
        );
    };

    retire();
    assert_eq!(
        h.ok("get_settings", json!({}))["transcriptionModel"],
        "gpt-transcribe"
    );
    assert_moved("設定画面");

    retire();
    h.record_until_transcribed(&note);
    assert_moved("録音の開始");
    h.ok("stop_recording", json!({}));

    retire();
    h.ok("enhance_note", json!({ "noteId": note }));
    assert_moved("議事録の開始");

    retire();
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": "決まったことは？" }),
    );
    assert_moved("AI チャットの開始");
}

/// 移す書き込みに失敗しても、設定画面・録音・議事録の入口は止まらず、gpt-transcribe として続ける。
// [SET-032][SET-028]
#[test]
fn a_failed_move_does_not_stop_the_entries() {
    let h = Harness::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retired-model.db");
    let note = {
        let writable = kiroscribe_core::Database::open(&path).unwrap();
        let note = writable.create_note().unwrap();
        let patch = kiroscribe_core::notes::NotePatch {
            user_notes: Some("- メモ".into()),
            ..Default::default()
        };
        writable.update_note(&note.id, &patch).unwrap();
        writable.set_value("app", RETIRED_MODEL).unwrap();
        note.id
    };
    // 書き込みだけが失敗するデータベースにする
    *h.state().db() = kiroscribe_core::Database::open_read_only(&path).unwrap();

    assert_eq!(
        h.ok("get_settings", json!({}))["transcriptionModel"],
        "gpt-transcribe"
    );
    assert!(!h.debug_log_events("settings.migration_failed").is_empty());

    assert_eq!(
        h.ok("start_recording", json!({ "noteId": note }))["state"],
        "recording"
    );
    let sent = wait_until("文字起こしのリクエスト", || {
        h.transcriptions().into_iter().next()
    });
    assert!(String::from_utf8_lossy(&sent.body).contains("gpt-transcribe"));
    h.ok("stop_recording", json!({}));

    // 議事録は、作った後の保存だけが失敗する
    let _ = h.call("enhance_note", json!({ "noteId": note }));
    assert_eq!(h.claude_requests().len(), 1);
    assert_eq!(h.settings_value("app").as_deref(), Some(RETIRED_MODEL));
}

/// シャットダウン・サインアウト等で RunEvent::Exit が直接発火しても、
/// 録音中なら録音を止め、話している途中の発話まで文字起こし・保存してから終了を記録する。
// [TRY-012][LOG-003][LOG-006]
#[test]
fn session_ending_stops_recording_and_saves_last_transcript() {
    use kiroscribe_core::debug_log::{ExitReason, SessionEndFlags, SessionEndPhase};
    use kiroscribe_core::time::now_ms;
    use tauri::Manager;

    let h = Harness::new();
    crate::lifecycle::on_startup_db_opened(
        h.app.handle(),
        &h.state().db(),
        None,
        false,
        now_ms(),
        Some(100_000),
    );
    let note = h.note("シャットダウン中の録音", "");
    h.record_until_transcribed(&note);

    // 自分の発話が区切られた直後から 1.2 秒後は、次の発話の途中にあたる
    let known = h.segments(&note).len();
    wait_until("次の自分の発話", || {
        h.segments(&note)
            .into_iter()
            .skip(known)
            .find(|segment| segment["speaker"] == "me")
    });
    std::thread::sleep(std::time::Duration::from_millis(1200));
    *h.fixture.api.transcription_delay.lock().unwrap() = std::time::Duration::from_millis(500);
    let sent = h.transcriptions().len();

    let shutdown = SessionEndFlags::from_lparam(0);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, shutdown);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Ending, shutdown);
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

    assert_eq!(h.recording_state(), "idle");
    assert!(
        h.transcriptions().len() > sent,
        "話している途中だった発話を文字起こしに回していない"
    );
    assert_eq!(
        h.segments(&note).len(),
        h.transcriptions().len(),
        "送った発話の文字起こしが保存される前に終了している"
    );
    assert!(h
        .app
        .state::<crate::background::BackgroundState>()
        .is_quitting());
    assert!(
        h.app
            .state::<crate::lifecycle::LifecycleState>()
            .active_work()
            .is_empty(),
        "終了後に進行中処理のカウンタが残っている"
    );

    // 終了処理に入ったあとは新しい録音を開始できない
    assert_eq!(
        h.call("start_recording", json!({ "noteId": note }))
            .unwrap_err(),
        "アプリを終了しています"
    );

    let stopping = h.debug_log_events("recording.stopping");
    assert_eq!(stopping.len(), 1);
    assert_eq!(stopping[0]["fields"]["reason"], "appQuit");
    assert_eq!(h.debug_log_events("recording.stopped").len(), 1);

    let exits = h.debug_log_events("app.exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["fields"]["reason"], "sessionEnding");
    let run_state = crate::lifecycle::load_run_state(&h.state().db()).unwrap();
    assert!(run_state.clean_exit);
    assert_eq!(run_state.exit_reason, Some(ExitReason::SessionEnding));
}

/// すでに停止して仕上げ中の状態で RunEvent::Exit が直接発火しても、
/// 残りの文字起こしが保存されるまで待ってから終了する。
// [TRY-012]
#[test]
fn session_ending_during_finishing_waits_for_last_transcript() {
    use kiroscribe_core::debug_log::{SessionEndFlags, SessionEndPhase};

    let h = Harness::new();
    let note = h.note("仕上げ中のシャットダウン", "");
    h.record_until_transcribed(&note);

    *h.fixture.api.transcription_delay.lock().unwrap() = std::time::Duration::from_millis(800);
    let sent = h.transcriptions().len();
    wait_until("仕上げ待ち用の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });

    let segments_while_finishing = h.segments(&note).len();
    assert!(segments_while_finishing < h.transcriptions().len());

    let logoff = SessionEndFlags::from_lparam(0x8000_0000_u32 as isize);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, logoff);
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

    assert_eq!(
        h.recording_state(),
        "idle",
        "仕上げの完了を待たずに終了している"
    );
    assert!(h.segments(&note).len() > segments_while_finishing);
    assert_eq!(h.segments(&note).len(), h.transcriptions().len());
    let exits = h.debug_log_events("app.exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["fields"]["reason"], "sessionEnding");

    stopping.join().unwrap().unwrap();
    *h.fixture.api.transcription_delay.lock().unwrap() = std::time::Duration::ZERO;
}

/// 一時停止中に RunEvent::Exit が発火したときも録音を止めて終了する。
// [TRY-012]
#[test]
fn session_ending_while_paused_stops_recording_cleanly() {
    use kiroscribe_core::debug_log::{SessionEndFlags, SessionEndPhase};

    let h = Harness::new();
    let note = h.note("一時停止中のシャットダウン", "");
    h.record_until_transcribed(&note);
    let saved_before_pause = h.segments(&note).len();
    h.ok("pause_recording", json!({}));
    assert_eq!(h.recording_state(), "paused");

    let shutdown = SessionEndFlags::from_lparam(0);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, shutdown);
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

    assert_eq!(h.recording_state(), "idle");
    assert!(h.segments(&note).len() >= saved_before_pause);
    assert_eq!(h.debug_log_events("recording.stopping").len(), 1);
    assert_eq!(h.debug_log_events("recording.stopped").len(), 1);
    let exits = h.debug_log_events("app.exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["fields"]["reason"], "sessionEnding");
}

/// 終了時の待機上限を超えたときは、保存できた文字起こしを残したまま待機を打ち切って終了する
/// （録音中・仕上げ中の両方）。
// [TRY-012][LOG-006]
#[test]
fn session_ending_cuts_off_at_wait_limit_and_keeps_saved_transcripts() {
    use kiroscribe_core::debug_log::{ExitReason, SessionEndFlags, SessionEndPhase};
    use kiroscribe_core::time::now_ms;
    use std::time::{Duration, Instant};
    use tauri::Manager;

    // 1. 録音中に待機上限を超えるケース
    {
        let h = Harness::new();
        crate::lifecycle::on_startup_db_opened(
            h.app.handle(),
            &h.state().db(),
            None,
            false,
            now_ms(),
            Some(100_000),
        );
        let note = h.note("上限超過の録音", "");
        h.record_until_transcribed(&note);
        let saved_before = h.segments(&note).len();

        // 次の発話の文字起こしが待機上限（350ms）より十分長くかかる状態にする
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_secs(3);
        let sent = h.transcriptions().len();
        wait_until("遅延中の発話", || {
            (h.transcriptions().len() > sent).then_some(())
        });

        let shutdown = SessionEndFlags::from_lparam(0);
        crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, shutdown);
        let started = Instant::now();
        crate::on_run_event_with_exit_wait(
            h.app.handle(),
            &tauri::RunEvent::Exit,
            Duration::from_millis(350),
        );
        let elapsed = started.elapsed();
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

        assert!(
            elapsed < Duration::from_secs(2),
            "待機上限を超えて遅延の完了まで待っている: {elapsed:?}"
        );
        assert_eq!(
            h.recording_state(),
            "idle",
            "上限超過後も仕上げ中の状態が残っている"
        );
        assert!(
            h.segments(&note).len() >= saved_before,
            "保存済みの文字起こしが失われている"
        );
        assert!(h
            .app
            .state::<crate::lifecycle::LifecycleState>()
            .active_work()
            .is_empty());
        let stopping = h.debug_log_events("recording.stopping");
        assert_eq!(stopping.len(), 1);
        assert_eq!(stopping[0]["fields"]["reason"], "appQuit");
        assert!(
            h.debug_log_events("recording.stopped").is_empty(),
            "上限超過で打ち切ったときは recording.stopped を書かない"
        );
        let exits = h.debug_log_events("app.exit");
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0]["fields"]["reason"], "sessionEnding");
        let run_state = crate::lifecycle::load_run_state(&h.state().db()).unwrap();
        assert!(run_state.clean_exit);
        assert_eq!(run_state.exit_reason, Some(ExitReason::SessionEnding));
    }

    // 2. すでに仕上げ中の状態で待機上限を超えるケース
    {
        let h = Harness::new();
        let note = h.note("上限超過の仕上げ中", "");
        h.record_until_transcribed(&note);
        let saved_before = h.segments(&note).len();

        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1800);
        let sent = h.transcriptions().len();
        wait_until("遅延中の仕上げ発話", || {
            (h.transcriptions().len() > sent).then_some(())
        });
        let stopping = h.spawn("stop_recording", json!({}));
        wait_until("仕上げ中", || {
            (h.recording_state() == "finishing").then_some(())
        });

        let shutdown = SessionEndFlags::from_lparam(0);
        crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, shutdown);
        let started = Instant::now();
        crate::on_run_event_with_exit_wait(
            h.app.handle(),
            &tauri::RunEvent::Exit,
            Duration::from_millis(250),
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(1),
            "仕上げ中の待機上限を超えて待っている: {elapsed:?}"
        );
        assert!(h.segments(&note).len() >= saved_before);
        let exits = h.debug_log_events("app.exit");
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0]["fields"]["reason"], "sessionEnding");

        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
        stopping.join().unwrap().unwrap();
    }
}

/// トレイの終了（prepare_quit）後に RunEvent::Exit が来ても、二重停止や終了理由の上書きが起きない。
/// また、起動失敗で録音状態が未登録のときも RunEvent::Exit でパニックせず終了を記録する。
// [TRY-005][TRY-012][LOG-003]
#[test]
fn exit_after_tray_quit_or_startup_failure_is_consistent() {
    use kiroscribe_core::debug_log::DebugLog;
    use kiroscribe_core::debug_log::ExitReason;
    use tauri::Manager;

    // 1. トレイ終了の通常経路: prepare_quit -> RunEvent::Exit
    {
        let h = Harness::new();
        let note = h.note("トレイ終了後", "");
        h.record_until_transcribed(&note);

        let handle = h.app.handle().clone();
        tauri::async_runtime::block_on(
            async move { crate::background::prepare_quit(&handle).await },
        );
        crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

        assert_eq!(h.debug_log_events("recording.stopping").len(), 1);
        assert_eq!(h.debug_log_events("recording.stopped").len(), 1);
        let exits = h.debug_log_events("app.exit");
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0]["fields"]["reason"], "trayQuit");
    }

    // 2. 起動失敗（RecorderState / AppState / MeetingState / CompanionState 未登録）での RunEvent::Exit
    {
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        app.manage(crate::background::BackgroundState::default());
        app.manage(crate::lifecycle::LifecycleState::default());
        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        app.manage(log.clone());
        crate::lifecycle::set_exit_reason(app.handle(), ExitReason::StartupFailed);

        crate::on_run_event(app.handle(), &tauri::RunEvent::Exit);

        let text: String = log
            .files()
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();
        let exits: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["event"] == "app.exit")
            .collect();
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0]["fields"]["reason"], "startupFailed");
    }
}

fn tray_checked(h: &Harness) -> bool {
    use tauri::Manager;
    h.app
        .state::<crate::background::BackgroundState>()
        .tray_auto_checked
        .load(std::sync::atomic::Ordering::SeqCst)
}

// [TRY-004][IPC-002]
#[test]
fn saving_other_fields_preserves_the_tray_choice() {
    let h = Harness::new();
    let mut draft = h.settings();
    draft.my_name = "試験用".into();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    let saved = h.ok(
        "save_settings",
        json!({ "settings": draft, "autoRecordChanged": false }),
    );
    assert_eq!(saved["myName"], "試験用");
    assert_eq!(saved["autoRecordMeetings"], false);
    assert!(!h.settings().auto_record_meetings);
    assert!(!tray_checked(&h));
    assert_eq!(
        h.events("settings-changed").last().unwrap()["autoRecordMeetings"],
        false
    );
}

// [TRY-004]
#[test]
fn a_tray_click_waits_until_the_settings_check_mark_is_applied() {
    use crate::background::{apply_settings, save_tray_choice};
    let h = Harness::new();
    let app = h.app.handle();
    let state = h.state();
    tauri::async_runtime::block_on(async {
        let save = state.settings_save.lock().await;
        let draft = h.settings();
        let stored = state.db().save_settings(draft).unwrap();
        let revision = state.next_tray_revision();
        let click = save_tray_choice(app, false, revision);
        tokio::pin!(click);
        tokio::select! {
            biased;
            _ = &mut click => panic!("チェックを反映する前にトレイの処理が終わりました"),
            _ = std::future::ready(()) => {}
        }
        apply_settings(app, &stored, &save).await;
        assert!(tray_checked(&h));
        drop(save);
        click.await.unwrap();
    });
    assert!(!h.settings().auto_record_meetings);
    assert!(!tray_checked(&h));
    assert_eq!(
        h.events("settings-changed").last().unwrap()["autoRecordMeetings"],
        false
    );
}

// [TRY-004][LOG-009]
#[test]
fn failed_tray_write_restores_check_and_screen_and_logs_one_reason() {
    let h = Harness::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tray-read-only.db");
    let writable = kiroscribe_core::Database::open(&path).unwrap();
    writable.save_settings(h.settings()).unwrap();
    drop(writable);
    *h.state().db() = kiroscribe_core::Database::open_read_only(&path).unwrap();
    assert!(crate::background::toggle_auto_record(h.app.handle()).is_err());
    assert!(h.settings().auto_record_meetings);
    assert!(tray_checked(&h));
    assert_eq!(
        h.events("settings-changed").last().unwrap()["autoRecordMeetings"],
        true
    );
    assert_eq!(
        h.events("settings-changed").last().unwrap(),
        &h.ok("get_settings", json!({})),
        "保存に失敗したときも、通知は保存済みの値と番号の組を送る"
    );
    let events = h.debug_log_events("settings.tray_save_failed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["fields"]["kind"], "readOnly");
}

// [TRY-004]
#[test]
fn two_clicks_after_save_was_accepted_override_the_dialog_even_if_tasks_start_in_reverse() {
    use crate::background::save_tray_choice;
    let h = Harness::new();
    let app = h.app.handle();
    let state = h.state();
    let mut draft = h.settings();
    draft.auto_record_meetings = false;
    tauri::async_runtime::block_on(async {
        let guard = state.settings_save.lock().await;
        let save =
            crate::commands::dialog::save_settings(app.clone(), h.state(), draft, Some(true));
        tokio::pin!(save);
        tokio::select! {
            biased;
            _ = &mut save => panic!("保存用のロックを待ちませんでした"),
            _ = std::future::ready(()) => {}
        }
        let first = state.next_tray_revision();
        let last = state.next_tray_revision();
        drop(guard);
        assert!(save.await.unwrap().settings.auto_record_meetings);
        save_tray_choice(app, true, last).await.unwrap();
        save_tray_choice(app, false, first).await.unwrap();
    });
    assert!(h.settings().auto_record_meetings);
    assert!(tray_checked(&h));
    assert_eq!(
        h.events("settings-changed").last().unwrap()["autoRecordMeetings"],
        true
    );
}

// [TRY-004][IPC-013][IPC-005]
#[test]
fn a_tray_save_of_the_stored_value_advances_the_revision() {
    let h = Harness::new();
    let revision = h.state().next_tray_revision();
    tauri::async_runtime::block_on(crate::background::save_tray_choice(
        h.app.handle(),
        true,
        revision,
    ))
    .unwrap();
    let told = h.events("settings-changed");
    assert_eq!(told.len(), 1);
    assert_eq!(
        (
            told[0]["autoRecordMeetings"].clone(),
            told[0]["autoRecordRevision"].clone()
        ),
        (json!(true), json!(1))
    );
    assert_eq!(told[0], h.ok("get_settings", json!({})));
}

pub(super) fn register_auto_item(
    h: &Harness,
) -> tauri::menu::CheckMenuItem<crate::runtime::Runtime> {
    use tauri::Manager;
    let app = h.app.handle();
    let item = tauri::menu::CheckMenuItem::with_id(
        app,
        "auto-record",
        "自動録音",
        true,
        true,
        None::<&str>,
    )
    .unwrap();
    let background = app.state::<crate::background::BackgroundState>();
    background.register_auto_item(item.clone(), true);
    item
}

// [TRY-004]
#[test]
fn an_unhandled_click_survives_refresh_and_a_failed_write_restores_the_check() {
    use crate::background::on_tray_menu;
    let h = Harness::new();
    let item = register_auto_item(&h);
    item.set_checked(false).unwrap();
    h.save_settings(|settings| settings.my_name = "試験用".into());
    assert!(!item.is_checked().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("read-only.db");
    let writable = kiroscribe_core::Database::open(&path).unwrap();
    writable.save_settings(h.settings()).unwrap();
    drop(writable);
    *h.state().db() = kiroscribe_core::Database::open_read_only(&path).unwrap();
    on_tray_menu(h.app.handle(), "auto-record");
    assert_eq!(h.state().tray_revision(), 1);
    tauri::async_runtime::block_on(crate::background::wait_for_settings(h.app.handle()));
    assert_eq!(h.debug_log_events("settings.tray_save_failed").len(), 1);
    assert!(item.is_checked().unwrap());
    assert!(h.settings().auto_record_meetings);
    assert_eq!(
        h.events("settings-changed").last().unwrap()["autoRecordMeetings"],
        true
    );
}

// [TRY-004]
#[test]
fn two_clicks_then_a_read_error_restore_the_last_saved_check() {
    use crate::background::on_tray_menu;
    let h = Harness::new();
    let item = register_auto_item(&h);
    let state = h.state();
    tauri::async_runtime::block_on(async {
        let save = state.settings_save.lock().await;
        state.db().set_value("app", "{").unwrap();
        for checked in [false, true] {
            item.set_checked(checked).unwrap();
            on_tray_menu(h.app.handle(), "auto-record");
        }
        assert_eq!(state.tray_revision(), 2);
        drop(save);
    });
    tauri::async_runtime::block_on(crate::background::wait_for_settings(h.app.handle()));
    assert_eq!(h.debug_log_events("settings.tray_save_failed").len(), 1);
    assert!(item.is_checked().unwrap());
}

/// 保存を止めたまま仮想時計を進め、保存が終わると期限を待たずに処理が再開することを確かめる。
pub(super) fn assert_waits_for_tray_save<T>(
    h: &Harness,
    action: impl std::future::Future<Output = T>,
) -> T {
    use crate::background::{on_tray_menu, BackgroundState};
    use std::time::Duration;
    use tauri::Manager;

    let app = h.app.handle();
    let state = h.state();
    let background = app.state::<BackgroundState>();
    let item = register_auto_item(h);
    let save = state.settings_save.blocking_lock();
    item.set_checked(false).unwrap();
    on_tray_menu(app, "auto-record");
    assert_eq!(state.tray_revision(), 1);

    let clock = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    clock.block_on(async {
        let started = tokio::time::Instant::now();
        tokio::pin!(action);
        tokio::select! {
            biased;
            _ = &mut action => panic!("保存前に処理が完了しました"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(background.tray_waiter_count(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::select! {
            biased;
            _ = &mut action => panic!("保存の待機を途中で打ち切りました"),
            _ = std::future::ready(()) => {}
        }
        assert!(h.settings().auto_record_meetings);
        drop(save);
        // 保存は Tauri の別のランタイムで進む。完了の通知まで仮想時計を止めておく。
        wait_until("トレイの保存完了", || {
            (background.completed_tray_revision() == 1).then_some(())
        });
        let result = action.await;
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert!(!h.settings().auto_record_meetings);
        assert!(!item.is_checked().unwrap());
        result
    })
}

// [TRY-004][TRY-005]
#[test]
fn tray_quit_resumes_when_the_save_completes() {
    let h = Harness::new();
    assert_waits_for_tray_save(&h, crate::background::prepare_quit(h.app.handle()));
}

// [TRY-005][TRY-012][UPD-012][UPD-022]
#[test]
fn settings_wait_times_out_after_two_seconds() {
    use std::time::Duration;

    let h = Harness::new();
    let state = h.state();
    let _save = state.settings_save.blocking_lock();
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let started = tokio::time::Instant::now();
            tokio::time::timeout(
                Duration::from_secs(3),
                crate::background::wait_for_settings(h.app.handle()),
            )
            .await
            .expect("設定の保存待ちが終了しません");
            // タイマーの分解能による丸めだけを許容する。
            assert!(
                (Duration::from_secs(2)..=Duration::from_millis(2001)).contains(&started.elapsed())
            );
        });
}

// [TRY-004][TRY-012]
#[test]
fn windows_exit_waits_for_the_pending_tray_save() {
    use crate::background::{on_tray_menu, BackgroundState};
    use std::time::Instant;
    use tauri::Manager;

    let h = Harness::new();
    let app = h.app.handle();
    let background = app.state::<BackgroundState>();
    let item = register_auto_item(&h);
    let state = h.state();
    let save = state.settings_save.blocking_lock();
    item.set_checked(false).unwrap();
    on_tray_menu(app, "auto-record");

    let started = Instant::now();
    let handle = app.clone();
    let exit = std::thread::spawn(move || {
        crate::on_run_event(&handle, &tauri::RunEvent::Exit);
        started.elapsed()
    });
    // 実時間のしきい値を設けず、保存を再開した時点と終了時点の順序を確かめる。
    wait_until("終了時の保存待ち", || {
        (background.tray_waiter_count() > 0 || exit.is_finished()).then_some(())
    });
    let waiting = background.is_exit_waiting() && background.tray_waiter_count() > 0;
    let before = h.settings().auto_record_meetings;
    let held = started.elapsed();
    drop(save);
    let elapsed = exit.join().unwrap();
    assert!(waiting && before);
    assert!(elapsed >= held);
    assert_eq!(background.completed_tray_revision(), 1);
    assert!(!h.settings().auto_record_meetings);
    assert!(!background.is_exit_waiting());
}

// [TRY-004]
#[test]
fn read_failure_restores_the_check_saved_after_startup() {
    let h = Harness::new();
    let item = register_auto_item(&h);
    h.save_settings(|settings| settings.auto_record_meetings = false);
    assert!(!item.is_checked().unwrap());
    h.state().db().set_value("app", "{").unwrap();
    item.set_checked(true).unwrap();
    crate::background::on_tray_menu(h.app.handle(), "auto-record");
    tauri::async_runtime::block_on(crate::background::wait_for_settings(h.app.handle()));
    assert_eq!(h.debug_log_events("settings.tray_save_failed").len(), 1);
    assert!(!item.is_checked().unwrap());
}
