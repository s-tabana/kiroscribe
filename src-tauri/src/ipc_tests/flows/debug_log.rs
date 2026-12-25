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
// [LOG-006][LOG-007][LOG-009][LOG-057][SEC-002]
#[test]
fn recording_transcription_and_ai_are_logged_without_secrets_or_text() {
    let h = Harness::new();
    let note = h.note("週次定例", USER_NOTES);
    h.record_until_transcribed(&note);
    h.ok("pause_recording", json!({}));
    h.ok("resume_recording", json!({}));
    h.ok("stop_recording", json!({}));
    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": QUESTION }),
    );
    // 失敗した AI の処理は、理由と一緒に書く
    *h.fixture.api.claude.lock().unwrap() = super::super::fixture::ClaudeReply::status(500);
    assert!(h
        .call(
            "send_chat_message",
            json!({ "noteId": note, "content": QUESTION })
        )
        .is_err());

    let started = h.debug_log_events("recording.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["fields"]["noteId"], note.as_str());
    assert_eq!(started[0]["fields"]["auto"], Value::Null);
    assert_eq!(started[0]["fields"]["transcriptionProvider"], "openai");
    assert_eq!(
        started[0]["fields"]["transcriptionModel"],
        h.settings().transcription_model.as_str()
    );
    assert_eq!(started[0]["level"], "info");
    assert_eq!(started[0]["source"], "app");
    assert_eq!(h.debug_log_events("recording.paused").len(), 1);
    assert_eq!(h.debug_log_events("recording.resumed").len(), 1);
    let stopping = h.debug_log_events("recording.stopping");
    assert_eq!(stopping.len(), 1);
    assert_eq!(stopping[0]["fields"]["reason"], "userMain");
    assert!(
        stopping[0]["fields"]["elapsedMs"].as_i64().is_some(),
        "{stopping:?}"
    );
    let stopped = h.debug_log_events("recording.stopped");
    assert_eq!(stopped.len(), 1);
    let fields = &stopped[0]["fields"];
    assert!(fields["transcribed"].as_i64().unwrap() >= 1, "{fields}");
    assert_eq!(fields["transcriptionFailed"], 0);
    assert_eq!(fields["transcriptionRetried"], 0);
    assert!(
        fields["transcriptionTotalMs"].as_i64().is_some() && fields["finishMs"].as_i64().is_some()
    );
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
    assert!(finished
        .iter()
        .all(|line| line["fields"]["ms"].as_i64().is_some()));
    let failed = h.debug_log_events("ai.failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["v"], 2);
    assert_eq!(failed[0]["level"], "error");
    assert_eq!(failed[0]["fields"]["kind"], "chat");
    assert_eq!(failed[0]["fields"]["errorKind"], "api");
    assert_eq!(failed[0]["fields"]["service"], "anthropic");
    assert_eq!(failed[0]["fields"]["status"], 500);
    assert!(failed[0]["fields"].get("reason").is_none(), "{}", failed[0]);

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

/// 提出する zip には、録音・メモ・文字起こし・議事録・AI チャットの内容と API キーを入れない。
// [SEC-025]
#[test]
fn the_submitted_zip_has_no_recording_note_or_ai_content() {
    let h = Harness::new();
    let note = h.note("週次定例", USER_NOTES);
    h.record_until_transcribed(&note);
    h.ok("stop_recording", json!({}));
    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": QUESTION }),
    );
    assert_eq!(h.debug_log_events("ai.finished").len(), 2);

    h.ok("submit_debug_logs", json!({ "requestId": "contents" }));
    let body = h.requests("/logs/v1/logs/kiroscribe").pop().unwrap().body;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
    let mut logs = String::new();
    for index in 0..zip.len() {
        let mut file = zip.by_index(index).unwrap();
        let name = file.name().unwrap().to_string();
        // 音声は文字列として読めないので、録音が入っていればここで失敗する
        let mut text = String::new();
        file.read_to_string(&mut text)
            .unwrap_or_else(|err| panic!("{name}: {err}"));
        for (label, content) in [
            ("OpenAI の API キー", OPENAI_KEY),
            ("Anthropic の API キー", ANTHROPIC_KEY),
            ("文字起こし", TRANSCRIPT),
            ("メモ", USER_NOTES),
            ("AI チャットの質問", QUESTION),
            ("議事録と AI チャットの答え", "リリースは 12/5"),
        ] {
            assert!(!text.contains(content), "{name} に{label}が入っている");
        }
        if name.starts_with("logs/") {
            logs.push_str(&text);
        }
    }
    // 録音と AI の処理の記録は入っている
    for event in ["recording.stopped", "ai.finished"] {
        assert!(logs.contains(event), "{event} の行がない");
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
// [LOG-006][LOG-009][LOG-047][LOG-055][LOG-073][REC-028][REC-040]
#[test]
fn recording_stopping_records_why_it_stopped_and_the_submitted_zip_keeps_it() {
    let h = Harness::new();
    let mut seen = Vec::new();
    tauri::WebviewWindowBuilder::new(h.app.handle(), "other", Default::default())
        .build()
        .expect("別のウィンドウを作れません");

    // 自動で始めた録音をメイン画面から止める。会議アプリは残り、理由は利用者の停止。
    // 同じ会議が続いていても、録音は始め直さない。
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    let meet = h.popup()["noteId"].as_str().unwrap().to_string();
    h.ok("stop_recording", json!({}));
    expect_stop(&h, "userMain", &meet, Some("googleMeet"), &mut seen);
    let stopped = seen.len();
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    assert_eq!(h.debug_log_events("recording.stopping").len(), stopped);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        h.debug_log_events("meeting.auto_stop.skipped")
            .last()
            .unwrap()["fields"]["reason"],
        "noAutoRecording"
    );

    h.meeting(MeetingEvent::started(MeetingApp::Teams));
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
    wait_until("トレイからの停止", || {
        (h.recording_state() == "idle").then_some(())
    });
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

    // 確かめた結果と、確認への答えも書く
    let actions: Vec<String> = h
        .debug_log_events("recording.check")
        .iter()
        .map(|line| line["fields"]["action"].as_str().unwrap().to_string())
        .collect();
    assert!(
        actions.iter().any(|action| action.starts_with("ask"))
            && actions.iter().any(|action| action.starts_with("stop")),
        "{actions:?}"
    );
    let answers = h.debug_log_events("recording.check.answered");
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["fields"]["noteId"], answered.as_str());
    assert_eq!(answers[0]["fields"]["keep"], false);

    *h.fixture.api.transcription_status.lock().unwrap() = Some(401);
    let rejected = h.note("キーの誤り", "");
    h.ok("start_recording", json!({ "noteId": rejected }));
    wait_until("キーの誤りで停止", || {
        (h.recording_state() == "idle").then_some(())
    });
    expect_stop(&h, "authError", &rejected, None, &mut seen);
    assert!(!h.debug_log_events("recording.error").is_empty());
    *h.fixture.api.transcription_status.lock().unwrap() = None;

    *h.fixture.api.transcription_status.lock().unwrap() = Some(403);
    let forbidden = h.note("権限が無い", "");
    h.ok("start_recording", json!({ "noteId": forbidden }));
    wait_until("403 で停止", || {
        (h.recording_state() == "idle").then_some(())
    });
    expect_stop(&h, "authError", &forbidden, None, &mut seen);
    *h.fixture.api.transcription_status.lock().unwrap() = None;

    let lost = h.note("マイクを失う", "");
    h.ok("start_recording", json!({ "noteId": lost }));
    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move {
        crate::recording::lose_microphone_for_test(&handle).await;
    });
    wait_until("マイクを失って停止", || {
        (h.recording_state() == "idle").then_some(())
    });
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
    assert!(
        !logs.contains(TRANSCRIPT),
        "提出する zip に文字起こしの本文が入っている"
    );
}

