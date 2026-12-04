//! デバッグ用のログ: 録音・文字起こし・AI・会議の検出・更新の出来事を書くこと、秘密や本文を書かないこと、書き出しの中身。

use std::io::Read;
use std::time::Duration;

use kiroscribe_core::debug_log::{format_ms, DebugLog};
use kiroscribe_core::meetings::{MeetingApp, MeetingEvent};
use kiroscribe_core::time::now_ms;
use serde_json::{json, Value};
use tauri::Manager;

use super::super::fixture::{wait_until, Harness, ANTHROPIC_KEY, OPENAI_KEY, TRANSCRIPT};

/// 「詳しい記録」の期限を保存するキー（settings テーブル）。
const VERBOSE_KEY: &str = "debugVerboseUntil";

const USER_NOTES: &str = "- 社外秘: 新製品の値段は 9800 円";
const QUESTION: &str = "決まったことを教えてください（質問の本文）";

/// 録音の開始・一時停止・再開・停止、文字起こしと AI の処理の成否と時間を書く。
/// API キー、メモ・文字起こし・議事録・チャットの本文は書かない。
// [LOG-006][LOG-007][LOG-009][SEC-002]
#[test]
fn recording_transcription_and_ai_are_logged_without_secrets_or_text() {
    let h = Harness::new();
    let note = h.note("週次定例", USER_NOTES);
    h.record_until_transcribed(&note);
    h.ok("pause_recording", json!({}));
    h.ok("resume_recording", json!({}));
    h.ok("stop_recording", json!({}));
    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok("send_chat_message", json!({ "noteId": note, "content": QUESTION }));
    // 失敗した AI の処理は、理由と一緒に書く
    *h.fixture.api.claude.lock().unwrap() = super::super::fixture::ClaudeReply::status(500);
    assert!(h.call("send_chat_message", json!({ "noteId": note, "content": QUESTION })).is_err());

    let started = h.debug_log_events("recording.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["fields"]["noteId"], note.as_str());
    assert_eq!(started[0]["fields"]["auto"], Value::Null);
    assert_eq!(started[0]["fields"]["transcriptionModel"], h.settings().transcription_model.as_str());
    assert_eq!(started[0]["level"], "info");
    assert_eq!(started[0]["source"], "app");
    assert_eq!(h.debug_log_events("recording.paused").len(), 1);
    assert_eq!(h.debug_log_events("recording.resumed").len(), 1);
    let stopping = h.debug_log_events("recording.stopping");
    assert_eq!(stopping.len(), 1);
    assert_eq!(stopping[0]["fields"]["reason"], "userMain");
    assert!(stopping[0]["fields"]["elapsedMs"].as_i64().is_some(), "{stopping:?}");
    let stopped = h.debug_log_events("recording.stopped");
    assert_eq!(stopped.len(), 1);
    let fields = &stopped[0]["fields"];
    assert!(fields["transcribed"].as_i64().unwrap() >= 1, "{fields}");
    assert_eq!(fields["transcriptionFailed"], 0);
    assert!(fields["transcriptionTotalMs"].as_i64().is_some() && fields["finishMs"].as_i64().is_some());
    // 文字起こしの 1 回ごとの結果は、「詳しい記録」のときだけ
    assert!(h.debug_log_events("transcription.finished").is_empty());
    assert!(h.debug_log_events("transcription.result").is_empty());

    let ai_started: Vec<String> = h
        .debug_log_events("ai.started")
        .iter()
        .map(|line| line["fields"]["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ai_started, vec!["enhance", "chat", "chat"]);
    let finished = h.debug_log_events("ai.finished");
    assert_eq!(finished.len(), 2);
    assert!(finished.iter().all(|line| line["fields"]["ms"].as_i64().is_some()));
    let failed = h.debug_log_events("ai.failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["level"], "error");
    assert_eq!(failed[0]["fields"]["kind"], "chat");
    assert!(!failed[0]["fields"]["reason"].as_str().unwrap().is_empty());

    let text = h.debug_log_text();
    // 失敗したときの表示には、伏せるべき値もログの中身も出さず、何が入っていたかの名前だけを出す
    for (label, secret) in [
        ("OpenAI の API キー", OPENAI_KEY),
        ("Anthropic の API キー", ANTHROPIC_KEY),
        ("文字起こし", TRANSCRIPT),
        ("メモ", USER_NOTES),
        ("AI チャットの質問", QUESTION),
        ("AI が作った議事録の本文", "リリースは 12/5"),
        ("メモの一部（社外秘）", "社外秘"),
        ("メモの一部（金額）", "9800"),
    ] {
        assert!(!text.contains(secret), "ログに{label}が入っている");
    }
}

const MIN: i64 = 60_000;

fn check_at(h: &Harness, now: i64) {
    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move { crate::recording_check::tick(&handle, now).await });
}

/// 直前の `recording.stopping` が、この入口の理由であることを確かめる。
fn expect_stop(h: &Harness, reason: &str, note: &str, auto: Option<&str>, seen: &mut Vec<String>) {
    seen.push(reason.to_string());
    let stopping = h.debug_log_events("recording.stopping");
    assert_eq!(stopping.len(), seen.len(), "{stopping:?}");
    let last = stopping.last().unwrap();
    assert_eq!(last["fields"]["reason"], reason, "{last}");
    assert_eq!(last["fields"]["noteId"], note, "{last}");
    match auto {
        Some(name) => assert_eq!(last["fields"]["auto"], name, "{last}"),
        None => assert!(last["fields"]["auto"].is_null(), "{last}"),
    }
    assert!(last["fields"]["elapsedMs"].as_i64().is_some(), "{last}");
    assert!(!last.to_string().contains(TRANSCRIPT), "{last}");
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(h.debug_log_events("recording.stopped").len(), seen.len());
}

/// 入口ごとに `recording.stopping` の理由が違い、提出する zip にも残る。会話の本文は入れない。
// [LOG-006][LOG-009][SEC-015]
#[test]
fn recording_stopping_records_why_it_stopped_and_the_submitted_zip_keeps_it() {
    let h = Harness::new();
    let mut seen = Vec::new();
    tauri::WebviewWindowBuilder::new(h.app.handle(), "other", Default::default())
        .build()
        .expect("別のウィンドウを作れません");

    // 自動で始めた録音をメイン画面から止める。会議アプリは残り、理由は利用者の停止。
    // 同じ会議が続いていても、録音は始め直さない。
    h.meeting(MeetingEvent::Started(MeetingApp::GoogleMeet));
    let meet = h.popup()["noteId"].as_str().unwrap().to_string();
    h.ok("stop_recording", json!({}));
    expect_stop(&h, "userMain", &meet, Some("googleMeet"), &mut seen);
    let stopped = seen.len();
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    assert_eq!(h.debug_log_events("recording.stopping").len(), stopped);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        h.debug_log_events("meeting.auto_stop.skipped").last().unwrap()["fields"]["reason"],
        "noAutoRecording"
    );

    h.meeting(MeetingEvent::Started(MeetingApp::Teams));
    let teams = h.popup()["noteId"].as_str().unwrap().to_string();
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));
    expect_stop(&h, "meetingEnded", &teams, Some("teams"), &mut seen);

    let popup_note = h.note("ポップアップで止める", "");
    h.ok("start_recording", json!({ "noteId": popup_note }));
    h.ok_from(crate::background::POPUP_LABEL, "stop_recording", json!({}));
    expect_stop(&h, "userPopup", &popup_note, None, &mut seen);

    let tray_note = h.note("トレイで止める", "");
    h.ok("start_recording", json!({ "noteId": tray_note }));
    crate::background::on_tray_menu(h.app.handle(), "stop-recording");
    wait_until("トレイからの停止", || (h.recording_state() == "idle").then_some(()));
    expect_stop(&h, "userTray", &tray_note, None, &mut seen);

    let other_note = h.note("別の画面で止める", "");
    h.ok("start_recording", json!({ "noteId": other_note }));
    h.ok_from("other", "stop_recording", json!({}));
    expect_stop(&h, "userOther", &other_note, None, &mut seen);

    let answered = h.note("確認で止める", "");
    h.ok("start_recording", json!({ "noteId": answered }));
    let start = now_ms();
    check_at(&h, start + 61 * MIN);
    assert_eq!(h.popup()["kind"], "confirmEnd");
    let deadline = h.popup()["deadline"].as_i64().unwrap();
    h.ok(
        "answer_recording_check",
        json!({ "noteId": answered, "deadline": deadline, "keep": false }),
    );
    expect_stop(&h, "checkStop", &answered, None, &mut seen);

    let unanswered = h.note("答えがなく止める", "");
    h.ok("start_recording", json!({ "noteId": unanswered }));
    let start = now_ms();
    check_at(&h, start + 61 * MIN);
    assert_eq!(h.popup()["kind"], "confirmEnd");
    check_at(&h, start + 63 * MIN);
    expect_stop(&h, "checkUnanswered", &unanswered, None, &mut seen);

    *h.fixture.api.transcription_status.lock().unwrap() = Some(401);
    let rejected = h.note("キーの誤り", "");
    h.ok("start_recording", json!({ "noteId": rejected }));
    wait_until("キーの誤りで停止", || (h.recording_state() == "idle").then_some(()));
    expect_stop(&h, "authError", &rejected, None, &mut seen);
    assert!(!h.debug_log_events("recording.error").is_empty());
    *h.fixture.api.transcription_status.lock().unwrap() = None;

    *h.fixture.api.transcription_status.lock().unwrap() = Some(403);
    let forbidden = h.note("権限が無い", "");
    h.ok("start_recording", json!({ "noteId": forbidden }));
    wait_until("403 で停止", || (h.recording_state() == "idle").then_some(()));
    expect_stop(&h, "authError", &forbidden, None, &mut seen);
    *h.fixture.api.transcription_status.lock().unwrap() = None;

    let lost = h.note("マイクを失う", "");
    h.ok("start_recording", json!({ "noteId": lost }));
    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move {
        crate::recording::lose_microphone_for_test(&handle).await;
    });
    wait_until("マイクを失って停止", || (h.recording_state() == "idle").then_some(()));
    expect_stop(&h, "deviceLost", &lost, None, &mut seen);

    let quitting = h.note("終了で止める", "");
    h.ok("start_recording", json!({ "noteId": quitting }));
    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move { crate::background::prepare_quit(&handle).await });
    expect_stop(&h, "appQuit", &quitting, None, &mut seen);

    h.ok("submit_debug_logs", json!({ "requestId": "reasons" }));
    let requests = h.requests("/logs/v1/logs/kiroscribe");
    assert_eq!(requests.len(), 1);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(requests[0].body.clone())).unwrap();
    let mut logs = String::new();
    for index in 0..zip.len() {
        let mut file = zip.by_index(index).unwrap();
        let name = file.name().unwrap().to_string();
        if name.starts_with("logs/") {
            file.read_to_string(&mut logs).unwrap();
        }
    }
    let submitted: Vec<String> = logs
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "recording.stopping")
        .map(|line| line["fields"]["reason"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(submitted, seen);
    assert!(!logs.contains(TRANSCRIPT), "提出する zip に文字起こしの本文が入っている");
}

/// 「詳しい記録」がオンの間は、文字起こしの 1 回ごとの成否と時間も書く（文字起こしの本文は書かない）。
// [LOG-010][LOG-007][LOG-009]
#[test]
fn verbose_logging_adds_each_transcription() {
    let h = Harness::new();
    h.ok("set_debug_verbose", json!({ "enabled": true }));
    assert_eq!(h.debug_log_events("log.verbose.started").len(), 1);
    let note = h.note("", "");
    h.record_until_transcribed(&note);
    h.ok("stop_recording", json!({}));
    let each = h.debug_log_events("transcription.finished");
    assert!(!each.is_empty());
    assert_eq!(each[0]["level"], "detail");
    assert!(each[0]["fields"]["ms"].as_i64().is_some() && each[0]["fields"]["chars"].as_i64().is_some());
    let results = h.debug_log_events("transcription.result");
    assert!(!results.is_empty());
    for line in &results {
        assert_eq!(line["level"], "detail");
        let fields = &line["fields"];
        assert!(fields["speaker"].as_str().is_some());
        assert!(fields["startedAt"].as_i64().is_some() && fields["endedAt"].as_i64().is_some());
        assert!(fields["chars"].as_i64().unwrap() > 0);
        assert_eq!(fields["promptChars"], 0);
        assert!(fields["dropped"].is_null());
    }
    assert!(!h.debug_log_text().contains(TRANSCRIPT));
    assert_eq!(h.settings_value("debugVerboseUntil").is_some(), true, "期限は、起動し直しても残るよう保存する");

    h.ok("set_debug_verbose", json!({ "enabled": false }));
    assert_eq!(h.debug_log_events("log.verbose.stopped").len(), 1);
    assert_eq!(h.settings_value("debugVerboseUntil"), None);
}

/// 文字起こしに失敗したら、理由と時間を書く（キーは書かない）。
// [LOG-007][LOG-009]
#[test]
fn a_failed_transcription_is_logged_with_the_reason() {
    let h = Harness::new();
    *h.fixture.api.transcription_status.lock().unwrap() = Some(500);
    let note = h.note("", "");
    h.ok("start_recording", json!({ "noteId": note }));
    let failed = wait_until("文字起こしの失敗のログ", || h.debug_log_events("transcription.failed").into_iter().next());
    assert_eq!(failed["level"], "error");
    assert!(failed["fields"]["reason"].as_str().unwrap().contains("500"), "{failed}");
    h.ok("stop_recording", json!({}));
    assert!(!h.debug_log_text().contains(OPENAI_KEY));
}

/// 会議の開始・終了と、自動で録音を始めなかった理由を書く。
// [LOG-005]
#[test]
fn meeting_events_and_why_recording_did_not_start_are_logged() {
    let h = Harness::without_keys();
    h.meeting(MeetingEvent::Started(MeetingApp::SlackHuddle));
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    h.save_settings(|s| s.auto_record_meetings = false);
    h.meeting(MeetingEvent::Started(MeetingApp::GoogleMeet));
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));

    let started: Vec<Value> = h.debug_log_events("meeting.started").iter().map(|l| l["fields"]["app"].clone()).collect();
    assert_eq!(started, vec![json!("slackHuddle"), json!("googleMeet")]);
    assert_eq!(h.debug_log_events("meeting.ended").len(), 2);
    let skipped: Vec<(Value, Value)> = h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .map(|l| (l["fields"]["app"].clone(), l["fields"]["reason"].clone()))
        .collect();
    assert_eq!(
        skipped,
        vec![(json!("slackHuddle"), json!("noOpenAiKey")), (json!("googleMeet"), json!("autoRecordOff"))]
    );
    let stop_skipped = h.debug_log_events("meeting.auto_stop.skipped");
    assert_eq!(stop_skipped[0]["fields"]["reason"], "noAutoRecording");
}