/// 「詳しい記録」がオンの間は、文字起こしの 1 回ごとの成否と時間も書く（文字起こしの本文は書かない）。
// [LOG-010][LOG-009]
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
    assert!(
        each[0]["fields"]["ms"].as_i64().is_some() && each[0]["fields"]["chars"].as_i64().is_some()
    );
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
    assert_eq!(
        h.settings_value("debugVerboseUntil").is_some(),
        true,
        "期限は、起動し直しても残るよう保存する"
    );

    h.ok("set_debug_verbose", json!({ "enabled": false }));
    assert_eq!(h.debug_log_events("log.verbose.stopped").len(), 1);
    assert_eq!(h.settings_value("debugVerboseUntil"), None);
}

/// 文字起こしに失敗したら、理由と時間を書く（キーは書かない）。
// [LOG-009][LOG-056][LOG-085]
#[test]
fn a_failed_transcription_is_logged_with_the_reason() {
    let h = Harness::new();
    *h.fixture.api.transcription_status.lock().unwrap() = Some(500);
    let note = h.note("", "");
    h.ok("start_recording", json!({ "noteId": note }));
    let failed = wait_until("文字起こしの失敗のログ", || {
        h.debug_log_events("transcription.failed")
            .into_iter()
            .next()
    });
    assert_eq!(failed["v"], 2);
    assert_eq!(failed["level"], "error");
    assert_eq!(failed["fields"]["kind"], "api");
    assert_eq!(failed["fields"]["service"], "openai");
    assert_eq!(failed["fields"]["status"], 500);
    assert_eq!(failed["fields"]["attempt"], 1);
    assert_eq!(failed["fields"]["maxAttempts"], 4);
    assert_eq!(failed["fields"]["willRetry"], true);
    assert!(failed["fields"].get("reason").is_none(), "{failed}");
    h.ok("stop_recording", json!({}));
    assert!(!h.debug_log_text().contains(OPENAI_KEY));
}

/// 会議の開始・終了と、自動で録音を始めなかった理由を書く。
// [LOG-044][LOG-047]
#[test]
fn meeting_events_and_why_recording_did_not_start_are_logged() {
    let h = Harness::without_keys();
    h.meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    h.save_settings(|s| s.auto_record_meetings = false);
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));

    let started: Vec<Value> = h
        .debug_log_events("meeting.started")
        .iter()
        .map(|l| l["fields"]["app"].clone())
        .collect();
    assert_eq!(started, vec![json!("slackHuddle"), json!("googleMeet")]);
    assert_eq!(h.debug_log_events("meeting.ended").len(), 2);
    let skipped: Vec<(Value, Value)> = h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .map(|l| (l["fields"]["app"].clone(), l["fields"]["reason"].clone()))
        .collect();
    assert_eq!(
        skipped,
        vec![
            (json!("slackHuddle"), json!("noApiKey")),
            (json!("googleMeet"), json!("autoRecordOff"))
        ]
    );
    assert_eq!(
        h.debug_log_events("meeting.auto_record.skipped")[0]["fields"]["service"],
        "openai"
    );
    let stop_skipped = h.debug_log_events("meeting.auto_stop.skipped");
    assert_eq!(stop_skipped[0]["fields"]["reason"], "noAutoRecording");
}

/// 更新の確認の結果（見つけた版、または失敗の理由）を書く。
// [LOG-004][LOG-020]
#[test]
fn update_checks_are_logged() {
    let h = Harness::new();
    h.ok("check_for_update", json!({}));
    let checked = h.debug_log_events("update.checked");
    assert_eq!(checked.len(), 1);
    assert_eq!(checked[0]["fields"]["available"], "99.0.0");
    assert_eq!(
        checked[0]["fields"]["current"],
        h.app.package_info().version.to_string().as_str()
    );
    drop(h);

    let h = Harness::with_endpoint("/update-none/latest.json");
    assert!(h.call("check_for_update", json!({})).is_err());
    let failed = h.debug_log_events("update.check_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["v"], 2);
    assert_eq!(failed[0]["level"], "error");
    assert!(
        failed[0]["fields"]["kind"].as_str().is_some(),
        "{}",
        failed[0]
    );
    assert!(
        failed[0]["fields"]["cause"].as_str().is_some(),
        "{}",
        failed[0]
    );
    assert!(failed[0]["fields"].get("reason").is_none(), "{}", failed[0]);
}

/// 画面の出来事は、許可リストで検証した定義済みの出来事と欄だけを書く。自由記述の文や未知の欄は除外する。
// [LOG-008][LOG-009][LOG-059][LOG-060]
#[test]
fn ui_events_are_logged_with_their_source() {
    let h = Harness::new();
    h.ok(
        "write_debug_log",
        json!({
            "level": "error",
            "event": "command_failed",
            "fields": {
                "command": "set_api_key",
                "kind": "authError",
                "message": "bad sk-live-ABCDEF123456 C:\\Users\\taro\\secret.db",
                "extra": "drop-unknown-field"
            }
        }),
    );
    h.ok(
        "write_debug_log",
        json!({
            "level": "info",
            "event": "ui.loaded",
            "fields": { "view": "main", "secret": "drop-me" }
        }),
    );
    let failed = h.debug_log_events("ui.command_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["v"], 2);
    assert_eq!(
        (&failed[0]["level"], &failed[0]["source"]),
        (&json!("error"), &json!("ui"))
    );
    assert_eq!(failed[0]["fields"]["command"], "set_api_key");
    assert_eq!(failed[0]["fields"]["kind"], "authError");
    assert!(
        failed[0]["fields"].get("message").is_none(),
        "{}",
        failed[0]
    );
    assert!(failed[0]["fields"].get("extra").is_none(), "{}", failed[0]);
    let text = h.debug_log_text();
    for forbidden in [
        "ABCDEF123456",
        "taro",
        "secret.db",
        "drop-unknown-field",
        "drop-me",
    ] {
        assert!(
            !text.contains(forbidden),
            "{forbidden} がログに残っています: {text}"
        );
    }
    let loaded = h.debug_log_events("ui.loaded");
    assert_eq!(loaded[0]["source"], "ui");
    assert_eq!(loaded[0]["fields"], json!({ "view": "main" }));
}

/// 書き出した zip には、ログ・会議の検出の記録・環境の情報が入り、API キーと本文は入らない。
// [LOG-011][LOG-069][MTG-059][SEC-002][LOG-009]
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
    let names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().unwrap().to_string())
        .collect();
    for name in ["README.txt", "environment.json", "meeting-detection.json"] {
        assert!(names.contains(&name.to_string()), "{names:?}");
    }
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("logs/kiroscribe-") && n.ends_with(".log")),
        "{names:?}"
    );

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
    zip.by_name("environment.json")
        .unwrap()
        .read_to_string(&mut env)
        .unwrap();
    let env: Value = serde_json::from_str(&env).unwrap();
    assert_eq!(env["appVersion"], h.ok("get_app_version", json!({})));
    assert_eq!(env["settings"]["openaiKeyConfigured"], true);
    assert_eq!(env["settings"]["myNameSet"], true);
    assert!(
        all.contains("recording.started"),
        "ログのファイルが入っていない"
    );
    assert!(
        all.contains("\"reason\":\"userMain\""),
        "保存する zip に停止の理由が入っていない"
    );
    // 書き出しを始めたことも書く
    assert_eq!(h.debug_log_events("log.bundle.saving").len(), 1);
}

/// 起動（アプリと OS のバージョン）と終了（終了理由を含む）を書く。
// [LOG-003]
#[test]
fn start_and_exit_are_logged() {
    let h = Harness::new();
    crate::log_started(h.app.handle(), true);
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);
    let started = h.debug_log_events("app.started");
    assert_eq!(started.len(), 1);
    assert_eq!(
        started[0]["fields"]["appVersion"],
        h.ok("get_app_version", json!({}))
    );
    assert!(!started[0]["fields"]["os"].as_str().unwrap().is_empty());
    // Windows のビルド番号（Windows 以外では null）
    assert_eq!(
        started[0]["fields"]["osBuild"].is_string(),
        cfg!(windows),
        "{}",
        started[0]
    );
    assert_eq!(started[0]["fields"]["autostart"], true);
    let exits = h.debug_log_events("app.exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["fields"]["reason"], "other");
}

impl Harness {
    /// 起動し直したときと同じく、保存してある「詳しい記録」の期限を読み込む。
    fn restart_debug_log(&self) {
        let log = self.app.state::<DebugLog>();
        crate::debug::restore_verbose(&log, &self.state().db(), super::super::log_time());
    }

    fn save_verbose_until(&self, until: i64) {
        self.state()
            .db()
            .set_value(VERBOSE_KEY, &until.to_string())
            .unwrap();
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
// [LOG-068]
#[test]
fn verbose_logging_that_expires_while_running_is_ended_once() {
    let h = Harness::new();
    let until = super::super::log_time().wall_ms + 600;
    h.save_verbose_until(until);
    h.restart_debug_log();
    assert_eq!(
        h.ok("get_debug_log_status", json!({}))["verboseUntil"],
        until,
        "期限内の再起動では続ける"
    );
    assert!(h.debug_log_events("log.verbose.ended").is_empty());
    assert_eq!(h.settings_value(VERBOSE_KEY), Some(until.to_string()));

    std::thread::sleep(Duration::from_millis(700));
    h.ok(
        "write_debug_log",
        json!({ "level": "info", "event": "ui.loaded", "fields": { "view": "main" } }),
    );
    h.ok(
        "write_debug_log",
        json!({ "level": "info", "event": "ui.loaded", "fields": { "view": "main" } }),
    );
    wait_until("保存した期限を消す", || {
        h.settings_value(VERBOSE_KEY).is_none().then_some(())
    });
    assert_eq!(
        h.ok("get_debug_log_status", json!({}))["verboseUntil"],
        Value::Null
    );
    let ended = h.debug_log_events("log.verbose.ended");
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_ended_today(&ended[0], until);

    // 期限が過ぎたあとに起動し直しても、もう一度は書かない
    h.restart_debug_log();
    h.ok(
        "write_debug_log",
        json!({ "level": "info", "event": "ui.loaded" }),
    );
    assert_eq!(h.debug_log_events("log.verbose.ended").len(), 1);
}

/// アプリを止めている間に期限が過ぎたら、起動したときにオフに戻したことをその日のログに 1 回だけ書き、
/// 保存した期限を消す。もう一度起動し直しても、書き直さない。
// [LOG-068]
#[test]
fn verbose_logging_that_expired_while_stopped_is_ended_once_at_the_next_start() {
    let h = Harness::new();
    let until = now_ms() - 2 * 24 * 60 * 60 * 1000;
    h.save_verbose_until(until);
    h.restart_debug_log();
    assert_eq!(h.settings_value(VERBOSE_KEY), None, "保存した期限を消す");
    assert_eq!(
        h.ok("get_debug_log_status", json!({}))["verboseUntil"],
        Value::Null
    );
    let ended = h.debug_log_events("log.verbose.ended");
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_ended_today(&ended[0], until);

    h.restart_debug_log();
    h.ok(
        "write_debug_log",
        json!({ "level": "info", "event": "ui.loaded" }),
    );
    assert_eq!(
        h.debug_log_events("log.verbose.ended").len(),
        1,
        "起動し直しても書き直さない"
    );

    // 動いている間にオンにし直せば、また期限まで続く
    let on = h.ok("set_debug_verbose", json!({ "enabled": true }));
    assert!(on["verboseUntil"].as_i64().unwrap() > now_ms());
    h.restart_debug_log();
    assert_eq!(
        h.ok("get_debug_log_status", json!({}))["verboseUntil"],
        on["verboseUntil"]
    );
}

/// 画面から渡された出来事の名前が使えない形でも、画面のものと分かる名前（ui.invalid-event-name）で書く。
// [LOG-008]
#[test]
fn an_invalid_ui_event_name_keeps_the_ui_prefix() {
    let h = Harness::new();
    h.ok(
        "write_debug_log",
        json!({ "level": "error", "event": "Bad Name!", "fields": { "x": 1 } }),
    );
    h.ok(
        "write_debug_log",
        json!({ "level": "info", "event": "ui.Bad" }),
    );
    let invalid = h.debug_log_events("ui.invalid-event-name");
    assert_eq!(invalid.len(), 2, "{}", h.debug_log_text());
    assert_eq!(
        (&invalid[0]["level"], &invalid[0]["source"]),
        (&json!("error"), &json!("ui"))
    );
    assert!(h.debug_log_events("invalid-event-name").is_empty());
}

/// 手動の更新の失敗は、段階（ダウンロード・インストール）ごとに、構造化された分類と原因を書く。
/// 録音中で見送ったときは、固定の理由を書く。
// [LOG-019][LOG-020][LOG-022]
#[test]
fn manual_update_failures_are_logged_by_stage() {
    let h = Harness::new();
    h.ok("check_for_update", json!({}));
    assert!(h.call("install_update", json!({})).is_err());
    let failed = h.debug_log_events("update.download_failed");
    assert_eq!(failed.len(), 1, "{}", h.debug_log_text());
    assert_eq!(failed[0]["v"], 2);
    assert_eq!(failed[0]["level"], "error");
    assert_eq!(
        (&failed[0]["fields"]["auto"], &failed[0]["fields"]["kind"]),
        (&json!(false), &json!("signature"))
    );
    assert!(
        failed[0]["fields"]["cause"].as_str().is_some(),
        "{}",
        failed[0]
    );
    assert!(failed[0]["fields"].get("reason").is_none(), "{}", failed[0]);
    assert!(
        h.debug_log_events("update.install_failed").is_empty(),
        "インストールの段階には進んでいない"
    );
    assert!(
        h.debug_log_events("update.installing").is_empty(),
        "ダウンロード失敗時は update.installing を書かない"
    );
    drop(h);

    let h = Harness::with_endpoint("/update-signed-slow/latest.json");
    h.set_key(kiroscribe_core::secrets::Provider::OpenAi, OPENAI_KEY);
    let note = h.note("更新のテスト", "");
    h.ok("check_for_update", json!({}));
    let installing = h.spawn("install_update", json!({}));
    wait_until("ダウンロードの開始", || {
        h.events("update-status")
            .iter()
            .any(|s| s["phase"] == "downloading")
            .then_some(())
    });
    h.ok("start_recording", json!({ "noteId": note }));
    assert!(installing.join().unwrap().is_err());
    let postponed = h.debug_log_events("update.install_postponed");
    assert_eq!(postponed.len(), 1);
    assert_eq!(postponed[0]["fields"]["reason"], "recording");
    assert!(
        h.debug_log_events("update.installing").is_empty(),
        "ダウンロード後に見送ったときは update.installing を書かない"
    );
    h.ok("stop_recording", json!({}));

    assert!(h.call("install_update", json!({})).is_err());
    let installing_logs = h.debug_log_events("update.installing");
    assert_eq!(
        installing_logs.len(),
        1,
        "インストーラ起動直前に 1 回だけ書く"
    );
    assert_eq!(installing_logs[0]["fields"]["auto"], false);
    let failed = h.debug_log_events("update.install_failed");
    assert_eq!(failed.len(), 1, "{}", h.debug_log_text());
    assert_eq!(failed[0]["fields"]["auto"], false);
    assert_ne!(
        failed[0]["fields"]["kind"], "signature",
        "署名の確認は通っている"
    );
    assert!(
        failed[0]["fields"]["cause"].as_str().is_some(),
        "{}",
        failed[0]
    );
    assert!(failed[0]["fields"].get("reason").is_none(), "{}", failed[0]);
    assert!(h.debug_log_events("update.download_failed").is_empty());
}

/// 更新プラグインの `Error::Io`（`tempfile::PathError` の `{:?}` パスを含む場合）と `PreviousAppNotRestored` は、
/// ログにパスを一切出さず、分類・IO 種類・OS エラー番号だけを書く。
// [LOG-020][LOG-060]
#[test]
fn updater_io_and_path_errors_never_leak_local_paths_into_logs() {
    let h = Harness::new();
    let missing_dir = h
        .fixture
        .dir
        .join("Users")
        .join("山田 太郎")
        .join("OneDrive - さくら商事")
        .join("missing");
    let temp_err = tempfile::tempdir_in(&missing_dir).unwrap_err();
    assert!(
        temp_err.to_string().contains("山田 太郎") || format!("{temp_err:?}").contains("山田 太郎"),
        "前提: エラー自体にはパスが含まれる"
    );
    let updater_io = tauri_plugin_updater::Error::Io(temp_err);
    crate::update::log_failure(
        h.app.handle(),
        crate::update::UpdateFailureStage::Install,
        Some(true),
        &updater_io.into(),
    );

    let restore_err = tauri_plugin_updater::Error::PreviousAppNotRestored(
        std::path::PathBuf::from(r"C:\Users\山田 太郎\AppData\Local\Kiroscribe\old.exe"),
    );
    crate::update::log_failure(
        h.app.handle(),
        crate::update::UpdateFailureStage::Install,
        Some(false),
        &restore_err.into(),
    );

    let failed = h.debug_log_events("update.install_failed");
    assert_eq!(failed.len(), 2, "{}", h.debug_log_text());
    assert_eq!(failed[0]["fields"]["kind"], "other");
    assert_eq!(failed[0]["fields"]["cause"], "io");
    assert!(
        failed[0]["fields"]["ioKind"].as_str().is_some(),
        "{}",
        failed[0]
    );
    assert_eq!(failed[1]["fields"]["kind"], "other");
    assert_eq!(failed[1]["fields"]["cause"], "previousAppNotRestored");
    let text = h.debug_log_text();
    for forbidden in ["山田", "さくら商事", "OneDrive", "AppData", "old.exe"] {
        assert!(
            !text.contains(forbidden),
            "{forbidden} がログに残っています: {text}"
        );
    }
}

/// ノート ID にパスや利用者名を渡してコマンドを呼んでも、ログには `"invalid"` と構造化分類だけが残る。
// [LOG-006][LOG-053][LOG-055][LOG-059][LOG-060][LOG-008]
#[test]
fn note_id_and_ipc_inputs_with_paths_never_leak_into_logs() {
    let h = Harness::new();
    let bad_id = r"C:\Users\山田 太郎\OneDrive - さくら商事\secret.db";
    let err = h
        .call("start_recording", json!({ "noteId": bad_id }))
        .unwrap_err();
    assert!(!err.is_empty());
    h.ok(
        "answer_recording_check",
        json!({ "noteId": bad_id, "deadline": 1, "keep": true }),
    );
    h.ok(
        "write_debug_log",
        json!({
            "level": "error",
            "event": "ui.error",
            "fields": {
                "view": "main",
                "kind": "TypeError",
                "file": r"C:\Users\山田 太郎\src\main.tsx",
                "line": 12,
                "message": bad_id
            }
        }),
    );

    let start_failed = h.debug_log_events("recording.start_failed");
    assert_eq!(start_failed.len(), 1);
    assert_eq!(start_failed[0]["fields"]["noteId"], "invalid");
    assert_eq!(start_failed[0]["fields"]["op"], "loadNote");
    assert_eq!(start_failed[0]["fields"]["kind"], "noteNotFound");

    let answered = h.debug_log_events("recording.check.answered");
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0]["fields"]["noteId"], "invalid");