/// 更新の確認の結果（見つけた版、または失敗の理由）を書く。
// [LOG-004]
#[test]
fn update_checks_are_logged() {
    let h = Harness::new();
    h.ok("check_for_update", json!({}));
    let checked = h.debug_log_events("update.checked");
    assert_eq!(checked.len(), 1);
    assert_eq!(checked[0]["fields"]["available"], "99.0.0");
    assert!(checked[0]["fields"]["current"].as_str().is_some());
    drop(h);

    let h = Harness::with_endpoint("/update-none/latest.json");
    assert!(h.call("check_for_update", json!({})).is_err());
    let failed = h.debug_log_events("update.check_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["level"], "error");
    assert!(!failed[0]["fields"]["reason"].as_str().unwrap().is_empty());
}

/// 画面の出来事は、画面のものと分かる名前（ui.）で書く。値の中の API キーは伏せる。
// [LOG-008][LOG-009]
#[test]
fn ui_events_are_logged_with_their_source() {
    let h = Harness::new();
    h.ok(
        "write_debug_log",
        json!({ "level": "error", "event": "command_failed", "fields": { "command": "set_api_key", "message": "bad sk-live-ABCDEF123456" } }),
    );
    h.ok("write_debug_log", json!({ "level": "info", "event": "ui.loaded", "fields": { "view": "main" } }));
    let failed = h.debug_log_events("ui.command_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!((&failed[0]["level"], &failed[0]["source"]), (&json!("error"), &json!("ui")));
    assert_eq!(failed[0]["fields"]["command"], "set_api_key");
    assert!(!h.debug_log_text().contains("ABCDEF123456"));
    assert_eq!(h.debug_log_events("ui.loaded")[0]["source"], "ui");
}

/// 書き出した zip には、ログ・会議の検出の記録・環境の情報が入り、API キーと本文は入らない。
// [LOG-011][MTG-059][SEC-002][LOG-009]
#[test]
fn the_saved_bundle_has_logs_record_and_environment_but_no_secrets() {
    let h = Harness::new();
    let note = h.note("週次定例", USER_NOTES);
    h.record_until_transcribed(&note);
    h.ok("stop_recording", json!({}));
    h.save_settings(|s| s.my_name = "山田".into());

    let out = h.fixture.dir.join("debug-bundle.zip");
    let _ = std::fs::remove_file(&out);
    let files = h.ok("save_debug_bundle", json!({ "path": out }));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    assert_eq!(files.as_u64().unwrap() as usize, zip.len());
    let names: Vec<String> = (0..zip.len()).map(|i| zip.by_index(i).unwrap().name().unwrap().to_string()).collect();
    for name in ["README.txt", "environment.json", "meeting-detection.json"] {
        assert!(names.contains(&name.to_string()), "{names:?}");
    }
    assert!(names.iter().any(|n| n.starts_with("logs/kiroscribe-") && n.ends_with(".log")), "{names:?}");

    let mut all = String::new();
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).unwrap();
        file.read_to_string(&mut all).unwrap();
    }
    for (label, secret) in [
        ("OpenAI の API キー", OPENAI_KEY),
        ("Anthropic の API キー", ANTHROPIC_KEY),
        ("文字起こし", TRANSCRIPT),
        ("メモ", USER_NOTES),
        ("利用者の名前", "山田"),
    ] {
        assert!(!all.contains(secret), "zip に{label}が入っている");
    }
    let mut env = String::new();
    zip.by_name("environment.json").unwrap().read_to_string(&mut env).unwrap();
    let env: Value = serde_json::from_str(&env).unwrap();
    assert_eq!(env["appVersion"], h.ok("get_app_version", json!({})));
    assert_eq!(env["settings"]["openaiKeyConfigured"], true);
    assert_eq!(env["settings"]["myNameSet"], true);
    assert!(all.contains("recording.started"), "ログのファイルが入っていない");
    assert!(all.contains("\"reason\":\"userMain\""), "保存する zip に停止の理由が入っていない");
    // 書き出しを始めたことも書く
    assert_eq!(h.debug_log_events("log.bundle.saving").len(), 1);
}