    let ui_err = h.debug_log_events("ui.error");
    assert_eq!(ui_err.len(), 1);
    assert_eq!(ui_err[0]["fields"]["kind"], "typeError");
    assert!(ui_err[0]["fields"].get("file").is_none());
    assert!(ui_err[0]["fields"].get("line").is_none());
    assert!(ui_err[0]["fields"].get("message").is_none());

    let text = h.debug_log_text();
    for forbidden in ["山田", "さくら商事", "OneDrive", "secret.db", "main.tsx"] {
        assert!(
            !text.contains(forbidden),
            "{forbidden} がログに残っています: {text}"
        );
    }
}

/// 保存と提出の ZIP 出力は、新旧混在・部分マスク済み・0.4.3 の題・不完全な JSON・未知欄・値上限付近の行を
/// 原本を変えずに検証・抽出し、画面と ZIP の説明文が旧版の自由記述省略を一致して案内する。
// [LOG-060][LOG-071][LOG-073][SEC-024]
#[test]
fn saved_and_submitted_bundles_sanitize_mixed_legacy_and_v2_logs_without_mutating_originals() {
    let h = Harness::new();
    let log_dir = h.app.state::<DebugLog>().dir().to_path_buf();
    let yesterday = chrono::Local::now().date_naive() - chrono::Duration::days(1);
    let mixed_name = kiroscribe_core::debug_log::file_name(yesterday);
    let mixed_path = log_dir.join(&mixed_name);
    let near_cap_apps: Vec<Value> = (0..1020).map(|_| json!("slack.exe")).collect();
    let near_cap_v2 = serde_json::to_string(&json!({
        "v": 2,
        "at": "2026-11-28T10:05:00.000+09:00",
        "level": "info",
        "source": "app",
        "event": "meeting.check",
        "fields": { "micInUse": near_cap_apps }
    }))
    .unwrap();
    let mixed_content = [
        r#"{"at":"2026-11-28T10:00:00.000+09:00","level":"error","source":"ui","event":"ui.command_failed","fields":{"command":"add_search_folder","message":"D:\\<path> 見積書.xlsx）を開けません C:\\Users\\<user>'brien\\x"}}"#,
        r#"{"at":"2026-11-28T10:01:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"verdict":"noMeetingTab","browserTitles":["秘密の会議タイトル"],"phase":"idle"}}"#,
        r#"{"at":"2026-11-28T10:02:00.000+09:00","level":"info","source":"app","event":"custom.unknown","fields":{"secret":"drop-me"}}"#,
        r#"{"at":"2026-11-28T10:03:00.000+09:00","level":"info","source":"app","event":"broken-json"#,
        &near_cap_v2,
    ]
    .join("\n")
        + "\n";
    std::fs::write(&mixed_path, &mixed_content).unwrap();

    let saved_zip_path = h.fixture.dir.join("mixed-bundle.zip");
    let _ = std::fs::remove_file(&saved_zip_path);
    h.ok("save_debug_bundle", json!({ "path": saved_zip_path }));
    h.ok("submit_debug_logs", json!({ "requestId": "mixed-check" }));

    // 原本は一切書き換えない
    assert_eq!(std::fs::read_to_string(&mixed_path).unwrap(), mixed_content);

    let submitted_bytes = h.requests("/logs/v1/logs/kiroscribe").pop().unwrap().body;
    let saved_bytes = std::fs::read(&saved_zip_path).unwrap();

    for bytes in [saved_bytes, submitted_bytes] {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut readme = String::new();
        zip.by_name("README.txt")
            .unwrap()
            .read_to_string(&mut readme)
            .unwrap();
        assert!(readme.contains("旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。"), "{readme}");

        let mut mixed_out = String::new();
        zip.by_name(&format!("logs/{mixed_name}"))
            .unwrap()
            .read_to_string(&mut mixed_out)
            .unwrap();
        for forbidden in [
            "見積書",
            "'brien",
            "秘密の会議タイトル",
            "browserTitles",
            "custom.unknown",
            "drop-me",
            "broken-json",
        ] {
            assert!(
                !mixed_out.contains(forbidden),
                "{forbidden} が ZIP に残っています: {mixed_out}"
            );
        }
        let parsed: Vec<Value> = mixed_out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(parsed.len(), 3, "{mixed_out}");
        assert_eq!(parsed[0]["event"], "ui.command_failed");
        assert_eq!(parsed[0]["fields"]["command"], "add_search_folder");
        assert!(parsed[0]["fields"].get("message").is_none());
        assert_eq!(parsed[1]["event"], "meeting.check");
        assert_eq!(parsed[1]["fields"]["verdict"], "noMeetingTab");
        assert_eq!(parsed[2]["v"], 2);
        assert_eq!(
            parsed[2]["fields"]["micInUse"].as_array().unwrap().len(),
            1020
        );
    }

    // 画面（LogSubmitDialog.tsx）と ZIP の README.txt が同じ旧版説明文を持つこと
    let settings_tsx = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("src/components/LogSubmitDialog.tsx"),
    )
    .unwrap();
    assert!(
        settings_tsx.contains("旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。"),
        "LogSubmitDialog.tsx と README.txt の旧版ログ説明が食い違っています"
    );
}

/// `KNOWN_UI_COMMANDS` が `src-tauri/src/lib.rs` の登録コマンド一覧と一致していることを確かめる。
// [LOG-008][IPC-001]
#[test]
fn known_ui_commands_matches_registered_tauri_commands() {
    let lib_rs = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"),
    )
    .unwrap();
    let start = lib_rs
        .find("tauri::generate_handler![")
        .expect("generate_handler");
    let body = &lib_rs[start..];
    let end = body.find(']').expect("generate_handler end");
    let registered: std::collections::BTreeSet<&str> = body[..end]
        .lines()
        .skip(1)
        .filter_map(|line| {
            let trimmed = line.trim().trim_end_matches(',');
            trimmed.rsplit_once("::").map(|(_, name)| name)
        })
        .collect();
    let allowed: std::collections::BTreeSet<&str> = kiroscribe_core::debug_log::KNOWN_UI_COMMANDS
        .iter()
        .copied()
        .collect();
    assert_eq!(
        allowed, registered,
        "KNOWN_UI_COMMANDS と generate_handler! の差分があります"
    );
}

/// 外部 API のエラー応答にローカルパスや API キー断片が含まれていても、
/// ログにはサービス名・分類・HTTP ステータスだけを残し、応答本文を残さない。
// [LOG-009][LOG-057][LOG-060][LOG-085][SEC-019]
#[test]
fn api_error_responses_with_paths_and_secrets_never_enter_debug_logs() {
    let h = Harness::new();
    let note = h.note("API エラー試験", "- メモ");
    *h.fixture.api.claude.lock().unwrap() = super::super::fixture::ClaudeReply::status_with_message(
        400,
        r"invalid request for C:\Users\山田 太郎\OneDrive - さくら商事\secret.db with sk-ant-secret999999",
    );
    let err = h
        .call("enhance_note", json!({ "noteId": note }))
        .unwrap_err();
    assert!(
        !err.contains("sk-ant-secret999999"),
        "画面のエラーでも API キーはマスク処理する: {err}"
    );

    let failed = h.debug_log_events("ai.failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["fields"]["kind"], "enhance");
    assert_eq!(failed[0]["fields"]["errorKind"], "api");
    assert_eq!(failed[0]["fields"]["service"], "anthropic");
    assert_eq!(failed[0]["fields"]["status"], 400);
    assert!(failed[0]["fields"].get("reason").is_none(), "{}", failed[0]);

    let text = h.debug_log_text();
    for forbidden in [
        "山田",
        "さくら商事",
        "OneDrive",
        "secret.db",
        "sk-ant-secret",
    ] {
        assert!(
            !text.contains(forbidden),
            "{forbidden} がログに残っています: {text}"
        );
    }
}

/// Windows のセッション終了通知を記録し、取り消し時はフラグを戻し、終了時は reason="sessionEnding" で終了を記録する。
// [LOG-003][LOG-013][LOG-080]
#[test]
fn session_ending_events_and_exit_reason_are_logged() {
    use kiroscribe_core::debug_log::{ExitReason, SessionEndFlags, SessionEndPhase};

    let h = Harness::new();
    let started_ms = now_ms();
    crate::lifecycle::on_startup_db_opened(
        h.app.handle(),
        &h.state().db(),
        None,
        false,
        started_ms,
        Some(100_000),
    );

    let shutdown = SessionEndFlags::from_lparam(0);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, shutdown);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Cancelled, shutdown);
    assert_eq!(
        crate::lifecycle::resolve_exit_reason(h.app.handle()),
        ExitReason::Other,
        "セッション終了が取り消されたら通常扱いへ戻る"
    );

    let logoff = SessionEndFlags::from_lparam(0x8000_0000_u32 as isize);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Query, logoff);
    crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Ending, logoff);
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

    let session_events = h.debug_log_events("app.session_ending");
    assert_eq!(session_events.len(), 4);
    assert_eq!(session_events[0]["fields"]["phase"], "query");
    assert_eq!(session_events[0]["fields"]["kind"], "shutdown");
    assert_eq!(session_events[1]["fields"]["phase"], "cancelled");
    assert_eq!(session_events[3]["fields"]["phase"], "ending");
    assert_eq!(session_events[3]["fields"]["kind"], "logoff");
    assert_eq!(session_events[3]["fields"]["logoff"], true);

    let exits = h.debug_log_events("app.exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["fields"]["reason"], "sessionEnding");

    let run_state = crate::lifecycle::load_run_state(&h.state().db()).unwrap();
    assert!(run_state.clean_exit);
    assert_eq!(run_state.exit_reason, Some(ExitReason::SessionEnding));
}