/// 起動（アプリと OS のバージョン）と終了を書く。
// [LOG-003]
#[test]
fn start_and_exit_are_logged() {
    let h = Harness::new();
    crate::log_started(h.app.handle(), true);
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);
    let started = h.debug_log_events("app.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["fields"]["appVersion"], h.ok("get_app_version", json!({})));
    assert!(!started[0]["fields"]["os"].as_str().unwrap().is_empty());
    // Windows のビルド番号（Windows 以外では null）
    assert_eq!(started[0]["fields"]["osBuild"].is_string(), cfg!(windows), "{}", started[0]);
    assert_eq!(started[0]["fields"]["autostart"], true);
    assert_eq!(h.debug_log_events("app.exit").len(), 1);
}

impl Harness {
    /// 起動し直したときと同じく、保存してある「詳しい記録」の期限を読み込む。
    fn restart_debug_log(&self) {
        let log = self.app.state::<DebugLog>();
        crate::debug::restore_verbose(&log, &self.state().db(), now_ms());
    }

    fn save_verbose_until(&self, until: i64) {
        self.state().db().set_value(VERBOSE_KEY, &until.to_string()).unwrap();
    }
}

/// 「詳しい記録」をオフに戻したことは、その日のログに書く（時刻はオフに戻したとき）。
fn assert_ended_today(line: &Value, until: i64) {
    assert_eq!(line["fields"]["until"], format_ms(until), "{line}");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert!(line["at"].as_str().unwrap().starts_with(&today), "{line}");
}