/// 隠しウィンドウとメインウィンドウのどちらへ先に WM_ENDSESSION が届いても、
/// app.exit より前に app.session_ending(ending) を重複なく 1 回記録し、終了理由が sessionEnding になることを確かめる。
// [LOG-003][LOG-080]
#[test]
fn session_ending_records_ending_once_before_exit_for_both_window_orders() {
    use kiroscribe_core::debug_log::{SessionEndFlags, SessionEndPhase};
    use kiroscribe_core::windows_session::SessionEndDeduplicator;

    let shutdown = SessionEndFlags::from_lparam(0);
    let tao_hwnd = 100;
    let main_hwnd = 200;

    // 1. 隠しウィンドウ先行（query のみ両方、ending は隠しウィンドウだけで終了処理へ入る）
    {
        let h = Harness::new();
        let mut dedup = SessionEndDeduplicator::new();
        for (hwnd, phase) in [
            (tao_hwnd, SessionEndPhase::Query),
            (main_hwnd, SessionEndPhase::Query),
            (tao_hwnd, SessionEndPhase::Ending),
        ] {
            if dedup.should_record(hwnd, phase, shutdown) {
                crate::lifecycle::record_session_end(h.app.handle(), phase, shutdown);
            }
        }
        crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

        let events: Vec<Value> = h
            .debug_log_text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| {
                matches!(
                    line["event"].as_str(),
                    Some("app.session_ending" | "app.exit")
                )
            })
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["event"], "app.session_ending");
        assert_eq!(events[0]["fields"]["phase"], "query");
        assert_eq!(events[1]["event"], "app.session_ending");
        assert_eq!(events[1]["fields"]["phase"], "ending");
        assert_eq!(events[2]["event"], "app.exit");
        assert_eq!(events[2]["fields"]["reason"], "sessionEnding");
    }

    // 2. メインウィンドウ先行（ending がメインウィンドウ、次に隠しウィンドウへ届く）
    {
        let h = Harness::new();
        let mut dedup = SessionEndDeduplicator::new();
        for (hwnd, phase) in [
            (main_hwnd, SessionEndPhase::Query),
            (tao_hwnd, SessionEndPhase::Query),
            (main_hwnd, SessionEndPhase::Ending),
            (tao_hwnd, SessionEndPhase::Ending),
        ] {
            if dedup.should_record(hwnd, phase, shutdown) {
                crate::lifecycle::record_session_end(h.app.handle(), phase, shutdown);
            }
        }
        crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

        let events: Vec<Value> = h
            .debug_log_text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| {
                matches!(
                    line["event"].as_str(),
                    Some("app.session_ending" | "app.exit")
                )
            })
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["event"], "app.session_ending");
        assert_eq!(events[0]["fields"]["phase"], "query");
        assert_eq!(events[1]["event"], "app.session_ending");
        assert_eq!(events[1]["fields"]["phase"], "ending");
        assert_eq!(events[2]["event"], "app.exit");
        assert_eq!(events[2]["fields"]["reason"], "sessionEnding");
    }

    // 3. query を経ず直接 ending が届いた場合も ending と reason="sessionEnding" を記録する
    {
        let h = Harness::new();
        let critical = SessionEndFlags::from_lparam(0x4000_0000_u32 as isize);
        let mut dedup = SessionEndDeduplicator::new();
        if dedup.should_record(tao_hwnd, SessionEndPhase::Ending, critical) {
            crate::lifecycle::record_session_end(h.app.handle(), SessionEndPhase::Ending, critical);
        }
        crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);

        let events: Vec<Value> = h
            .debug_log_text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| {
                matches!(
                    line["event"].as_str(),
                    Some("app.session_ending" | "app.exit")
                )
            })
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "app.session_ending");
        assert_eq!(events[0]["fields"]["phase"], "ending");
        assert_eq!(events[0]["fields"]["kind"], "critical");
        assert_eq!(events[1]["event"], "app.exit");
        assert_eq!(events[1]["fields"]["reason"], "sessionEnding");
    }
}

/// 前回起動が終了記録なしで途絶えていた場合、次回起動で app.previous_exit_missing を書き、
/// 正常終了や更新失敗からの復元とも矛盾しないことを確かめる。
// [LOG-013][LOG-082][LOG-084]
#[test]
fn previous_exit_missing_is_detected_on_startup_after_unclean_stop() {
    use kiroscribe_core::debug_log::{AiTaskKind, ExitReason, LogEvent, SafeNoteId};

    let h = Harness::new();
    let t0 = now_ms() - 120_000;
    let log = h.app.state::<DebugLog>();
    let t0_dt = chrono::DateTime::from_timestamp_millis(t0).unwrap();
    log.record_at(
        t0_dt,
        LogEvent::AppStarted {
            app_version: "0.5.9".into(),
            os: "Windows 11".into(),
            os_build: Some("26100.1".into()),
            arch: "x86_64",
            autostart: true,
        },
    );
    log.record_at(
        chrono::DateTime::from_timestamp_millis(t0 + 10_000).unwrap(),
        LogEvent::AiStarted {
            kind: AiTaskKind::Enhance,
            note_id: SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111"),
            model: "claude-opus-5-5".into(),
        },
    );
    crate::lifecycle::save_run_state(
        &h.state().db(),
        &crate::lifecycle::RunState {
            started_at_ms: t0,
            os_uptime_ms: Some(3_600_000),
            clean_exit: false,
            exit_reason: None,
            app_version: Some("0.0.1".into()),
        },
    );
    let app_version = h.app.package_info().version.to_string();
    let saved_version = || {
        crate::lifecycle::load_run_state(&h.state().db())
            .unwrap()
            .app_version
    };

    // 次の起動: 既存ログを読んでから新しい起動を記録する
    let prev = log.inspect_previous_session();
    let t1 = t0 + 120_000;
    crate::log_started(h.app.handle(), true);
    let emitted = crate::lifecycle::on_startup_db_opened(
        h.app.handle(),
        &h.state().db(),
        prev.as_ref(),
        false,
        t1,
        Some(3_720_000),
    );
    assert!(emitted.is_some());
    assert_eq!(saved_version().as_deref(), Some(app_version.as_str()));

    let missing = h.debug_log_events("app.previous_exit_missing");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0]["level"], "error");
    assert_eq!(missing[0]["fields"]["lastEvent"], "ai.started");
    assert_eq!(missing[0]["fields"]["activeWork"], json!(["enhance"]));
    assert_eq!(missing[0]["fields"]["osRebooted"], false);
    assert_eq!(missing[0]["fields"]["hadPanic"], false);
    assert_eq!(missing[0]["fields"]["hadSessionEnding"], false);
    assert_eq!(missing[0]["fields"]["versionChanged"], true);

    // 起動・終了の状態はデータベースに持ち、ZIP には入れない
    let stored = h.settings_value(crate::lifecycle::RUN_STATE_KEY).unwrap();
    assert!(stored.contains("startedAtMs"), "{stored}");
    let out = h.fixture.dir.join("run-state-bundle.zip");
    let _ = std::fs::remove_file(&out);
    h.ok("save_debug_bundle", json!({ "path": out }));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    for i in 0..zip.len() {
        let mut bytes = Vec::new();
        zip.by_index(i).unwrap().read_to_end(&mut bytes).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("startedAtMs"));
    }

    // 更新インストール前の正常終了マーク後、失敗したら実行中状態へ戻す
    crate::lifecycle::mark_clean_exit_for_app(h.app.handle(), ExitReason::Update);
    assert!(
        crate::lifecycle::load_run_state(&h.state().db())
            .unwrap()
            .clean_exit
    );
    assert_eq!(saved_version().as_deref(), Some(app_version.as_str()));
    crate::lifecycle::restore_running_state(h.app.handle(), &h.state().db());
    assert!(
        !crate::lifecycle::load_run_state(&h.state().db())
            .unwrap()
            .clean_exit
    );
    assert_eq!(saved_version().as_deref(), Some(app_version.as_str()));

    // 正常終了後の次回起動では app.previous_exit_missing を出さない
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);
    let prev_after_clean = log.inspect_previous_session();
    let emitted_after_clean = crate::lifecycle::on_startup_db_opened(
        h.app.handle(),
        &h.state().db(),
        prev_after_clean.as_ref(),
        false,
        t1 + 60_000,
        Some(3_780_000),
    );
    assert!(emitted_after_clean.is_none());
    assert_eq!(h.debug_log_events("app.previous_exit_missing").len(), 1);
}

/// パニックフックが、パニックメッセージやパスを含めず、アプリ内ソース位置・スレッド区分・進行中処理だけをログに書く。
// [LOG-013][LOG-081]
#[test]
fn panic_hook_records_app_location_and_active_work_without_message() {
    use kiroscribe_core::debug_log::ActiveWorkKind;

    struct ClearHookOnDrop;
    impl Drop for ClearHookOnDrop {
        fn drop(&mut self) {
            crate::lifecycle::clear_panic_hook_target();
        }
    }

    let h = Harness::new();
    let _clear = ClearHookOnDrop;
    let log = h.app.state::<DebugLog>().inner().clone();
    let counters = h.app.state::<crate::lifecycle::LifecycleState>().counters();
    crate::lifecycle::install_panic_hook(log, counters, std::thread::current().id());

    let _work = crate::lifecycle::track_work(h.app.handle(), ActiveWorkKind::Enhance);
    let caught = std::panic::catch_unwind(|| {
        panic!(r"secret-payload sk-ant-secret999999 C:\Users\taro\memo.txt");
    });
    assert!(caught.is_err());
    drop(_work);

    let panics = h.debug_log_events("app.panic");
    assert_eq!(panics.len(), 1);
    assert_eq!(panics[0]["level"], "error");
    assert_eq!(panics[0]["fields"]["origin"], "app");
    assert_eq!(
        panics[0]["fields"]["file"],
        "src-tauri/src/ipc_tests/flows/debug_log.rs"
    );
    assert!(panics[0]["fields"]["line"].is_u64());
    assert!(panics[0]["fields"]["col"].is_u64());
    assert_eq!(panics[0]["fields"]["thread"], "main");
    assert_eq!(panics[0]["fields"]["activeWork"], json!(["enhance"]));
    assert!(panics[0]["fields"].get("message").is_none());

    let text = h.debug_log_text();
    for forbidden in ["secret-payload", "sk-ant-secret", "taro", "memo.txt"] {
        assert!(
            !text.contains(forbidden),
            "{forbidden} がログに残っています: {text}"
        );
    }
}

/// 文字起こしの再試行（503 後の回復）・上限到達による最終失敗・401（再試行なし）が、
/// デバッグ用のログと終了時の統計・ZIP 出力で区別でき、秘密や本文を含めないことを確かめる。
// [LOG-007][LOG-009][LOG-056][LOG-073][TRN-013][TRN-014]
#[test]
fn transcription_retry_recovery_exhaustion_and_auth_error_are_distinguished_in_logs() {
    // 1. 503 を 1 回返した後に成功する（「詳しい記録」がオフでも回復を追える）
    {
        let h = Harness::new();
        h.save_settings(|s| s.capture_system_audio = false);
        h.fixture
            .api
            .transcription_statuses
            .lock()
            .unwrap()
            .push_back(503);
        let note = h.note("503 から回復", "");
        h.record_until_transcribed(&note);
        h.ok("stop_recording", json!({}));

        assert!(h.events("recording-error").is_empty());
        assert!(h.debug_log_events("recording.error").is_empty());
        let failed = h.debug_log_events("transcription.failed");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0]["level"], "error");
        assert_eq!(failed[0]["fields"]["noteId"], note.as_str());
        assert_eq!(failed[0]["fields"]["status"], 503);
        assert_eq!(failed[0]["fields"]["kind"], "api");
        assert_eq!(failed[0]["fields"]["service"], "openai");
        assert_eq!(failed[0]["fields"]["attempt"], 1);
        assert_eq!(failed[0]["fields"]["maxAttempts"], 4);
        assert_eq!(failed[0]["fields"]["willRetry"], true);
        assert!(failed[0]["fields"].get("reason").is_none());

        let recovered = h.debug_log_events("transcription.recovered");
        assert_eq!(recovered.len(), 1, "{recovered:?}");
        assert_eq!(recovered[0]["level"], "info");
        assert_eq!(recovered[0]["fields"]["noteId"], note.as_str());
        assert_eq!(recovered[0]["fields"]["attempt"], 2);
        assert!(recovered[0]["fields"]["ms"].as_i64().is_some());
        assert!(recovered[0]["fields"]["bytes"].as_u64().unwrap() > 0);
        // 詳しい記録はオフなので transcription.finished は出ない
        assert!(h.debug_log_events("transcription.finished").is_empty());

        let stopped = h.debug_log_events("recording.stopped");
        assert_eq!(stopped.len(), 1);
        let fields = &stopped[0]["fields"];
        assert!(fields["transcribed"].as_i64().unwrap() >= 1, "{fields}");
        assert_eq!(fields["transcriptionFailed"], 0, "{fields}");
        assert_eq!(fields["transcriptionRetried"], 1, "{fields}");

        // ZIP 出力後も新設のイベントと欄が保たれ、秘密・本文は含まれない
        let out = h.fixture.dir.join("retry-recovery-bundle.zip");
        let _ = std::fs::remove_file(&out);
        h.ok("save_debug_bundle", json!({ "path": out }));
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut bundled_logs = String::new();
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).unwrap();
            if file.name().unwrap().starts_with("logs/") {
                file.read_to_string(&mut bundled_logs).unwrap();
            }
        }
        let rows: Vec<Value> = bundled_logs
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let zipped_failed = rows
            .iter()
            .find(|r| r["event"] == "transcription.failed")
            .unwrap();
        assert_eq!(zipped_failed["fields"]["attempt"], 1);
        assert_eq!(zipped_failed["fields"]["maxAttempts"], 4);
        assert_eq!(zipped_failed["fields"]["willRetry"], true);
        let zipped_recovered = rows
            .iter()
            .find(|r| r["event"] == "transcription.recovered")
            .unwrap();
        assert_eq!(zipped_recovered["fields"]["attempt"], 2);
        let zipped_stopped = rows
            .iter()
            .find(|r| r["event"] == "recording.stopped")
            .unwrap();
        assert_eq!(zipped_stopped["fields"]["transcriptionFailed"], 0);
        assert_eq!(zipped_stopped["fields"]["transcriptionRetried"], 1);
        assert!(!bundled_logs.contains(OPENAI_KEY));
        assert!(!bundled_logs.contains(TRANSCRIPT));
    }

    // 2. 上限（4 回）まで 503 が続くと最終失敗が区別され、後続の発話は続けて保存される
    {
        let h = Harness::new();
        h.save_settings(|s| s.capture_system_audio = false);
        h.fixture
            .api
            .transcription_statuses
            .lock()
            .unwrap()
            .extend([503, 503, 503, 503]);
        let note = h.note("503 上限到達", "");
        h.ok("start_recording", json!({ "noteId": note }));
        wait_until("上限失敗の通知と後続発話の保存", || {
            (!h.events("recording-error").is_empty() && !h.segments(&note).is_empty()).then_some(())
        });
        h.ok("stop_recording", json!({}));

        let failed = h.debug_log_events("transcription.failed");
        assert_eq!(failed.len(), 4, "{failed:?}");
        let attempts: Vec<(u64, u64, bool, u64)> = failed
            .iter()
            .map(|row| {
                (
                    row["fields"]["attempt"].as_u64().unwrap(),
                    row["fields"]["maxAttempts"].as_u64().unwrap(),
                    row["fields"]["willRetry"].as_bool().unwrap(),
                    row["fields"]["status"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            attempts,
            vec![
                (1, 4, true, 503),
                (2, 4, true, 503),
                (3, 4, true, 503),
                (4, 4, false, 503),
            ]
        );
        assert!(h.debug_log_events("transcription.recovered").is_empty());
        let rec_errors = h.debug_log_events("recording.error");
        assert_eq!(rec_errors.len(), 1, "{rec_errors:?}");
        assert_eq!(rec_errors[0]["fields"]["kind"], "transcriptionFailed");
        assert_eq!(rec_errors[0]["fields"]["status"], 503);

        let stopped = h.debug_log_events("recording.stopped");
        assert_eq!(stopped.len(), 1);
        let fields = &stopped[0]["fields"];
        assert!(fields["transcribed"].as_i64().unwrap() >= 1, "{fields}");
        assert_eq!(fields["transcriptionFailed"], 1, "{fields}");
        assert_eq!(fields["transcriptionRetried"], 3, "{fields}");
    }

    // 3. 401 は再試行せず 1 回で終了し、録音を止める
    {
        let h = Harness::new();
        h.save_settings(|s| s.capture_system_audio = false);
        *h.fixture.api.transcription_status.lock().unwrap() = Some(401);
        let note = h.note("401 再試行なし", "");
        h.ok("start_recording", json!({ "noteId": note }));
        wait_until("401 で録音が止まる", || {
            (h.recording_state() == "idle").then_some(())
        });

        assert_eq!(h.transcriptions().len(), 1, "401 は再試行しない");
        let failed = h.debug_log_events("transcription.failed");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0]["fields"]["status"], 401);
        assert_eq!(failed[0]["fields"]["attempt"], 1);
        assert_eq!(failed[0]["fields"]["maxAttempts"], 4);
        assert_eq!(failed[0]["fields"]["willRetry"], false);
        assert!(h.debug_log_events("transcription.recovered").is_empty());

        let rec_errors = h.debug_log_events("recording.error");
        assert_eq!(rec_errors.len(), 1, "{rec_errors:?}");
        assert_eq!(rec_errors[0]["fields"]["kind"], "authError");
        assert_eq!(rec_errors[0]["fields"]["status"], 401);
        let stopping = h.debug_log_events("recording.stopping");
        assert_eq!(stopping[0]["fields"]["reason"], "authError");

        let stopped = h.debug_log_events("recording.stopped");
        assert_eq!(stopped.len(), 1);
        let fields = &stopped[0]["fields"];
        assert_eq!(fields["transcribed"], 0, "{fields}");
        assert_eq!(fields["transcriptionFailed"], 1, "{fields}");
        assert_eq!(fields["transcriptionRetried"], 0, "{fields}");

        let text = h.debug_log_text();
        assert!(!text.contains(OPENAI_KEY));
        assert!(!text.contains(TRANSCRIPT));
    }
}