/// 期限内に起動し直したら「詳しい記録」を続け、動いている間に期限が過ぎたら、オフに戻したことを 1 回だけ書き、
/// 保存した期限を消す。そのあと起動し直しても、もう一度は書かない。
// [LOG-010]
#[test]
fn verbose_logging_that_expires_while_running_is_ended_once() {
    let h = Harness::new();
    let until = now_ms() + 600;
    h.save_verbose_until(until);
    h.restart_debug_log();
    assert_eq!(h.ok("get_debug_log_status", json!({}))["verboseUntil"], until, "期限内の再起動では続ける");
    assert!(h.debug_log_events("log.verbose.ended").is_empty());
    assert_eq!(h.settings_value(VERBOSE_KEY), Some(until.to_string()));

    std::thread::sleep(Duration::from_millis(700));
    h.ok("write_debug_log", json!({ "level": "info", "event": "ui.loaded", "fields": { "view": "main" } }));
    h.ok("write_debug_log", json!({ "level": "info", "event": "ui.loaded", "fields": { "view": "main" } }));
    wait_until("保存した期限を消す", || h.settings_value(VERBOSE_KEY).is_none().then_some(()));
    assert_eq!(h.ok("get_debug_log_status", json!({}))["verboseUntil"], Value::Null);
    let ended = h.debug_log_events("log.verbose.ended");
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_ended_today(&ended[0], until);

    // 期限が過ぎたあとに起動し直しても、もう一度は書かない
    h.restart_debug_log();
    h.ok("write_debug_log", json!({ "level": "info", "event": "ui.loaded" }));
    assert_eq!(h.debug_log_events("log.verbose.ended").len(), 1);
}