/// OpenAI の文字起こしモデルの移行書き込みに失敗したとき、読み込みを続けつつ
/// エラー分類だけをデバッグ用のログ（settings.migration_failed）に記録し、保存値の中身は書かない。
// [SET-028][LOG-018]
#[test]
fn settings_migration_write_failure_is_logged_without_stored_values() {
    let h = Harness::new();
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("readonly-settings.db");
    let original = r#"{"transcriptionModel":"whisper-1","myName":"テスト呼び名"}"#;
    {
        let writable = kiroscribe_core::Database::open(&db_path).unwrap();
        writable.set_value("app", original).unwrap();
    }
    let read_only = kiroscribe_core::Database::open_read_only(&db_path).unwrap();

    let loaded = crate::debug::load_settings(h.app.handle(), &read_only).unwrap();
    assert_eq!(
        loaded.transcription_model,
        kiroscribe_core::settings::DEFAULT_TRANSCRIPTION_MODEL
    );
    assert_eq!(loaded.my_name, "テスト呼び名");

    let events = h.debug_log_events("settings.migration_failed");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["level"], "error");
    assert_eq!(events[0]["source"], "app");
    assert_eq!(events[0]["fields"]["kind"], "readOnly");
    assert!(events[0]["fields"]["sqliteCode"].is_number(), "{events:?}");

    let text = h.debug_log_text();
    assert!(!text.contains("whisper-1"), "{text}");
    assert!(!text.contains("テスト呼び名"), "{text}");

    // ZIP 出力でも settings.migration_failed の欄が保たれる
    let out = h.fixture.dir.join("settings-migration-bundle.zip");
    let _ = std::fs::remove_file(&out);
    h.ok("save_debug_bundle", json!({ "path": out }));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    let mut bundled = String::new();
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).unwrap();
        if file.name().unwrap().starts_with("logs/") {
            file.read_to_string(&mut bundled).unwrap();
        }
    }
    assert!(
        bundled.contains("\"settings.migration_failed\""),
        "{bundled}"
    );
    assert!(!bundled.contains("whisper-1"), "{bundled}");
    assert!(!bundled.contains("テスト呼び名"), "{bundled}");
}

/// マイクの一覧の取得に失敗したとき、cpal のエラーの種類・操作・OS の番号を recording.devices_failed に記録し、自由記述は残さない。
// [LOG-053][LOG-059]
#[test]
fn list_audio_devices_failure_records_audio_diagnostic_fields() {
    use kiroscribe_core::error::{AudioErrorKind, AudioOp, CoreError};

    let h = Harness::new();
    let result = crate::recording::list_audio_devices_with(h.app.handle(), || {
        Err(CoreError::audio_with(
            r"C:\Users\sample\secret 音声デバイス一覧の取得に失敗しました",
            AudioOp::ListInputDevices,
            Some(5),
            Some(AudioErrorKind::BackendError),
        ))
    });
    assert!(result.is_err());

    let events = h.debug_log_events("recording.devices_failed");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["level"], "error");
    assert_eq!(events[0]["source"], "app");
    assert_eq!(events[0]["fields"]["kind"], "audio");
    assert_eq!(events[0]["fields"]["audioOp"], "listInputDevices");
    assert_eq!(events[0]["fields"]["audioErrorKind"], "backendError");
    assert_eq!(events[0]["fields"]["osError"], 5);

    let text = h.debug_log_text();
    assert!(!text.contains("secret"), "{text}");
    assert!(!text.contains("sample"), "{text}");
}

// [LOG-068]
#[test]
fn normal_exit_refreshes_the_active_verbose_deadline() {
    let h = Harness::new();
    let on = h.ok("set_debug_verbose", json!({ "enabled": true }));
    let until = on["verboseUntil"].as_i64().unwrap();
    h.save_verbose_until(until - 9 * 3_600_000);
    h.state()
        .db()
        .delete_value("debugVerboseRemaining")
        .unwrap();
    crate::on_run_event(h.app.handle(), &tauri::RunEvent::Exit);
    assert_eq!(h.settings_value(VERBOSE_KEY), Some(until.to_string()));
    let saved = h.settings_value("debugVerboseRemaining").unwrap();
    assert!(saved.starts_with(&format!("{until}:")));
    h.restart_debug_log();
    assert_eq!(
        h.ok("get_debug_log_status", json!({}))["verboseUntil"],
        until
    );
}