/// アプリを止めている間に期限が過ぎたら、起動したときにオフに戻したことをその日のログに 1 回だけ書き、
/// 保存した期限を消す。もう一度起動し直しても、書き直さない。
// [LOG-010]
#[test]
fn verbose_logging_that_expired_while_stopped_is_ended_once_at_the_next_start() {
    let h = Harness::new();
    let until = now_ms() - 2 * 24 * 60 * 60 * 1000;
    h.save_verbose_until(until);
    h.restart_debug_log();
    assert_eq!(h.settings_value(VERBOSE_KEY), None, "保存した期限を消す");
    assert_eq!(h.ok("get_debug_log_status", json!({}))["verboseUntil"], Value::Null);
    let ended = h.debug_log_events("log.verbose.ended");
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_ended_today(&ended[0], until);

    h.restart_debug_log();
    h.ok("write_debug_log", json!({ "level": "info", "event": "ui.loaded" }));
    assert_eq!(h.debug_log_events("log.verbose.ended").len(), 1, "起動し直しても書き直さない");

    // 動いている間にオンにし直せば、また期限まで続く
    let on = h.ok("set_debug_verbose", json!({ "enabled": true }));
    assert!(on["verboseUntil"].as_i64().unwrap() > now_ms());
    h.restart_debug_log();
    assert_eq!(h.ok("get_debug_log_status", json!({}))["verboseUntil"], on["verboseUntil"]);
}

/// 画面から渡された出来事の名前が使えない形でも、画面のものと分かる名前（ui.invalid-event-name）で書く。
// [LOG-008]
#[test]
fn an_invalid_ui_event_name_keeps_the_ui_prefix() {
    let h = Harness::new();
    h.ok("write_debug_log", json!({ "level": "error", "event": "Bad Name!", "fields": { "x": 1 } }));
    h.ok("write_debug_log", json!({ "level": "info", "event": "ui.Bad" }));
    let invalid = h.debug_log_events("ui.invalid-event-name");
    assert_eq!(invalid.len(), 2, "{}", h.debug_log_text());
    assert_eq!((&invalid[0]["level"], &invalid[0]["source"]), (&json!("error"), &json!("ui")));
    assert!(h.debug_log_events("invalid-event-name").is_empty());
}

/// 手動の更新の失敗は、段階（ダウンロード・インストール）ごとに、種類と理由を書く。
/// 録音中で見送ったときは、決まった理由を書く。
// [LOG-004]
#[test]
fn manual_update_failures_are_logged_by_stage() {
    let h = Harness::new();
    h.ok("check_for_update", json!({}));
    assert!(h.call("install_update", json!({})).is_err());
    let failed = h.debug_log_events("update.download_failed");
    assert_eq!(failed.len(), 1, "{}", h.debug_log_text());
    assert_eq!(failed[0]["level"], "error");
    assert_eq!((&failed[0]["fields"]["auto"], &failed[0]["fields"]["kind"]), (&json!(false), &json!("signature")));
    assert!(!failed[0]["fields"]["reason"].as_str().unwrap().is_empty());
    assert!(h.debug_log_events("update.install_failed").is_empty(), "インストールの段階には進んでいない");
    drop(h);

    let h = Harness::with_endpoint("/update-signed-slow/latest.json");
    h.set_key(kiroscribe_core::secrets::Provider::OpenAi, OPENAI_KEY);
    let note = h.note("更新のテスト", "");
    h.ok("check_for_update", json!({}));
    let installing = h.spawn("install_update", json!({}));
    wait_until("ダウンロードの開始", || {
        h.events("update-status").iter().any(|s| s["phase"] == "downloading").then_some(())
    });
    h.ok("start_recording", json!({ "noteId": note }));
    assert!(installing.join().unwrap().is_err());
    let postponed = h.debug_log_events("update.install_postponed");
    assert_eq!(postponed.len(), 1);
    assert_eq!(postponed[0]["fields"]["reason"], "録音を停止してから更新してください");
    h.ok("stop_recording", json!({}));

    assert!(h.call("install_update", json!({})).is_err());
    let failed = h.debug_log_events("update.install_failed");
    assert_eq!(failed.len(), 1, "{}", h.debug_log_text());
    assert_eq!(failed[0]["fields"]["auto"], false);
    assert_ne!(failed[0]["fields"]["kind"], "signature", "署名の確認は通っている");
    assert!(!failed[0]["fields"]["reason"].as_str().unwrap().is_empty());
    assert!(h.debug_log_events("update.download_failed").is_empty());
}
