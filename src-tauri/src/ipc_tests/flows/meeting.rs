//! 会議の自動検出: 確定した開始・終了を受けたときの、ノートの作成・録音・ポップアップ。
//! 検出そのもの（マイクの使用状況と拡張機能の通知からの判定、開始・終了の確定）は kiroscribe-core のテストにある。

use std::time::Duration;

use kiroscribe_core::debug_log::ConfirmWithdrawReason;
use kiroscribe_core::meeting_record::{replay, MeetingRecorder};
use kiroscribe_core::meetings::{
    CaptureSignal, CaptureSnap, MeetingApp, MeetingEvent, MeetingTracker, MicUser, Observation,
    CAPTURE_ONLY_END_GRACE_MS, DEFAULT_END_GRACE_MS,
};
use kiroscribe_core::slack_log::{
    SlackFallbackReason, SlackLogLocation, SlackProcess, SlackUpdate, SlackWatcher,
};
use serde_json::{json, Value};
use tauri::Manager;

use super::super::fixture::{wait_until, Harness};

fn popup_kinds(h: &Harness) -> Vec<Value> {
    h.events("meeting-popup")
        .iter()
        .map(|popup| popup["kind"].clone())
        .collect()
}

fn note_ids(h: &Harness) -> Vec<String> {
    h.ok("list_notes", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["id"].as_str().unwrap().to_string())
        .collect()
}

/// 会議が始まるとノートを作って録音し、終わると止める。
// [MTG-011][MTG-016]
#[test]
fn a_meeting_is_recorded_into_a_new_note_and_stopped_when_it_ends() {
    let h = Harness::new();
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));

    // ノート: 「<会議の名前> <月>/<日> <時>:<分>」。画面には note-created で知らせる（一覧にすぐ加わる）
    let created = h.events("note-created");
    assert_eq!(created.len(), 1);
    let title = created[0]["title"].as_str().unwrap().to_string();
    let (name, date) = title.split_once(' ').unwrap();
    assert_eq!(name, "Zoom");
    let (day, time) = date.split_once(' ').unwrap();
    assert!(
        day.split('/').count() == 2 && day.split('/').all(|part| part.parse::<u8>().is_ok()),
        "{title}"
    );
    assert!(
        time.len() == 5
            && time
                .split(':')
                .all(|part| part.len() == 2 && part.parse::<u8>().is_ok()),
        "{title}"
    );
    let note_id = created[0]["id"].as_str().unwrap().to_string();
    assert_eq!(note_ids(&h), std::slice::from_ref(&note_id));

    // 録音と文字起こしが始まり、ポップアップで知らせる
    let status = h.ok("get_recording_status", json!({}));
    assert_eq!(
        (&status["state"], &status["noteId"]),
        (&json!("recording"), &json!(note_id))
    );
    assert_eq!(
        h.popup(),
        json!({ "kind": "recording", "app": "Zoom", "noteId": note_id, "title": title })
    );
    wait_until("会議の文字起こし", || {
        (!h.segments(&note_id).is_empty()).then_some(())
    });

    // 別のアプリの会議の終了では止めない
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));
    assert_eq!(h.recording_state(), "recording");

    // 会議の終了: 「仕上げ中」を知らせて止め、残りの文字起こしが終わったら「停止」を知らせる
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        popup_kinds(&h),
        [json!("recording"), json!("finishing"), json!("stopped")]
    );
    assert_eq!(
        h.popup(),
        json!({ "kind": "stopped", "app": "Zoom", "noteId": note_id, "title": title })
    );
    let states: Vec<Value> = h
        .events("recording-status")
        .iter()
        .map(|status| status["state"].clone())
        .collect();
    assert_eq!(
        states,
        [json!("recording"), json!("finishing"), json!("idle")]
    );
}

/// 自動検出がオフなら、会議を検出しても何もしない。会議の検出のために、外部とは通信しない。
// [MTG-012][MTG-018]
#[test]
fn nothing_happens_while_automatic_recording_is_off() {
    let h = Harness::new();
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert!(note_ids(&h).is_empty(), "ノートを作っている");
    assert_eq!(h.popup(), Value::Null);
    assert!(h.events("note-created").is_empty() && h.events("meeting-popup").is_empty());
    assert_eq!(h.recording_state(), "idle");
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(
        h.request_count(),
        0,
        "会議の検出のために、外部と通信している"
    );

    // 会議の途中でオフにしても、自動で始めて続いている録音は、会議の終了で止まる
    h.save_settings(|settings| settings.auto_record_meetings = true);
    h.submit_meeting(MeetingEvent::started(MeetingApp::Discord));
    wait_until("会議の録音の開始", || {
        (h.popup()["kind"] == "recording").then_some(())
    });
    assert_eq!(h.recording_state(), "recording");
    h.save_settings(|settings| settings.auto_record_meetings = false);
    assert_eq!(
        h.recording_state(),
        "recording",
        "オフにしただけでは止めない"
    );
    h.submit_meeting(MeetingEvent::Ended(MeetingApp::Discord));
    wait_until("会議の録音の停止", || {
        (h.popup()["kind"] == "stopped").then_some(())
    });
    assert_eq!(h.recording_state(), "idle");
}

/// すでに録音中・一時停止中のときは、会議の開始を検出しても何もしない。手動の録音は、会議が終わっても止めない。
/// 録音を止めたあとの仕上げ中に始まった会議は、仕上げが終わってから自動で録音を始める。
// [MTG-013][MTG-017]
#[test]
fn a_recording_in_progress_is_left_alone() {
    let h = Harness::new();
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));

    h.meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    assert_eq!(
        note_ids(&h),
        std::slice::from_ref(&manual),
        "会議のノートを作っている"
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(
        h.ok("get_recording_status", json!({}))["noteId"],
        manual.as_str()
    );

    // 手動の録音は、会議が終わっても続く
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup(), Value::Null);

    // 一時停止中に始まった会議も、何もせずそのままにする
    h.ok("pause_recording", json!({}));
    assert_eq!(h.recording_state(), "paused");
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert_eq!(
        note_ids(&h),
        std::slice::from_ref(&manual),
        "一時停止中に会議のノートを作っている"
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.recording_state(), "paused");
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    h.ok("resume_recording", json!({}));
    assert_eq!(h.recording_state(), "recording");

    // 停止後の仕上げ中に始まった会議は、仕上げが終わってから自動で録音を始める
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    wait_until("文字起こし中の発話", || {
        (!h.transcriptions().is_empty()).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });
    h.meeting(MeetingEvent::started(MeetingApp::Teams));
    assert_eq!(
        note_ids(&h),
        std::slice::from_ref(&manual),
        "仕上げが終わる前に次の録音を始めている"
    );
    assert_eq!(h.popup(), Value::Null);
    stopping.join().unwrap().unwrap();
    let teams_note = wait_until("仕上げ完了後の Teams のノート", || {
        note_ids(&h).into_iter().find(|id| *id != manual)
    });
    wait_until("仕上げ完了後の Teams の録音", || {
        let status = h.ok("get_recording_status", json!({}));
        (status["state"] == "recording" && status["noteId"] == teams_note.as_str()).then_some(())
    });
    flush_meeting_queue(&h);
    assert_eq!(note_ids(&h).len(), 2, "仕上げ後に増えたノートは 1 件だけ");
    assert!(
        h.debug_log_events("meeting.auto_record.deferred")
            .iter()
            .any(|line| line["v"] == 2 && line["fields"]["app"] == "teams"),
        "仕上げ中の Teams の保留がログに書かれていない"
    );
    let popup = wait_until("Teams の録音ポップアップ", || {
        let popup = h.popup();
        (popup["kind"] == "recording").then_some(popup)
    });
    assert_eq!(popup["app"], "Teams");
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));
    assert_eq!(h.recording_state(), "idle");

    // 自動で始めた録音を利用者が先に止めていたら、会議が終わっても何もしない
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "recording");
    h.ok("stop_recording", json!({}));
    let manual_again = h.note("会議のあとの手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual_again }));
    h.clear_events();
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(
        h.ok("get_recording_status", json!({}))["noteId"],
        manual_again.as_str(),
        "手動の録音を止めている"
    );
    assert!(
        h.events("meeting-popup").is_empty(),
        "会議の終了を知らせている"
    );
}

/// OpenAI の API キーがなければ、ノートを作らずに、ポップアップで知らせる。
// [MTG-014]
#[test]
fn a_meeting_without_an_openai_key_is_reported_instead_of_recorded() {
    let h = Harness::without_keys();
    h.meeting(MeetingEvent::started(MeetingApp::Teams));
    assert_eq!(
        h.popup(),
        json!({
            "kind": "error",
            "app": "Teams",
            "message": "OpenAI の API キーが設定されていないため、自動で録音できませんでした",
        })
    );
    assert!(
        note_ids(&h).is_empty(),
        "録音できないのにノートを作っている"
    );
    assert!(h.events("note-created").is_empty());
    assert_eq!(h.recording_state(), "idle");
}

/// 自動で始めた録音が API キーの誤りで止まったら、ポップアップでも理由を知らせる（ウィンドウを閉じていても分かるように）。
// [TRN-014][POP-006]
#[test]
fn a_rejected_api_key_during_a_meeting_is_reported_in_the_popup() {
    let h = Harness::new();
    *h.fixture.api.transcription_status.lock().unwrap() = Some(401);
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert_eq!(h.popup()["kind"], "recording");
    let popup = wait_until("ポップアップでの知らせ", || {
        Some(h.popup()).filter(|popup| popup["kind"] == "error")
    });
    assert_eq!(popup["app"], "Google Meet");
    let message = popup["message"].as_str().unwrap();
    assert!(
        message.starts_with("文字起こしを停止しました。API キーを確認してください（"),
        "{message}"
    );
    wait_until("録音の停止", || {
        (h.recording_state() == "idle").then_some(())
    });
    assert_eq!(h.events("recording-error").len(), 1);
    // 会議が終わっても、止まった録音については何も知らせない
    h.clear_events();
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    assert!(h.events("meeting-popup").is_empty());
}

/// 自動で始めた録音をメインウィンドウの「停止」で止めたら、ポップアップも停止の表示に変える。
// [POP-011]
#[test]
fn stopping_from_the_main_window_turns_the_popup_to_stopped() {
    let h = Harness::new();
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    let recording = h.popup();
    assert_eq!(recording["kind"], "recording");
    let note_id = recording["noteId"].as_str().unwrap().to_string();
    // ノートのタイトルを直してから止める（停止の表示には、そのときのタイトルを出す）
    h.ok(
        "update_note",
        json!({ "id": note_id, "patch": { "title": "顧客との打ち合わせ" } }),
    );

    // メインウィンドウの「停止」と同じコマンド
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
    let stopped = json!({ "kind": "stopped", "app": "Zoom", "noteId": note_id, "title": "顧客との打ち合わせ" });
    assert_eq!(
        h.popup(),
        stopped,
        "ポップアップが録音中の表示のまま残っている"
    );
    assert_eq!(popup_kinds(&h), [json!("recording"), json!("stopped")]);

    // そのあと別のノートを手動で録音して止めても、ポップアップは変わらない
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    h.ok("stop_recording", json!({}));
    assert_eq!(h.popup(), stopped);
    assert_eq!(popup_kinds(&h).len(), 2);
    // 会議が終わっても、もう何も知らせない
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(popup_kinds(&h).len(), 2);
}

/// ノートを作ったあとで録音を始められなかったら、理由を知らせて、作った空のノートは消す。
// [MTG-015]
#[test]
fn the_empty_note_is_removed_when_recording_cannot_start() {
    let h = Harness::new();
    let reason = "マイクが見つかりません。接続と Windows のプライバシー設定（マイクへのアクセス）を確認してください";
    std::fs::write(h.fixture.file("mic-error.txt"), reason).unwrap();
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));

    let popup = h.popup();
    assert_eq!(
        (&popup["kind"], &popup["app"]),
        (&json!("error"), &json!("Zoom"))
    );
    assert!(
        popup["message"].as_str().unwrap().contains(reason),
        "{popup}"
    );
    assert!(
        note_ids(&h).is_empty(),
        "録音できなかった会議の、空のノートが残っている"
    );
    assert!(
        h.events("note-created").is_empty(),
        "消すノートを、画面の一覧に加えている"
    );
    assert_eq!(h.recording_state(), "idle");

    let deleted = h.events("note-deleted");
    assert_eq!(deleted.len(), 1);
    assert!(!deleted[0].as_str().unwrap().is_empty());

    // マイクが使えるようになれば、次の会議は録音できる
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(note_ids(&h).len(), 1);
    assert_eq!(h.events("note-created").len(), 1);
    assert_eq!(h.events("note-deleted"), deleted);
}

/// 自動検出をオンにした時点で会議中なら、その会議の録音を始める。利用者が録音を止めたあとは、勝手に始め直さない。
// [MTG-019][MTG-076]
#[test]
fn turning_automatic_recording_on_during_a_meeting_starts_recording() {
    let h = Harness::new();
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert_eq!(h.recording_state(), "idle");

    // 会議の途中でオンにする → その会議の録音が始まる
    h.save_settings(|settings| settings.auto_record_meetings = true);
    wait_until("会議の録音の開始", || {
        (h.recording_state() == "recording").then_some(())
    });
    let popup = wait_until("ポップアップでの知らせ", || {
        Some(h.popup()).filter(|popup| popup["kind"] == "recording")
    });
    assert_eq!(popup["app"], "Google Meet");
    assert_eq!(note_ids(&h).len(), 1);
    assert!(h.events("note-created")[0]["title"]
        .as_str()
        .unwrap()
        .starts_with("Google Meet "));

    // 自動で始めた録音を利用者が止めたあとは、同じ会議が続いていても、設定を保存し直しても、始め直さない
    h.ok("stop_recording", json!({}));
    h.save_settings(|settings| settings.my_name = "田中".into());
    flush_meeting_queue(&h);
    assert_eq!(
        h.recording_state(),
        "idle",
        "止めた録音を、勝手に始め直している"
    );
    assert_eq!(note_ids(&h).len(), 1);

    // 手動の録音を止めたあとも、続いている会議を勝手に録音し始めない
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    h.ok("stop_recording", json!({}));
    flush_meeting_queue(&h);
    assert_eq!(
        h.recording_state(),
        "idle",
        "手動の録音を止めた直後に、会議の録音を始めている"
    );
    assert_eq!(note_ids(&h).len(), 2);

    // オフにしてオンにし直すと（利用者が、いまの会議を録音したいと示した）、録音を始める
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    wait_until("会議の録音の開始", || {
        (h.recording_state() == "recording").then_some(())
    });
    assert_eq!(note_ids(&h).len(), 3);
    h.ok("stop_recording", json!({}));

    // 会議が終わったあとでオンにしても、何も始めない
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h).len(), 3);
}

/// 会議が終わってすぐ別のアプリの会議が始まったら、前の録音を止めて、新しいノートで録音を始める。
/// 前の録音の仕上げ（残りの文字起こし）に時間がかかっていても、次の会議の録音を取りこぼさない。
// [MTG-069]
#[test]
fn a_meeting_in_another_app_is_recorded_into_a_new_note() {
    let h = Harness::new();
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    let first = note_ids(&h)[0].clone();
    wait_until("最初の会議の文字起こし", || {
        (!h.segments(&first).is_empty()).then_some(())
    });

    // 会議の検出は、前の会議の終了と、次の会議の開始を、続けて知らせる。前の録音の仕上げには時間がかかる
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    h.submit_meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    h.submit_meeting(MeetingEvent::started(MeetingApp::Zoom));

    let second = wait_until("次の会議のノート", || {
        note_ids(&h).into_iter().find(|id| *id != first)
    });
    wait_until("次の会議の録音", || {
        let status = h.ok("get_recording_status", json!({}));
        (status["state"] == "recording" && status["noteId"] == second.as_str()).then_some(())
    });
    assert_eq!(
        note_ids(&h),
        [second.clone(), first.clone()],
        "会議ごとに、別のノートに分ける"
    );
    let titles: Vec<String> = h
        .events("note-created")
        .iter()
        .map(|note| {
            note["title"]
                .as_str()
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(titles, ["Google", "Zoom"]);
    // 前の録音は、仕上げまで終わっている（順に処理している）
    assert_eq!(
        popup_kinds(&h),
        [
            json!("recording"),
            json!("finishing"),
            json!("stopped"),
            json!("recording")
        ]
    );
    assert_eq!(h.popup()["app"], "Zoom");
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

    // 新しい会議の発話は、新しいノートにだけ入る
    let known = h.segments(&first).len();
    wait_until("次の会議の文字起こし", || {
        (!h.segments(&second).is_empty()).then_some(())
    });
    assert_eq!(
        h.segments(&first).len(),
        known,
        "次の会議の発話が、前の会議のノートに入っている"
    );
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "idle");
}

/// 差し替えたフォルダの Slack のログを読む。`mic` は、Slack がマイクを使っているか。
fn poll_slack(slack: &mut SlackWatcher, now: i64, mic: bool) -> SlackUpdate {
    slack.poll_with_processes(now, mic, &[SlackProcess::simulated(-60_000)], mic)
}

/// Slack の判定方法が切り替わった回だけ、切り替えと理由をデバッグ用のログに書く。
// [MTG-129][LOG-049][LOG-050]
#[test]
fn slack_judgement_switches_are_logged_with_their_reason() {
    let h = Harness::new();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("webapp-console.log");
    let mut slack = SlackWatcher::override_dir(dir.path());
    let mut step = |now: i64| {
        let update = poll_slack(&mut slack, now, false);
        crate::meeting_watch::record_slack_update(h.app.handle(), &update);
        h.debug_log_events("meeting.slack.switched")
            .into_iter()
            .map(|line| line["fields"].clone())
            .collect::<Vec<_>>()
    };
    let to_microphone = json!({ "mode": "microphone", "reason": "notFound" });
    assert_eq!(step(0), [to_microphone.clone()]);
    assert_eq!(
        step(2_000),
        [to_microphone.clone()],
        "同じ判定の回に書いている"
    );

    // ログが見つかった回は、理由を付けずに戻ったことだけを書く
    std::fs::write(&log, "info: ready\n").unwrap();
    let switches = step(60_000);
    assert_eq!(switches.len(), 2);
    assert_eq!(switches[0], to_microphone);
    assert_eq!(switches[1]["mode"], "log");
    assert!(switches[1].get("reason").is_none_or(Value::is_null));
    assert_eq!(step(62_000).len(), 2, "同じ判定の回に書いている");

    // 場所の変更は、切り替えの後に書く
    let mut update = poll_slack(&mut slack, 64_000, false);
    update.switched_to_microphone = Some(SlackFallbackReason::MicWhileIdle);
    update.switched_log_location = Some(SlackLogLocation::Store);
    crate::meeting_watch::record_slack_update(h.app.handle(), &update);
    let lines = h.debug_log_text();
    let last: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| {
            line["event"]
                .as_str()
                .unwrap()
                .starts_with("meeting.slack.")
        })
        .skip(2)
        .map(|line| json!([line["event"], line["fields"]]))
        .collect();
    assert_eq!(
        last,
        [
            json!(["meeting.slack.switched", { "mode": "microphone", "reason": "micWhileIdle" }]),
            json!(["meeting.slack.log_switched", { "location": "store" }]),
        ]
    );
}

/// Slack のログに新しい参加の記録が無いままマイクを使っている間も、手動ではすぐに録音を始められる。
// [MTG-308][MTG-307]
#[test]
fn a_manual_recording_starts_at_once_while_slack_only_uses_the_microphone() {
    let h = Harness::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("webapp-console.log"), "info: ready\n").unwrap();
    let mut slack = SlackWatcher::override_dir(dir.path());
    let mut tracker = MeetingTracker::default();
    let mut poll = |now: i64| {
        let observation = Observation {
            slack: Some(poll_slack(&mut slack, now, true).view),
            mic_users: vec![MicUser {
                id: "slack.exe".into(),
                in_use: true,
            }],
            ..Observation::default()
        };
        observe_meeting(&h, &mut tracker, &observation, now)
    };
    for now in (0..=30_000).step_by(2_000) {
        assert_eq!(poll(now), None, "{now}");
    }
    assert!(note_ids(&h).is_empty() && h.recording_state() == "idle");

    let note = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": note }));
    assert_eq!(h.recording_state(), "recording");

    // 60 秒後にマイクでの判定に切り替わり、4 秒後に会議の開始が確定しても、手動の録音を続ける
    let started: Vec<_> = (32_000..=66_000)
        .step_by(2_000)
        .filter_map(|now| poll(now).map(|event| (now, event)))
        .collect();
    assert_eq!(
        started,
        [(64_000, MeetingEvent::started(MeetingApp::SlackHuddle))]
    );
    h.meeting(started[0].1);
    let status = h.ok("get_recording_status", json!({}));
    assert_eq!(
        (&status["state"], &status["noteId"]),
        (&json!("recording"), &json!(note))
    );
    assert_eq!(note_ids(&h), [note]);
}

fn discord_capture_observation(state: &str) -> Observation {
    Observation {
        mic_users: vec![MicUser {
            id: "discord.exe".into(),
            in_use: false,
        }],
        capture: Some(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![CaptureSnap {
                name: "discord.exe".into(),
                state: state.into(),
            }],
        }),
        ..Observation::default()
    }
}

fn discord_mic_observation() -> Observation {
    Observation {
        mic_users: vec![MicUser {
            id: "discord.exe".into(),
            in_use: true,
        }],
        capture: Some(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![CaptureSnap {
                name: "discord.exe".into(),
                state: "active".into(),
            }],
        }),
        ..Observation::default()
    }
}

fn observe_meeting(
    h: &Harness,
    tracker: &mut MeetingTracker,
    observation: &Observation,
    now: i64,
) -> Option<MeetingEvent> {
    crate::meeting_watch::sync_recording_grace(h.app.handle(), tracker);
    let event = tracker.observe(observation, None, now);
    let shown = tracker.judged(observation);
    crate::meeting_watch::sync_capture_sessions(
        h.app.handle(),
        shown.as_ref(),
        None,
        now,
        tracker.end_grace_ms,
    );
    event
}

/// 録音セッションだけを根拠にした Discord の一連の流れ:
/// 参加 → 確認 → 録音開始、5 分未満のミュート → 録音が続く、退出 → 5 分後に録音停止。
// [MTG-008][MTG-011][MTG-072][MTG-136][MTG-137][MTG-016][POP-025][POP-028]
#[test]
fn capture_only_discord_confirms_continues_through_short_mute_and_stops_after_five_minutes() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");

    // 通話の外（Inactive）では何も起きない
    assert_eq!(observe_meeting(&h, &mut tracker, &inactive, 0), None);
    assert_eq!(h.popup(), Value::Null);
    assert!(note_ids(&h).is_empty());

    // 参加: 4 秒続けて Active になると開始が確定するが、録音は始めず確認のポップアップだけ出す
    assert_eq!(observe_meeting(&h, &mut tracker, &active, 10_000), None);
    let started =
        observe_meeting(&h, &mut tracker, &active, 14_000).expect("4 秒後に開始が確定する");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting(started);

    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    assert_eq!(confirm["app"], "Discord");
    let request_id = confirm["requestId"].as_u64().unwrap();
    assert_eq!(
        h.recording_state(),
        "idle",
        "確認に答える前に録音を始めている"
    );
    assert!(
        note_ids(&h).is_empty(),
        "確認に答える前にノートを作っている"
    );
    assert!(h.events("note-created").is_empty());

    // 確認で「録音する」を選ぶと、ノートを作って録音と文字起こしを始める
    assert_eq!(
        h.ok(
            "answer_meeting_confirm",
            json!({ "requestId": request_id, "record": true })
        ),
        Value::Null
    );
    assert_eq!(note_ids(&h).len(), 1);
    let note_id = note_ids(&h)[0].clone();
    assert!(h.events("note-created")[0]["title"]
        .as_str()
        .unwrap()
        .starts_with("Discord "));
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(h.popup()["noteId"], note_id.as_str());
    assert_eq!(
        h.popup()["captureOnly"],
        true,
        "録音セッションだけの会議の録音中は案内フラグを付ける"
    );
    wait_until("Discord の文字起こし", || {
        (!h.segments(&note_id).is_empty()).then_some(())
    });

    // 同じ確認への重複した答えは、新しいノートを作らない
    assert_eq!(
        h.ok(
            "answer_meeting_confirm",
            json!({ "requestId": request_id, "record": true })
        ),
        Value::Null
    );
    assert_eq!(note_ids(&h).len(), 1);

    // ミュート（5 分未満: 4 分 58 秒間 Inactive）→ 録音中は 20 秒を過ぎても録音が続く
    assert_eq!(observe_meeting(&h, &mut tracker, &active, 20_000), None);
    assert_eq!(
        observe_meeting(&h, &mut tracker, &inactive, 20_000 + DEFAULT_END_GRACE_MS),
        None
    );
    assert_eq!(
        observe_meeting(
            &h,
            &mut tracker,
            &inactive,
            20_000 + CAPTURE_ONLY_END_GRACE_MS - 2_000
        ),
        None
    );
    assert_eq!(
        h.recording_state(),
        "recording",
        "5 分未満のミュートで録音が止まった"
    );

    // ミュート解除で Active に戻る → 引き続き録音中
    let resumed_at = 20_000 + CAPTURE_ONLY_END_GRACE_MS - 1_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, resumed_at), None);
    assert_eq!(h.recording_state(), "recording");

    // 退出: 5 分未満は録音が続き、5 分後に終了が確定して録音が止まる
    assert_eq!(
        observe_meeting(
            &h,
            &mut tracker,
            &inactive,
            resumed_at + DEFAULT_END_GRACE_MS
        ),
        None
    );
    assert_eq!(
        observe_meeting(
            &h,
            &mut tracker,
            &inactive,
            resumed_at + CAPTURE_ONLY_END_GRACE_MS - 2_000
        ),
        None
    );
    assert_eq!(h.recording_state(), "recording");
    let ended = observe_meeting(
        &h,
        &mut tracker,
        &inactive,
        resumed_at + CAPTURE_ONLY_END_GRACE_MS,
    )
    .expect("5 分後に終了が確定する");
    assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended);

    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        popup_kinds(&h),
        [
            json!("confirmStart"),
            json!("recording"),
            json!("finishing"),
            json!("stopped")
        ]
    );
    assert_eq!(h.popup()["noteId"], note_id.as_str());
    assert_eq!(
        h.debug_log_events("recording.stopping").last().unwrap()["fields"]["reason"],
        "meetingEnded"
    );
}

fn start_capture_only_discord_recording(h: &Harness, tracker: &mut MeetingTracker) -> Value {
    let active = discord_capture_observation("active");
    assert_eq!(observe_meeting(h, tracker, &active, 0), None);
    let started = observe_meeting(h, tracker, &active, 4_000).expect("4 秒で検出する");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting(started);

    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    let request_id = confirm["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": request_id, "record": true }),
    );

    let recording = h.popup();
    assert_eq!(recording["kind"], "recording");
    assert_eq!(recording["captureOnly"], true);
    assert_eq!(h.recording_state(), "recording");
    recording
}

/// 別の根拠が加わると、録音中のポップアップから停止案内を外す。
/// 「続ける」で録音中の表示に戻すときは、会議の根拠に合わせて案内を表示する。
// [POP-003][POP-017]
#[test]
fn recording_popup_follows_capture_only_evidence_after_keeping_recording() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let mut recording = start_capture_only_discord_recording(&h, &mut tracker);
    let note_id = recording["noteId"].as_str().unwrap().to_string();

    let check_at = kiroscribe_core::time::now_ms() + 61 * 60_000;
    h.check_at(check_at);
    h.answer(&note_id, true);
    assert_eq!(h.popup(), recording);

    let cleared = observe_meeting(&h, &mut tracker, &discord_mic_observation(), 6_000)
        .expect("マイクの使用記録を検出する");
    assert_eq!(
        cleared,
        MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)
    );
    h.meeting(cleared);

    recording.as_object_mut().unwrap().remove("captureOnly");
    assert_eq!(h.popup(), recording);
    assert_eq!(h.events("meeting-popup").last(), Some(&recording));

    h.check_at(check_at + 30 * 60_000);
    h.answer(&note_id, true);
    assert_eq!(h.popup(), recording);
    assert_eq!(h.recording_state(), "recording");
}

/// 録音中のポップアップを閉じたら、別の根拠が加わっても出し直さない。
// [POP-003][POP-011]
#[test]
fn microphone_evidence_does_not_reopen_a_closed_recording_popup() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    start_capture_only_discord_recording(&h, &mut tracker);
    h.close_recording_popup();
    let popup_label = crate::background::POPUP_LABEL;
    assert!(h.app.get_webview_window(popup_label).is_none());
    h.clear_events();

    let cleared = observe_meeting(&h, &mut tracker, &discord_mic_observation(), 6_000)
        .expect("マイクの使用記録を検出する");
    assert_eq!(
        cleared,
        MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)
    );
    h.meeting(cleared);

    assert!(h.app.get_webview_window(popup_label).is_none());
    assert!(h.events("meeting-popup").is_empty());
    assert_eq!(h.recording_state(), "recording");
}

/// 通話の外の入力の確認（マイクテスト）で 4 秒以上 Active になっても、確認が出るだけで答えなければ録音しない。
/// 録音していないあいだの猶予は 20 秒であり、終了時に確認を取り下げてログに書く。
/// その後に遅れて答えが届いても録音せず、5 分以内に再び Active になれば新しい会議として確認を出す。
// [MTG-008][MTG-011][MTG-072][MTG-074][MTG-075][MTG-136][MTG-138][MTG-149][POP-024][POP-028][LOG-046]
#[test]
fn unanswered_capture_only_confirmation_never_records_and_withdraws_on_end() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");

    assert_eq!(observe_meeting(&h, &mut tracker, &active, 0), None);
    let started = observe_meeting(&h, &mut tracker, &active, 4_000).expect("4 秒で検出");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting(started);

    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    let request_id = confirm["requestId"].as_u64().unwrap();
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());

    // 入力の確認を止めたあと答えずに待つ: 録音せず、20 秒後に終了して確認を取り下げる
    assert_eq!(observe_meeting(&h, &mut tracker, &active, 8_000), None);
    assert_eq!(
        observe_meeting(
            &h,
            &mut tracker,
            &inactive,
            8_000 + DEFAULT_END_GRACE_MS - 2_000
        ),
        None
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert_eq!(h.request_count(), 0);

    let ended = observe_meeting(&h, &mut tracker, &inactive, 8_000 + DEFAULT_END_GRACE_MS)
        .expect("録音していないあいだは 20 秒で終了する");
    h.meeting(ended);
    assert_eq!(
        h.popup(),
        Value::Null,
        "会議の終了で確認のポップアップを取り下げる"
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == request_id
            && line["fields"]["reason"] == "meetingEnded"));

    // 取り下げたあとに遅れて「録音する」が届いても、録音せず捨てたことをログに書く
    assert_eq!(
        h.ok(
            "answer_meeting_confirm",
            json!({ "requestId": request_id, "record": true })
        ),
        Value::Null
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_ignored")
        .iter()
        .any(|line| line["fields"]["requestId"] == request_id
            && line["fields"]["reason"] == "staleRequest"));

    // 5 分以内に再び Active になれば、新しい会議として確認を出す
    let rejoined_at = 8_000 + DEFAULT_END_GRACE_MS + 10_000;
    assert_eq!(
        observe_meeting(&h, &mut tracker, &active, rejoined_at),
        None
    );
    let restarted = observe_meeting(&h, &mut tracker, &active, rejoined_at + 4_000)
        .expect("再び Active になれば新しい会議として検出する");
    h.meeting(restarted);
    assert_eq!(h.popup()["kind"], "confirmStart");
    assert_ne!(h.popup()["requestId"].as_u64().unwrap(), request_id);
}

/// 録音していない capture_only の会議は、拒否・×・OS によるウィンドウ閉鎖・取り下げ（自動検出オフ・手動録音・開始失敗）・
/// 手動停止のいずれの経路でも 20 秒で終わり、5 分以内に始まった次の通話を取り込まずに確認を出す。
/// 断ったあとに 20 秒たってから ConsentStore の根拠がある会議が始まれば自動で録音する。
// [MTG-008][MTG-011][MTG-072][MTG-074][MTG-075][MTG-076][MTG-077][MTG-138][POP-027][POP-028][LOG-046]
#[test]
fn unrecorded_capture_only_meeting_ends_after_twenty_seconds_and_confirms_next_call() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");
    let with_mic = discord_mic_observation();
    let mut t = 0_i64;

    let start_capture_only = |tracker: &mut MeetingTracker, t: &mut i64| -> u64 {
        assert_eq!(observe_meeting(&h, tracker, &active, *t), None);
        *t += 4_000;
        let started = observe_meeting(&h, tracker, &active, *t).expect("4 秒後に開始が確定する");
        assert_eq!(
            started,
            MeetingEvent::started_capture_only(MeetingApp::Discord)
        );
        h.meeting(started);
        let popup = h.popup();
        assert_eq!(popup["kind"], "confirmStart");
        popup["requestId"].as_u64().unwrap()
    };
    let end_in_twenty_seconds = |tracker: &mut MeetingTracker, t: &mut i64| {
        *t += DEFAULT_END_GRACE_MS - 2_000;
        assert_eq!(observe_meeting(&h, tracker, &inactive, *t), None);
        *t += 2_000;
        let ended = observe_meeting(&h, tracker, &inactive, *t).expect("20 秒後に終了が確定する");
        assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
        h.meeting(ended);
        *t += 10_000;
    };
    let rejoin_within_grace = |tracker: &mut MeetingTracker, t: &mut i64| {
        let notes_before = note_ids(&h).len();
        *t += 2_000;
        assert_eq!(observe_meeting(&h, tracker, &inactive, *t), None);
        *t += DEFAULT_END_GRACE_MS - 4_000;
        assert_eq!(observe_meeting(&h, tracker, &inactive, *t), None);
        *t += 1_000;
        assert_eq!(
            observe_meeting(&h, tracker, &active, *t),
            None,
            "終了の猶予（20 秒）のうちに再び Active になっても新しい会議の開始を出さない"
        );
        *t += 4_000;
        assert_eq!(
            observe_meeting(&h, tracker, &active, *t),
            None,
            "開始の確定時間がたっても同じ会議の続きとして開始を出さない"
        );
        assert_eq!(h.popup(), Value::Null);
        assert_eq!(h.recording_state(), "idle");
        assert_eq!(note_ids(&h).len(), notes_before);
    };

    // 1. 「録音しない」で拒否 → 20 秒未満の非 Active 後に Active へ戻っても再確認しない → 20 秒で終了 → 5 分以内に通話に入ると再び確認が出て録音できる
    let declined_id = start_capture_only(&mut tracker, &mut t);
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );
    assert_eq!(h.popup(), Value::Null);
    rejoin_within_grace(&mut tracker, &mut t);
    end_in_twenty_seconds(&mut tracker, &mut t);

    let accepted_id = start_capture_only(&mut tracker, &mut t);
    assert_ne!(accepted_id, declined_id);
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": accepted_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "recording");

    // 2. 録音を手動で止めたあと: 同じ通話が続く間は再確認せず、抜けて 20 秒で終了する
    h.ok("stop_recording", json!({}));
    assert_eq!(h.recording_state(), "idle");
    t += 4_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    assert_eq!(h.popup()["kind"], "stopped");
    end_in_twenty_seconds(&mut tracker, &mut t);
    h.ok("close_popup", json!({}));

    // 3. ×（close_popup）で閉じる → 20 秒未満の非 Active 後に Active へ戻っても再確認しない → 20 秒で終了 → 5 分以内に再び確認が出る
    let closed_id = start_capture_only(&mut tracker, &mut t);
    h.ok("close_popup", json!({}));
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == closed_id
            && line["fields"]["reason"] == "popupClosed"));
    rejoin_within_grace(&mut tracker, &mut t);
    end_in_twenty_seconds(&mut tracker, &mut t);

    // 4. OS 側からポップアップが閉じられた場合 → 20 秒で終了 → 5 分以内に再び確認が出る
    let os_closed_id = start_capture_only(&mut tracker, &mut t);
    crate::meeting_watch::cancel_pending_confirm(
        h.app.handle(),
        ConfirmWithdrawReason::WindowClosed,
    );
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == os_closed_id
            && line["fields"]["reason"] == "windowClosed"));
    end_in_twenty_seconds(&mut tracker, &mut t);

    // 5. 自動検出オフで取り下げ → 20 秒で終了 → オンに戻しても誤った確認は出ず、次の通話で確認が出る
    let disabled_id = start_capture_only(&mut tracker, &mut t);
    h.save_settings(|settings| settings.auto_record_meetings = false);
    wait_until("オフで確認を取り下げる", || {
        (h.popup() == Value::Null).then_some(())
    });
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == disabled_id
            && line["fields"]["reason"] == "autoRecordOff"));
    end_in_twenty_seconds(&mut tracker, &mut t);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    // 設定変更を処理したあとも、取り下げた確認への答えは効かない。
    // 答えは処理キューを通るため、この呼び出しは直前の設定の変更の処理が終わるのを待つ役目もある。
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": disabled_id, "record": true }),
    );
    assert_eq!(
        h.popup(),
        Value::Null,
        "終了済みの会議に確認を出し直している"
    );

    // 6. 手動録音開始で取り下げ → 手動録音中でも 20 秒で終了し、手動録音は止めない
    let manual_id = start_capture_only(&mut tracker, &mut t);
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == manual_id
            && line["fields"]["reason"] == "manualRecordingStarted"));
    end_in_twenty_seconds(&mut tracker, &mut t);
    assert_eq!(
        h.ok("get_recording_status", json!({}))["noteId"],
        manual.as_str()
    );
    h.ok("stop_recording", json!({}));

    // 7. 「録音する」の開始失敗 → 20 秒で終了 → 復旧後の次の通話で確認が出る
    let failed_id = start_capture_only(&mut tracker, &mut t);
    let reason = "マイクが見つかりません";
    std::fs::write(h.fixture.file("mic-error.txt"), reason).unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": failed_id, "record": true }),
    );
    assert_eq!(h.popup()["kind"], "error");
    assert_eq!(h.recording_state(), "idle");
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    end_in_twenty_seconds(&mut tracker, &mut t);

    // 8. 断ったあとに 20 秒たってから ConsentStore の根拠がある会議が始まれば自動で録音し、20 秒で終わる
    let before_mic_id = start_capture_only(&mut tracker, &mut t);
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": before_mic_id, "record": false }),
    );
    end_in_twenty_seconds(&mut tracker, &mut t);

    assert_eq!(observe_meeting(&h, &mut tracker, &with_mic, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &with_mic, t).expect("4 秒後に開始が確定する");
    assert_eq!(started, MeetingEvent::started(MeetingApp::Discord));
    h.meeting(started);
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(h.recording_state(), "recording");
    end_in_twenty_seconds(&mut tracker, &mut t);
    assert_eq!(h.recording_state(), "idle");
}

/// 録音前の確認で「録音しない」や × を選んだとき、設定をオフにしたときは、
/// 録音せず確認を片づける。自動検出をオフからオンにしたときも、録音セッションだけの会議なら確認を出す。
// [MTG-011][MTG-019][MTG-072][MTG-074][MTG-075][MTG-076][POP-027][POP-028][LOG-044][LOG-046][LOG-047]
#[test]
fn capture_only_confirmation_handles_decline_close_and_toggle() {
    let h = Harness::new();

    // 「録音しない」: 録音せず、ポップアップを閉じ、理由をログに書く
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let declined_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert!(h
        .debug_log_events("meeting.started")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["app"] == "discord"
            && line["fields"]["captureOnly"] == true));
    assert!(h
        .debug_log_events("meeting.auto_record.confirming")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["app"] == "discord"
            && line["fields"]["requestId"] == declined_id));
    assert!(h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["reason"] == "userDeclined"
            && line["fields"].get("detail").is_none()));
    // 同じ会議が続いている間に別の設定を保存しても、確認は出し直さない
    h.save_settings(|settings| settings.my_name = "佐藤".into());
    flush_meeting_queue(&h);
    assert_eq!(h.popup(), Value::Null);

    // オフ→オン（設定の保存）で、録音セッションだけの会議中なら自動録音ではなく確認を出す
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    let confirm = wait_until("オフ→オンで確認が出る", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    assert_eq!(confirm["app"], "Discord");
    assert_eq!(h.recording_state(), "idle");
    let closed_id = confirm["requestId"].as_u64().unwrap();
    // ×（close_popup）で閉じると確認を取り下げ、その後の「録音する」は効かない
    h.ok("close_popup", json!({}));
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.enabled")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["currentMeeting"] == "discord"
            && line["fields"]["captureOnly"] == true));
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["requestId"] == closed_id
            && line["fields"]["reason"] == "popupClosed"));
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": closed_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_ignored")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["requestId"] == closed_id
            && line["fields"]["reason"] == "staleRequest"));

    // トレイのメニューでオフ→オンにしたときも同じ確認が出る。さらにオフにすると確認を取り下げる
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    let confirm = wait_until("トレイのオフ→オンで確認が出る", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let disabled_id = confirm["requestId"].as_u64().unwrap();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    wait_until("オフで確認を取り下げる", || {
        (h.popup() == Value::Null).then_some(())
    });
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == disabled_id
            && line["fields"]["reason"] == "autoRecordOff"));
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": disabled_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));
}

/// 会議がないときに自動検出をオンにし、次の会議で出た確認を手動録音の開始で取り下げる。
// [MTG-011][MTG-074][MTG-075][POP-024][POP-028][LOG-044][LOG-046]
#[test]
fn manual_recording_withdraws_confirmation_after_enabling_automatic_recording() {
    let h = Harness::new();
    let manual = h.note("手動の録音", "");
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    // 設定変更と会議の検出を同じ列に入れ、実際のアプリと同じ順序で処理する。
    h.submit_meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let confirm = wait_until("録音前の確認", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let request_id = confirm["requestId"].as_u64().unwrap();
    let enabled = h.debug_log_events("meeting.auto_record.enabled");
    assert_eq!(enabled.len(), 1);
    assert!(
        enabled[0]["fields"]["currentMeeting"].is_null(),
        "オンにした時点では会議が始まっていない"
    );
    assert_eq!(
        h.debug_log_events("meeting.auto_record.confirming").len(),
        1
    );

    h.ok("start_recording", json!({ "noteId": manual }));
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == request_id
            && line["fields"]["reason"] == "manualRecordingStarted"));
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": request_id, "record": true }),
    );
    assert_eq!(
        h.ok("get_recording_status", json!({}))["noteId"],
        manual.as_str()
    );
    assert_eq!(note_ids(&h), std::slice::from_ref(&manual));
    h.ok("stop_recording", json!({}));
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));
}

/// 録音前の確認で「録音する」を選んだあと録音を始められなかったときは、空のノートを消してエラーを知らせる。
/// 確認のあいだに API キーが消えたときもノートを作らずエラーを知らせる。
// [MTG-014][MTG-015][POP-025]
#[test]
fn capture_only_confirmation_cleans_up_on_start_failure_and_missing_key() {
    let h = Harness::new();
    let reason = "マイクが見つかりません。接続と Windows のプライバシー設定（マイクへのアクセス）を確認してください";
    std::fs::write(h.fixture.file("mic-error.txt"), reason).unwrap();

    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": id, "record": true }),
    );
    assert_eq!(h.popup()["kind"], "error");
    assert!(h.popup()["message"].as_str().unwrap().contains(reason));
    assert!(
        note_ids(&h).is_empty(),
        "録音できなかった空のノートが残っている"
    );
    assert!(h.events("note-created").is_empty());
    assert_eq!(h.recording_state(), "idle");
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));

    // 確認を出したあとに API キーを削除して「録音する」を押す
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let id = h.popup()["requestId"].as_u64().unwrap();
    h.ok("set_api_key", json!({ "provider": "openai", "value": "" }));
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": id, "record": true }),
    );
    assert_eq!(
        h.popup(),
        json!({
            "kind": "error",
            "app": "Discord",
            "message": "OpenAI の API キーが設定されていないため、自動で録音できませんでした",
        })
    );
    assert!(note_ids(&h).is_empty());
    assert_eq!(h.recording_state(), "idle");
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));
}

/// 拡張機能が無いブラウザの知らせは、自動検出がオフのときと、録音中と、会議が終わったかの確認を
/// 出している間は出さず、1 回にも数えない。
// [MTG-203]
#[test]
fn extension_notice_waits_while_disabled_recording_or_confirming_the_end() {
    use crate::meeting_watch::extension_notice_allowed;
    use kiroscribe_core::browser_signals::{BrowserView, ExtensionNotices};

    let h = Harness::new();
    let mut notices = ExtensionNotices::default();
    let mut next = || {
        notices.next(&["chrome.exe"], &BrowserView::default(), || {
            extension_notice_allowed(h.app.handle())
        })
    };

    h.save_settings(|settings| settings.auto_record_meetings = false);
    assert!(next().is_none(), "自動検出がオフのときに知らせている");
    h.save_settings(|settings| settings.auto_record_meetings = true);

    let note = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": note }));
    assert!(next().is_none(), "録音中に知らせている");
    h.check_at(kiroscribe_core::time::now_ms() + 61 * 60_000);
    assert_eq!(h.popup()["kind"], "confirmEnd");
    assert!(next().is_none(), "会議が終わったかの確認中に知らせている");
    h.ok("stop_recording", json!({}));

    let notice = next().expect("録音が終わったら知らせる");
    assert_eq!(notice.label, "Chrome");
}

/// 録音前の確認を出しているあいだは、拡張機能が無いブラウザの知らせを抑える。
#[test]
fn confirming_meeting_start_suppresses_extension_notice() {
    let h = Harness::new();
    let background = h.app.state::<crate::background::BackgroundState>();
    assert!(!background.confirming_meeting());
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    assert!(background.confirming_meeting());
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));
    assert!(!background.confirming_meeting());
}

/// 会議の検出の記録は自動検出で録音中の会議アプリ（`recording`）を残し、
/// 確認を断った会議（20 秒で終了）と「録音する」で録音中の会議（5 分の猶予）を製品と同じ判定で再生できる。
// [MTG-137][MTG-138][MTG-167][MTG-171][MTG-174]
#[test]
fn recorded_capture_only_replays_match_declined_and_accepted_behavior() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let mut recorder = MeetingRecorder::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");

    let mut step = |obs: &Observation, now: i64| -> Option<MeetingEvent> {
        let recording_app =
            crate::meeting_watch::sync_recording_grace(h.app.handle(), &mut tracker);
        let event = tracker.observe(obs, None, now);
        let shown = tracker.judged(obs);
        crate::meeting_watch::sync_capture_sessions(
            h.app.handle(),
            shown.as_ref(),
            None,
            now,
            tracker.end_grace_ms,
        );
        recorder.record_parts(now, obs, shown.as_ref(), event, None, recording_app);
        if let Some(ev) = event {
            h.meeting(ev);
        }
        event
    };

    // 1 回目: 確認を断る → 録音しないので 20 秒で終了する
    assert_eq!(step(&active, 0), None);
    assert_eq!(
        step(&active, 4_000),
        Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
    );
    let declined_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );
    assert_eq!(step(&inactive, 6_000), None);
    assert_eq!(
        step(&inactive, 24_000),
        Some(MeetingEvent::Ended(MeetingApp::Discord))
    );

    // 2 回目: 20 秒より後に通話へ入り「録音する」を選ぶ → 4 分のミュートでは終わらず、退出から 5 分後に終了する
    assert_eq!(step(&active, 40_000), None);
    assert_eq!(
        step(&active, 44_000),
        Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
    );
    let accepted_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": accepted_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(step(&active, 46_000), None);
    assert_eq!(step(&inactive, 50_000), None);
    assert_eq!(step(&active, 290_000), None);
    assert_eq!(step(&inactive, 300_000), None);
    assert_eq!(
        step(&inactive, 290_000 + CAPTURE_ONLY_END_GRACE_MS),
        Some(MeetingEvent::Ended(MeetingApp::Discord))
    );
    assert_eq!(h.recording_state(), "idle");

    let record = recorder.export("0.5.8", Some("kiroscribe.exe"));
    let expected = vec![
        "started:discord".to_string(),
        "ended:discord".to_string(),
        "started:discord".to_string(),
        "ended:discord".to_string(),
    ];
    assert_eq!(replay(&record).unwrap(), expected);
    assert_eq!(replay(&record.redacted()).unwrap(), expected);
}

/// 録音セッションだけを根拠に始まった会議へ後から別の根拠が加わったときは、本体の会議の状態にも反映される。
/// 自動検出をオフからオンにしたときは確認を出さずに自動録音し、確認を断った・閉じたあとでは自動で録音を始め直さない。
// [MTG-079][MTG-140][MTG-141][LOG-044]
#[test]
fn adding_non_capture_evidence_updates_current_meeting_and_respects_decline() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let with_mic = discord_mic_observation();
    let inactive = discord_capture_observation("inactive");

    // 1. 自動検出オフで capture_only の会議が始まり、途中で ConsentStore が加わる → オンにすると確認ではなく自動録音になる
    h.save_settings(|settings| settings.auto_record_meetings = false);
    assert_eq!(observe_meeting(&h, &mut tracker, &active, 0), None);
    let started = observe_meeting(&h, &mut tracker, &active, 4_000).expect("4 秒後に開始");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting(started);

    // 別のアプリの CaptureOnlyCleared では進行中の会議の状態を変えない
    h.meeting(MeetingEvent::CaptureOnlyCleared(MeetingApp::Zoom));

    let cleared = observe_meeting(&h, &mut tracker, &with_mic, 6_000)
        .expect("別の根拠が加わったら CaptureOnlyCleared を返す");
    assert_eq!(
        cleared,
        MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)
    );
    assert_eq!(observe_meeting(&h, &mut tracker, &with_mic, 8_000), None);
    h.meeting(cleared);
    assert!(h
        .debug_log_events("meeting.capture_only_cleared")
        .iter()
        .any(|line| line["v"] == 2 && line["fields"]["app"] == "discord"));

    h.save_settings(|settings| settings.auto_record_meetings = true);
    let popup = wait_until("通常の自動録音が始まる", || {
        let popup = h.popup();
        (popup != Value::Null).then_some(popup)
    });
    assert_eq!(
        popup["kind"], "recording",
        "別の根拠が加わった会議で、確認を出している: {popup}"
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(note_ids(&h).len(), 1);
    assert!(h
        .debug_log_events("meeting.auto_record.enabled")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["currentMeeting"] == "discord"
            && line["fields"]["captureOnly"] == false));
    h.ok("stop_recording", json!({}));

    let ended = observe_meeting(&h, &mut tracker, &inactive, 8_000 + DEFAULT_END_GRACE_MS)
        .expect("20 秒後に終了");
    h.meeting(ended);
    h.ok("close_popup", json!({}));

    // 2. 確認を「録音しない」で断ったあとに別の根拠が加わっても、自動録音は始めない。
    //    ただし本体の capture_only は外れており、自動検出をオフ→オンにしたときは通常の自動録音になる。
    let mut t = 40_000_i64;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("4 秒後に開始");
    h.meeting(started);
    let declined_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.recording_state(), "idle");

    t += 2_000;
    let cleared = observe_meeting(&h, &mut tracker, &with_mic, t)
        .expect("断った会議でも別の根拠が加わったら CaptureOnlyCleared を返す");
    assert_eq!(
        cleared,
        MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)
    );
    h.meeting(cleared);
    assert_eq!(
        h.recording_state(),
        "idle",
        "確認を断った会議で勝手に録音を始めた"
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(note_ids(&h).len(), 1);

    // トレイのメニューでオフ→オンにすると、通常の自動録音になる
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    let popup = wait_until(
        "トレイのオフ→オンで自動録音が始まる",
        || {
            let popup = h.popup();
            (popup != Value::Null).then_some(popup)
        },
    );
    assert_eq!(
        popup["kind"], "recording",
        "断った後に根拠が加わった会議で、オンにし直しても確認を出している: {popup}"
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(note_ids(&h).len(), 2);
    h.ok("stop_recording", json!({}));

    t += DEFAULT_END_GRACE_MS;
    let ended = observe_meeting(&h, &mut tracker, &inactive, t).expect("20 秒後に終了");
    h.meeting(ended);
    h.ok("close_popup", json!({}));

    // 3. 確認を ×（close_popup）で閉じたあとに別の根拠が加わっても、自動録音は始めない
    t += 10_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("4 秒後に開始");
    h.meeting(started);
    h.ok("close_popup", json!({}));
    assert_eq!(h.popup(), Value::Null);

    t += 2_000;
    let cleared = observe_meeting(&h, &mut tracker, &with_mic, t).expect("CaptureOnlyCleared");
    h.meeting(cleared);
    assert_eq!(
        h.recording_state(),
        "idle",
        "× で閉じた会議で勝手に録音を始めた"
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(note_ids(&h).len(), 2);

    t += DEFAULT_END_GRACE_MS;
    let ended = observe_meeting(&h, &mut tracker, &inactive, t).expect("20 秒後に終了");
    h.meeting(ended);

    // 4. OS 側でポップアップを閉じたあとに別の根拠が加わっても、自動録音は始めない
    t += 10_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("4 秒後に開始");
    h.meeting(started);
    crate::meeting_watch::cancel_pending_confirm(
        h.app.handle(),
        ConfirmWithdrawReason::WindowClosed,
    );
    assert_eq!(h.popup(), Value::Null);

    t += 2_000;
    let cleared = observe_meeting(&h, &mut tracker, &with_mic, t).expect("CaptureOnlyCleared");
    h.meeting(cleared);
    assert_eq!(
        h.recording_state(),
        "idle",
        "OS 側で閉じた会議で勝手に録音を始めた"
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(note_ids(&h).len(), 2);

    t += DEFAULT_END_GRACE_MS;
    let ended = observe_meeting(&h, &mut tracker, &inactive, t).expect("20 秒後に終了");
    h.meeting(ended);
}

/// 録音していない録音セッションだけの Discord の会議が続いているあいだに Slack ハドルが始まると、
/// 確認を取り下げて Slack ハドルの自動録音を始める。Discord を録音中なら切り替えない。
// [MTG-010][MTG-074][MTG-142][POP-025]
#[test]
fn slack_huddle_preempts_unrecorded_capture_only_discord_but_not_recorded_one() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let discord_active = discord_capture_observation("active");
    let discord_inactive = discord_capture_observation("inactive");
    let slack_with_discord = Observation {
        slack: Some(
            kiroscribe_core::slack_log::SlackView::log_room(
                kiroscribe_core::slack_log::SlackLineKind::Join,
                "[11/28/26, 13:22:33:760]",
                true,
            )
            .with_huddle_state("STARTED"),
        ),
        ..discord_active.clone()
    };

    // 1. Discord の確認に答えていない状態で Slack ハドルが始まる → 確認を取り下げて Slack ハドルを自動録音する
    assert_eq!(observe_meeting(&h, &mut tracker, &discord_active, 0), None);
    let started = observe_meeting(&h, &mut tracker, &discord_active, 4_000).expect("Discord 開始");
    h.meeting(started);
    let confirm_id = h.popup()["requestId"].as_u64().unwrap();
    assert_eq!(h.popup()["kind"], "confirmStart");
    assert_eq!(h.recording_state(), "idle");

    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_with_discord, 10_000),
        None
    );
    let ended = observe_meeting(&h, &mut tracker, &slack_with_discord, 14_000)
        .expect("4 秒で未録音の Discord を終える");
    assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended);
    assert_eq!(h.popup(), Value::Null, "切り替え時に確認を取り下げる");
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == confirm_id
            && line["fields"]["reason"] == "meetingEnded"));

    let slack_started = observe_meeting(&h, &mut tracker, &slack_with_discord, 16_000)
        .expect("次の回に Slack ハドルが始まる");
    assert_eq!(
        slack_started,
        MeetingEvent::started(MeetingApp::SlackHuddle)
    );
    h.meeting(slack_started);
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(h.popup()["app"], "Slack ハドル");

    // Slack ハドル終了で録音停止
    let ended_slack = observe_meeting(
        &h,
        &mut tracker,
        &discord_inactive,
        16_000 + DEFAULT_END_GRACE_MS,
    )
    .expect("Slack ハドル終了");
    assert_eq!(ended_slack, MeetingEvent::Ended(MeetingApp::SlackHuddle));
    h.meeting(ended_slack);
    assert_eq!(h.recording_state(), "idle");
    h.ok("close_popup", json!({}));

    // 2. Discord を「録音する」で録音中のあいだは、Slack ハドルが始まっても Discord の録音を続ける
    let mut t = 100_000_i64;
    assert_eq!(observe_meeting(&h, &mut tracker, &discord_active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &discord_active, t).expect("Discord 開始");
    h.meeting(started);
    let accept_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": accept_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["app"], "Discord");

    for step in [2_000, 4_000, 6_000, 10_000] {
        assert_eq!(
            observe_meeting(&h, &mut tracker, &slack_with_discord, t + step),
            None
        );
    }
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["app"], "Discord");
}

/// 録音前の確認で回答を待っているあいだに、同じ会議へ録音セッション以外の根拠が加わったときは、
/// 確認を取り下げて自動で録音を始め、通話の終了から 20 秒で止める。
/// 遅れた確認への答えは録音に触れず、API キー未設定や録音開始失敗では通常の自動録音と同じくエラーを知らせる。
// [MTG-067][MTG-073][MTG-075][MTG-140][MTG-014][MTG-015][POP-026][POP-028][LOG-046]
#[test]
fn pending_confirmation_upgrades_to_auto_recording_when_non_capture_evidence_arrives() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let with_mic = discord_mic_observation();
    let inactive = discord_capture_observation("inactive");

    // 1. 確認ポップアップ表示中に ConsentStore が加わる → 確認を取り下げて自動録音を開始し、20 秒で止まる
    assert_eq!(observe_meeting(&h, &mut tracker, &active, 0), None);
    let started = observe_meeting(&h, &mut tracker, &active, 4_000).expect("Discord 開始");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting(started);
    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    let request_id = confirm["requestId"].as_u64().unwrap();
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());

    let cleared = observe_meeting(&h, &mut tracker, &with_mic, 6_000)
        .expect("ConsentStore が加わると CaptureOnlyCleared を返す");
    assert_eq!(
        cleared,
        MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)
    );
    h.meeting(cleared);

    assert_eq!(
        h.recording_state(),
        "recording",
        "確認を取り下げて自動で録音を始めていること"
    );
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(h.popup()["app"], "Discord");
    assert_eq!(note_ids(&h).len(), 1);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["requestId"] == request_id
            && line["fields"]["reason"] == "captureOnlyCleared"));

    // 取り下げた確認へ遅れて「録音する」が届いても、二重にノートを作らない
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": request_id, "record": true }),
    );
    assert_eq!(note_ids(&h).len(), 1);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_ignored")
        .iter()
        .any(|line| line["fields"]["requestId"] == request_id
            && line["fields"]["reason"] == "staleRequest"));

    // 終了の猶予は 5 分ではなく 20 秒
    assert_eq!(
        observe_meeting(
            &h,
            &mut tracker,
            &inactive,
            6_000 + DEFAULT_END_GRACE_MS - 2_000
        ),
        None
    );
    let ended = observe_meeting(&h, &mut tracker, &inactive, 6_000 + DEFAULT_END_GRACE_MS)
        .expect("別の根拠が加わった会議は 20 秒で終了する");
    assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(h.popup()["kind"], "stopped");
    h.ok("close_popup", json!({}));

    // 2. 確認中に録音開始が失敗する状態（マイク無し）で別の根拠が加わると、空のノートを消してエラーを知らせる
    let reason = "マイクが見つかりません";
    std::fs::write(h.fixture.file("mic-error.txt"), reason).unwrap();
    let mut t = 60_000_i64;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("開始");
    h.meeting(started);
    assert_eq!(h.popup()["kind"], "confirmStart");
    t += 2_000;
    let cleared = observe_meeting(&h, &mut tracker, &with_mic, t).expect("CaptureOnlyCleared");
    h.meeting(cleared);
    assert_eq!(h.popup()["kind"], "error");
    assert!(h.popup()["message"].as_str().unwrap().contains(reason));
    assert_eq!(
        note_ids(&h).len(),
        1,
        "録音できなかった空のノートを残していないこと"
    );
    assert_eq!(h.recording_state(), "idle");
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    t += DEFAULT_END_GRACE_MS;
    let ended = observe_meeting(&h, &mut tracker, &inactive, t).expect("20 秒で終了");
    h.meeting(ended);

    // 3. 確認中に OpenAI の API キーが消えた状態で別の根拠が加わると、ノートを作らずエラーを知らせる
    t += 10_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("開始");
    h.meeting(started);
    assert_eq!(h.popup()["kind"], "confirmStart");
    h.ok("set_api_key", json!({ "provider": "openai", "value": "" }));
    t += 2_000;
    let cleared = observe_meeting(&h, &mut tracker, &with_mic, t).expect("CaptureOnlyCleared");
    h.meeting(cleared);
    assert_eq!(
        h.popup(),
        json!({
            "kind": "error",
            "app": "Discord",
            "message": "OpenAI の API キーが設定されていないため、自動で録音できませんでした",
        })
    );
    assert_eq!(note_ids(&h).len(), 1);
    assert_eq!(h.recording_state(), "idle");
}

/// 録音していない録音セッションだけの Discord の会議が続いているあいだにブラウザの Google Meet が始まると、
/// 確認を取り下げて Google Meet を自動で録音する。Discord を録音中なら切り替えない。
// [MTG-006][MTG-010][MTG-074][MTG-142][POP-025]
#[test]
fn browser_meeting_preempts_unrecorded_capture_only_discord_but_not_recorded_one() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let discord_active = discord_capture_observation("active");
    let discord_inactive = discord_capture_observation("inactive");
    let meet_with_discord = |at_ms: i64| Observation {
        browser: Some(kiroscribe_core::browser_signals::BrowserView {
            processes: vec![kiroscribe_core::browser_signals::BrowserProcessSnap {
                exe: "zen.exe".into(),
                pid: 42,
                started_at: "2026-11-29T00:00:00.000Z".into(),
                ended: false,
                hello_version: Some("0.5.0".into()),
                tabs: vec![kiroscribe_core::browser_signals::BrowserTabSnap {
                    tab_id: 7,
                    frames: vec![kiroscribe_core::browser_signals::BrowserFrameSnap {
                        frame_id: 0,
                        host: "meet.google.com".into(),
                        mic_count: 1,
                        connection_count: 1,
                        notified_at_ms: at_ms,
                    }],
                }],
            }],
        }),
        at_ms,
        ..discord_active.clone()
    };

    // 1. 確認待ちの Discord のあいだに Google Meet が始まる → 確認を取り下げて Google Meet を自動録音する
    assert_eq!(observe_meeting(&h, &mut tracker, &discord_active, 0), None);
    let started = observe_meeting(&h, &mut tracker, &discord_active, 4_000).expect("Discord 開始");
    h.meeting(started);
    let confirm_id = h.popup()["requestId"].as_u64().unwrap();
    assert_eq!(h.popup()["kind"], "confirmStart");

    assert_eq!(
        observe_meeting(&h, &mut tracker, &meet_with_discord(10_000), 10_000),
        None
    );
    let ended = observe_meeting(&h, &mut tracker, &meet_with_discord(14_000), 14_000)
        .expect("4 秒で未録音の Discord を終える");
    assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended);
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == confirm_id
            && line["fields"]["reason"] == "meetingEnded"));

    let meet_started = observe_meeting(&h, &mut tracker, &meet_with_discord(16_000), 16_000)
        .expect("次の回に Google Meet が始まる");
    assert_eq!(meet_started, MeetingEvent::started(MeetingApp::GoogleMeet));
    h.meeting(meet_started);
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(h.popup()["app"], "Google Meet");

    let meet_ended = observe_meeting(
        &h,
        &mut tracker,
        &discord_inactive,
        16_000 + DEFAULT_END_GRACE_MS,
    )
    .expect("Google Meet 終了");
    assert_eq!(meet_ended, MeetingEvent::Ended(MeetingApp::GoogleMeet));
    h.meeting(meet_ended);
    assert_eq!(h.recording_state(), "idle");
    h.ok("close_popup", json!({}));

    // 2. Discord を「録音する」で録音中のあいだは、Google Meet が始まっても Discord の録音を続ける
    let mut t = 100_000_i64;
    assert_eq!(observe_meeting(&h, &mut tracker, &discord_active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &discord_active, t).expect("Discord 開始");
    h.meeting(started);
    let accept_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": accept_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["app"], "Discord");

    for step in [2_000, 4_000, 6_000, 10_000] {
        assert_eq!(
            observe_meeting(&h, &mut tracker, &meet_with_discord(t + step), t + step),
            None
        );
    }
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["app"], "Discord");
}

fn slack_with_discord_capture(
    kind: kiroscribe_core::slack_log::SlackLineKind,
    state: &str,
) -> Observation {
    let huddle_state = match kind {
        kiroscribe_core::slack_log::SlackLineKind::Join => "STARTED",
        _ => "NOT_STARTED",
    };
    Observation {
        slack: Some(
            kiroscribe_core::slack_log::SlackView::log_room(kind, "[11/28/26, 13:22:33:760]", true)
                .with_huddle_state(huddle_state),
        ),
        ..discord_capture_observation(state)
    }
}

/// 録音セッションだけの Discord で確認を断った・閉じた・録音を止めたあと、
/// Slack ハドルへ切り替わって Slack が終わっても Discord が Active のままなら、確認を出し直さない。
/// 切り替え前の確認が未回答だった場合と、Discord が 20 秒以上 Active でなくなったあとの新しい通話では確認を出す。
// [MTG-010][MTG-070][MTG-078][MTG-142][POP-027][LOG-047]
#[test]
fn declined_closed_or_stopped_capture_only_is_not_reconfirmed_after_preemption() {
    use kiroscribe_core::slack_log::SlackLineKind;

    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let discord_active = discord_capture_observation("active");
    let discord_inactive = discord_capture_observation("inactive");
    let slack_join_discord_active = slack_with_discord_capture(SlackLineKind::Join, "active");
    let slack_leave_discord_active = slack_with_discord_capture(SlackLineKind::Leave, "active");
    let mut t = 0_i64;

    let start_discord = |tracker: &mut MeetingTracker, t: &mut i64| -> u64 {
        assert_eq!(observe_meeting(&h, tracker, &discord_active, *t), None);
        *t += 4_000;
        let started = observe_meeting(&h, tracker, &discord_active, *t).expect("Discord 開始");
        assert_eq!(
            started,
            MeetingEvent::started_capture_only(MeetingApp::Discord)
        );
        h.meeting(started);
        assert_eq!(h.popup()["kind"], "confirmStart");
        h.popup()["requestId"].as_u64().unwrap()
    };
    let run_slack_while_discord_active = |tracker: &mut MeetingTracker, t: &mut i64| {
        *t += 6_000;
        assert_eq!(
            observe_meeting(&h, tracker, &slack_join_discord_active, *t),
            None
        );
        *t += 4_000;
        let ended_discord = observe_meeting(&h, tracker, &slack_join_discord_active, *t)
            .expect("4 秒で未録音の Discord を終える");
        assert_eq!(ended_discord, MeetingEvent::Ended(MeetingApp::Discord));
        h.meeting(ended_discord);

        *t += 2_000;
        let started_slack = observe_meeting(&h, tracker, &slack_join_discord_active, *t)
            .expect("次の回に Slack ハドルが始まる");
        assert_eq!(
            started_slack,
            MeetingEvent::started(MeetingApp::SlackHuddle)
        );
        h.meeting(started_slack);
        assert_eq!(h.recording_state(), "recording");
        assert_eq!(h.popup()["app"], "Slack ハドル");

        *t += 10_000;
        assert_eq!(
            observe_meeting(&h, tracker, &slack_join_discord_active, *t),
            None
        );
        *t += 10_000;
        assert_eq!(
            observe_meeting(&h, tracker, &slack_leave_discord_active, *t),
            None
        );
        *t += 4_000;
        let ended_slack = observe_meeting(&h, tracker, &slack_leave_discord_active, *t)
            .expect("4 秒で Slack ハドルが終わる");
        assert_eq!(ended_slack, MeetingEvent::Ended(MeetingApp::SlackHuddle));
        h.meeting(ended_slack);
        assert_eq!(h.recording_state(), "idle");
        assert_eq!(h.popup()["kind"], "stopped");

        *t += 2_000;
        let resumed_discord = observe_meeting(&h, tracker, &slack_leave_discord_active, *t)
            .expect("Discord が Active のままなので再び開始イベントが出る");
        assert_eq!(
            resumed_discord,
            MeetingEvent::started_capture_only(MeetingApp::Discord)
        );
        h.meeting(resumed_discord);
    };
    let end_discord = |tracker: &mut MeetingTracker, t: &mut i64| {
        *t += DEFAULT_END_GRACE_MS;
        let ended =
            observe_meeting(&h, tracker, &discord_inactive, *t).expect("20 秒で Discord 終了");
        assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
        h.meeting(ended);
        h.ok("close_popup", json!({}));
        *t += 4_000;
    };

    // 1. 「録音しない」で断ったあと: Slack ハドルを 2 回挟んでも Discord の確認を出し直さない
    let declined_id = start_discord(&mut tracker, &mut t);
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );
    assert_eq!(h.popup(), Value::Null);
    let declined_logs_before = h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .filter(|line| line["fields"]["reason"] == "userDeclined")
        .count();
    let suppressed_logs_before = h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .filter(|line| line["fields"]["reason"] == "confirmSuppressed")
        .count();

    run_slack_while_discord_active(&mut tracker, &mut t);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "断った Discord の確認を出し直している"
    );
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        h.app
            .state::<crate::meeting_watch::MeetingState>()
            .current_meeting(),
        Some(MeetingApp::Discord)
    );
    let declined_logs_after = h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .filter(|line| line["fields"]["reason"] == "userDeclined")
        .count();
    let suppressed_logs_after = h
        .debug_log_events("meeting.auto_record.skipped")
        .iter()
        .filter(|line| line["fields"]["reason"] == "confirmSuppressed")
        .count();
    assert_eq!(
        declined_logs_after, declined_logs_before,
        "抑止による見送りでは userDeclined を増やさない"
    );
    assert_eq!(suppressed_logs_after, suppressed_logs_before + 1);

    // 2 回目の Slack ハドルを挟んでも出し直さない
    run_slack_while_discord_active(&mut tracker, &mut t);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "2 回目のハドル後に確認を出し直している"
    );
    assert_eq!(h.recording_state(), "idle");

    // 20 秒以上 Active でなくなれば抑止が片づき、次の通話では確認が出る
    end_discord(&mut tracker, &mut t);

    // 2. ×（close_popup）で閉じたあと: Slack ハドルが終わっても確認を出し直さない
    let _closed_id = start_discord(&mut tracker, &mut t);
    h.ok("close_popup", json!({}));
    assert_eq!(h.popup(), Value::Null);
    run_slack_while_discord_active(&mut tracker, &mut t);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "× で閉じた Discord の確認を出し直している"
    );
    end_discord(&mut tracker, &mut t);

    // 3. OS 側でポップアップを閉じたあと: Slack ハドルが終わっても確認を出し直さない
    let _os_closed_id = start_discord(&mut tracker, &mut t);
    crate::meeting_watch::cancel_pending_confirm(
        h.app.handle(),
        ConfirmWithdrawReason::WindowClosed,
    );
    assert_eq!(h.popup(), Value::Null);
    run_slack_while_discord_active(&mut tracker, &mut t);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "OS で閉じた Discord の確認を出し直している"
    );
    end_discord(&mut tracker, &mut t);

    // 4. 「録音する」で録音して手動で止めたあと: Slack ハドルが終わっても確認を出し直さない
    let accepted_id = start_discord(&mut tracker, &mut t);
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": accepted_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "recording");
    h.ok("stop_recording", json!({}));
    assert_eq!(h.recording_state(), "idle");
    run_slack_while_discord_active(&mut tracker, &mut t);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "手動停止した Discord の確認を出し直している"
    );
    end_discord(&mut tracker, &mut t);

    // 5. 切り替え前の確認が未回答だった場合: Slack ハドル終了後に確認を出し直す
    let unanswered_id = start_discord(&mut tracker, &mut t);
    run_slack_while_discord_active(&mut tracker, &mut t);
    assert_eq!(
        h.popup()["kind"],
        "confirmStart",
        "未回答の確認は出し直すこと"
    );
    assert_eq!(h.popup()["app"], "Discord");
    assert_ne!(h.popup()["requestId"].as_u64().unwrap(), unanswered_id);
}

/// 終了の猶予中の切り替え、別アプリの会議中の 20 秒以上の不在と読み取り失敗の 60 秒維持、
/// 自動検出のオフ→オン、別アプリへの非干渉、終了処理での片づけを確かめる。
// [MTG-070][MTG-078][MTG-143][MTG-144]
#[test]
fn capture_only_suppression_handles_grace_switch_session_end_toggle_and_quit() {
    use kiroscribe_core::slack_log::SlackLineKind;

    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let discord_active = discord_capture_observation("active");
    let discord_inactive = discord_capture_observation("inactive");
    let slack_join_discord_active = slack_with_discord_capture(SlackLineKind::Join, "active");
    let slack_join_discord_inactive = slack_with_discord_capture(SlackLineKind::Join, "inactive");
    let slack_leave_discord_active = slack_with_discord_capture(SlackLineKind::Leave, "active");
    let slack_join_capture_failed = Observation {
        slack: Some(
            kiroscribe_core::slack_log::SlackView::log_room(
                SlackLineKind::Join,
                "[11/28/26, 13:22:33:760]",
                true,
            )
            .with_huddle_state("STARTED"),
        ),
        capture: Some(CaptureSignal::failed()),
        ..Observation::default()
    };
    let teams_active_discord_inactive = Observation {
        mic_users: vec![MicUser {
            id: "discord.exe".into(),
            in_use: false,
        }],
        capture: Some(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![
                CaptureSnap {
                    name: "discord.exe".into(),
                    state: "inactive".into(),
                },
                CaptureSnap {
                    name: "ms-teams.exe".into(),
                    state: "active".into(),
                },
            ],
        }),
        ..Observation::default()
    };

    // 1. 終了の猶予中の切り替えで、20 秒未満で Discord が Active に戻れば抑止を維持する
    assert_eq!(observe_meeting(&h, &mut tracker, &discord_active, 0), None);
    let started = observe_meeting(&h, &mut tracker, &discord_active, 4_000).expect("Discord 開始");
    h.meeting(started);
    let declined_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );

    // Discord が一時的に非 Active（4_000 が最後の Active）→ 猶予中に Slack ハドルへ切り替え
    assert_eq!(
        observe_meeting(&h, &mut tracker, &discord_inactive, 6_000),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_inactive, 8_000),
        None
    );
    let ended_discord = observe_meeting(&h, &mut tracker, &slack_join_discord_inactive, 12_000)
        .expect("猶予中の切り替えで Discord 終了");
    assert_eq!(ended_discord, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended_discord);
    let started_slack = observe_meeting(&h, &mut tracker, &slack_join_discord_inactive, 14_000)
        .expect("Slack ハドル開始");
    h.meeting(started_slack);

    // 最後の Active（4_000）から 14 秒後に Discord が Active に戻る（20 秒未満）
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_active, 18_000),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 24_000),
        None
    );
    let ended_slack = observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 28_000)
        .expect("Slack ハドル終了");
    h.meeting(ended_slack);
    let resumed = observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 30_000)
        .expect("Discord 再開");
    h.meeting(resumed);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "20 秒未満の復帰では確認を出し直さない"
    );

    // 2. Slack ハドル中に Discord が 20 秒以上非 Active になってから再び Active になれば確認を出す
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_active, 32_000),
        None
    );
    let ended_discord = observe_meeting(&h, &mut tracker, &slack_join_discord_active, 36_000)
        .expect("Discord 終了");
    h.meeting(ended_discord);
    let started_slack = observe_meeting(&h, &mut tracker, &slack_join_discord_active, 38_000)
        .expect("Slack ハドル開始");
    h.meeting(started_slack);
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_inactive, 40_000),
        None
    );
    assert_eq!(
        observe_meeting(
            &h,
            &mut tracker,
            &slack_join_discord_inactive,
            38_000 + DEFAULT_END_GRACE_MS
        ),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_active, 62_000),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 70_000),
        None
    );
    let ended_slack = observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 74_000)
        .expect("Slack ハドル終了");
    h.meeting(ended_slack);
    let new_discord = observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 76_000)
        .expect("新しい Discord 開始");
    h.meeting(new_discord);
    assert_eq!(
        h.popup()["kind"],
        "confirmStart",
        "20 秒以上途切れた後の通話では確認を出す"
    );
    let new_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": new_id, "record": false }),
    );

    // 3. 録音セッション読み取り失敗の 60 秒維持のあいだは、20 秒を過ぎても抑止を消さない
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_active, 80_000),
        None
    );
    let ended_discord = observe_meeting(&h, &mut tracker, &slack_join_discord_active, 84_000)
        .expect("Discord 終了");
    h.meeting(ended_discord);
    let started_slack = observe_meeting(&h, &mut tracker, &slack_join_discord_active, 86_000)
        .expect("Slack ハドル開始");
    h.meeting(started_slack);
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_capture_failed, 90_000),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_capture_failed, 116_000),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_join_discord_active, 120_000),
        None
    );
    assert_eq!(
        observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 130_000),
        None
    );
    let ended_slack = observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 134_000)
        .expect("Slack ハドル終了");
    h.meeting(ended_slack);
    let resumed = observe_meeting(&h, &mut tracker, &slack_leave_discord_active, 136_000)
        .expect("Discord 再開");
    h.meeting(resumed);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "読み取り失敗の 60 秒維持中は抑止を消さない"
    );

    // 4. 自動検出をオフ→オンにすると抑止が片づき、継続中の Discord に確認が出る（設定画面とトレイの両方）
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    let confirm = wait_until("設定のオフ→オンで確認が出る", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    assert_eq!(confirm["app"], "Discord");
    let id = confirm["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": id, "record": false }),
    );

    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    let confirm = wait_until("トレイのオフ→オンで確認が出る", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    assert_eq!(confirm["app"], "Discord");
    let id = confirm["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": id, "record": false }),
    );

    // 5. Discord の抑止は別のアプリ（Teams）の確認を抑えず、終了処理（prepare_quit）で片づく
    assert_eq!(
        observe_meeting(&h, &mut tracker, &teams_active_discord_inactive, 140_000),
        None
    );
    let ended_discord = observe_meeting(&h, &mut tracker, &teams_active_discord_inactive, 144_000)
        .expect("Teams への切り替えで Discord 終了");
    assert_eq!(ended_discord, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended_discord);
    let started_teams = observe_meeting(&h, &mut tracker, &teams_active_discord_inactive, 146_000)
        .expect("Teams 開始");
    assert_eq!(
        started_teams,
        MeetingEvent::started_capture_only(MeetingApp::Teams)
    );
    h.meeting(started_teams);
    assert_eq!(h.popup()["kind"], "confirmStart");
    assert_eq!(h.popup()["app"], "Teams");
    let teams_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": teams_id, "record": false }),
    );

    let state = h.app.state::<crate::meeting_watch::MeetingState>();
    assert!(state
        .capture_confirm_suppression_reason(MeetingApp::Teams)
        .is_some());
    tauri::async_runtime::block_on(crate::background::prepare_quit(h.app.handle()));
    assert!(state
        .capture_confirm_suppression_reason(MeetingApp::Teams)
        .is_none());
    assert!(state
        .capture_confirm_suppression_reason(MeetingApp::Discord)
        .is_none());
}

/// 前の録音の仕上げ中に Discord が非 Active になって 20 秒経過しても、
/// 先に積まれた Discord 再開で一瞬だけ確認が出ることなく、順序どおりに抑止を片づける。
// [MTG-070][MTG-078]
#[test]
fn queued_capture_expiry_after_slow_stop_does_not_flash_suppressed_confirm() {
    use kiroscribe_core::slack_log::SlackLineKind;

    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let discord_active = discord_capture_observation("active");
    let discord_inactive = discord_capture_observation("inactive");
    let slack_join_discord_active = slack_with_discord_capture(SlackLineKind::Join, "active");
    let slack_leave_discord_active = slack_with_discord_capture(SlackLineKind::Leave, "active");

    let step_queued =
        |tracker: &mut MeetingTracker, obs: &Observation, now: i64| -> Option<MeetingEvent> {
            crate::meeting_watch::sync_recording_grace(h.app.handle(), tracker);
            let event = tracker.observe(obs, None, now);
            let shown = tracker.judged(obs);
            crate::meeting_watch::sync_capture_sessions_queued(
                h.app.handle(),
                shown.as_ref(),
                None,
                kiroscribe_core::time::Moment::simulated(now, now),
                tracker.end_grace_ms,
            );
            if let Some(ev) = event {
                h.submit_meeting(ev);
            }
            event
        };

    assert_eq!(step_queued(&mut tracker, &discord_active, 0), None);
    assert_eq!(
        step_queued(&mut tracker, &discord_active, 4_000),
        Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
    );
    let confirm = wait_until("Discord 確認", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let confirm_id = confirm["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": confirm_id, "record": false }),
    );

    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 10_000),
        None
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 14_000),
        Some(MeetingEvent::Ended(MeetingApp::Discord))
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 16_000),
        Some(MeetingEvent::started(MeetingApp::SlackHuddle))
    );
    wait_until("Slack ハドル録音開始", || {
        (h.recording_state() == "recording" && h.popup()["app"] == "Slack ハドル").then_some(())
    });
    let slack_note = h.popup()["noteId"].as_str().unwrap().to_string();
    wait_until("Slack 文字起こし", || {
        (!h.segments(&slack_note).is_empty()).then_some(())
    });

    // Slack の録音停止（仕上げ）を遅らせた状態で、Discord 再開と 20 秒後の終了を連続でキューへ積む
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 30_000),
        None
    );
    h.clear_events();
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(800);
    assert_eq!(
        step_queued(&mut tracker, &slack_leave_discord_active, 40_000),
        None
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_leave_discord_active, 44_000),
        Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_leave_discord_active, 46_000),
        Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
    );
    assert_eq!(step_queued(&mut tracker, &discord_inactive, 48_000), None);
    assert_eq!(
        step_queued(
            &mut tracker,
            &discord_inactive,
            46_000 + DEFAULT_END_GRACE_MS
        ),
        Some(MeetingEvent::Ended(MeetingApp::Discord))
    );

    let state = h.app.state::<crate::meeting_watch::MeetingState>();
    wait_until("キューの処理完了と抑止の片づけ", || {
        (h.recording_state() == "idle"
            && state.current_meeting().is_none()
            && state
                .capture_confirm_suppression_reason(MeetingApp::Discord)
                .is_none())
        .then_some(())
    });
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    assert!(
        !popup_kinds(&h).contains(&json!("confirmStart")),
        "仕上げ待ちのあいだに確認ポップアップが一瞬でも出ていないこと: {:?}",
        popup_kinds(&h)
    );
}

/// 会議処理キューに積まれたジョブがすべて処理されるまで待つ（無効な確認番号を末尾へ積む）。
fn flush_meeting_queue(h: &Harness) {
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": 0, "record": false }),
    );
}

/// 自動録音を止めた直後の文字起こしの仕上げ中に別のアプリの会議が始まると、
/// 仕上げが終わってからその会議の録音を始める。
/// 止めた録音セッションだけの会議が続いていても、切り替え後に確認は出し直さない。
// [MTG-010][MTG-069][MTG-078][MTG-142][MTG-013][POP-025]
#[test]
fn manual_stop_during_finishing_records_next_meeting_in_another_app() {
    use kiroscribe_core::slack_log::SlackLineKind;

    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let discord_active = discord_capture_observation("active");
    let slack_join_discord_active = slack_with_discord_capture(SlackLineKind::Join, "active");
    let slack_leave_discord_active = slack_with_discord_capture(SlackLineKind::Leave, "active");

    let step_queued =
        |tracker: &mut MeetingTracker, obs: &Observation, now: i64| -> Option<MeetingEvent> {
            crate::meeting_watch::sync_recording_grace(h.app.handle(), tracker);
            let event = tracker.observe(obs, None, now);
            let shown = tracker.judged(obs);
            crate::meeting_watch::sync_capture_sessions_queued(
                h.app.handle(),
                shown.as_ref(),
                None,
                kiroscribe_core::time::Moment::simulated(now, now),
                tracker.end_grace_ms,
            );
            if let Some(ev) = event {
                h.submit_meeting(ev);
            }
            event
        };

    // 1. Discord の録音セッションだけの会議を確認で「録音する」にする
    assert_eq!(step_queued(&mut tracker, &discord_active, 0), None);
    assert_eq!(
        step_queued(&mut tracker, &discord_active, 4_000),
        Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
    );
    let confirm = wait_until("Discord 確認", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let confirm_id = confirm["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": confirm_id, "record": true }),
    );
    let discord_note = h.popup()["noteId"].as_str().unwrap().to_string();
    assert_eq!(h.recording_state(), "recording");
    wait_until("Discord の文字起こし", || {
        (!h.segments(&discord_note).is_empty()).then_some(())
    });

    // 2. Discord 録音中に Slack ハドルにも参加する（録音中は切り替わらない）
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 10_000),
        None
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 14_000),
        None
    );
    assert_eq!(h.popup()["app"], "Discord");

    // 3. Discord の録音を手動で止める（文字起こしの仕上げに時間がかかる）
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    let sent_before_stop = h.transcriptions().len();
    wait_until("仕上げ待ち用の発話", || {
        (h.transcriptions().len() > sent_before_stop).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });

    // 4. 仕上げ中に Discord から Slack ハドルへ切り替わり、Started が処理される
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 16_000),
        None
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 20_000),
        Some(MeetingEvent::Ended(MeetingApp::Discord))
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 22_000),
        Some(MeetingEvent::started(MeetingApp::SlackHuddle))
    );
    flush_meeting_queue(&h);
    assert_eq!(
        h.app
            .state::<crate::meeting_watch::MeetingState>()
            .current_meeting(),
        Some(MeetingApp::SlackHuddle)
    );
    assert_eq!(
        note_ids(&h),
        std::slice::from_ref(&discord_note),
        "仕上げが終わる前に次の会議のノートを作っている"
    );

    // 5. 仕上げが終わると Slack ハドルの録音が始まり、ポップアップも Slack ハドルになる
    stopping.join().unwrap().unwrap();
    let slack_note = wait_until("Slack ハドルのノート", || {
        note_ids(&h).into_iter().find(|id| *id != discord_note)
    });
    wait_until("Slack ハドルの録音開始", || {
        let status = h.ok("get_recording_status", json!({}));
        (status["state"] == "recording" && status["noteId"] == slack_note.as_str()).then_some(())
    });
    flush_meeting_queue(&h);
    assert_eq!(note_ids(&h).len(), 2, "仕上げ後に増えたノートは 1 件だけ");
    let popup = wait_until("Slack ハドルの録音ポップアップ", || {
        let popup = h.popup();
        (popup["kind"] == "recording" && popup["noteId"] == slack_note.as_str()).then_some(popup)
    });
    assert_eq!(popup["app"], "Slack ハドル");
    assert!(
        h.debug_log_events("meeting.auto_record.deferred")
            .iter()
            .any(|line| line["v"] == 2 && line["fields"]["app"] == "slackHuddle"),
        "仕上げ中の Slack ハドルの保留がログに書かれていない"
    );
    assert!(
        !h.debug_log_events("meeting.auto_record.skipped")
            .iter()
            .any(|line| {
                line["fields"]["app"] == "slackHuddle"
                    && line["fields"]["reason"] == "alreadyRecording"
            }),
        "仕上げ中の Slack ハドルを alreadyRecording で見送っている"
    );

    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    let discord_segments_before = h.segments(&discord_note).len();
    wait_until("Slack ハドルの文字起こし", || {
        (!h.segments(&slack_note).is_empty()).then_some(())
    });
    assert_eq!(
        h.segments(&discord_note).len(),
        discord_segments_before,
        "Slack ハドルの発話が Discord のノートに入っている"
    );

    // 6. Slack ハドルが終わっても、手動停止した Discord の確認は出し直さない（MTG-078）
    assert_eq!(
        step_queued(&mut tracker, &slack_join_discord_active, 30_000),
        None
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_leave_discord_active, 40_000),
        None
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_leave_discord_active, 44_000),
        Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
    );
    assert_eq!(
        step_queued(&mut tracker, &slack_leave_discord_active, 46_000),
        Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
    );
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(h.popup()["kind"], "stopped");
    assert_eq!(h.popup()["app"], "Slack ハドル");
}

/// 仕上げ中に保留した会議の開始判定は、capture_only の確認・別根拠での自動録音昇格・
/// 会議終了や自動検出オフやアプリ終了や API キー誤りでの取り消し・MTG-076・MTG-077 の非再開を正しく扱い、
/// 保留と取り消しの理由をデバッグ用のログに書く。
// [MTG-013][MTG-076][LOG-045][TRY-016]
#[test]
fn deferred_start_during_finishing_handles_capture_only_cancellations_and_mtg_019() {
    let h = Harness::new();

    let enter_finishing = |h: &Harness| {
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(900);
        let sent = h.transcriptions().len();
        wait_until("仕上げ待ち用の発話", || {
            (h.transcriptions().len() > sent).then_some(())
        });
        let stopping = h.spawn("stop_recording", json!({}));
        wait_until("仕上げ中の状態", || {
            (h.recording_state() == "finishing").then_some(())
        });
        stopping
    };

    // 1. MTG-076: 自動録音を止めたあと、同じ会議が続いていても仕上げ後に録音を始め直さない
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    let zoom_note = h.popup()["noteId"].as_str().unwrap().to_string();
    let stopping = enter_finishing(&h);
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), std::slice::from_ref(&zoom_note));
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));

    // 2. MTG-076: 手動録音中（録音中）に始まった会議は、その後の停止・仕上げ完了後にも録音しない
    let manual = h.note("手動ノート", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    h.clear_events();
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert!(h.events("meeting-popup").is_empty());
    let notes_before = note_ids(&h);
    let stopping = enter_finishing(&h);
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), notes_before);
    assert!(h.events("meeting-popup").is_empty());
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));

    // 3. 仕上げ中に capture_only の会議が始まったときは、仕上げのあとに POP-016 の確認を出す
    //    また、仕上げ中の失敗した手動録音開始では保留を取り消さない
    h.ok("start_recording", json!({ "noteId": manual }));
    h.clear_events();
    let stopping = enter_finishing(&h);
    h.submit_meeting(MeetingEvent::started_capture_only(MeetingApp::Teams));
    flush_meeting_queue(&h);
    assert!(
        h.events("meeting-popup").is_empty(),
        "仕上げ中に確認ポップアップを出している"
    );
    assert!(h
        .call("start_recording", json!({ "noteId": manual }))
        .is_err());
    stopping.join().unwrap().unwrap();
    let confirm = wait_until("仕上げ後の確認ポップアップ", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    assert_eq!(confirm["app"], "Teams");
    assert_eq!(h.recording_state(), "idle");
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));
    assert_eq!(h.popup(), Value::Null);

    // 4. 仕上げ中に capture_only の会議が始まり、仕上げ前に別根拠が加わったら、確認を出さずに自動で録音する
    let notes_before = note_ids(&h);
    h.clear_events();
    h.ok("start_recording", json!({ "noteId": manual }));
    let stopping = enter_finishing(&h);
    h.submit_meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    h.submit_meeting(MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord));
    flush_meeting_queue(&h);
    assert!(h.events("meeting-popup").is_empty());
    stopping.join().unwrap().unwrap();
    wait_until("別根拠昇格後の自動録音", || {
        (h.recording_state() == "recording" && h.popup()["app"] == "Discord").then_some(())
    });
    flush_meeting_queue(&h);
    assert_eq!(
        note_ids(&h).len(),
        notes_before.len() + 1,
        "増えたノートは 1 件だけ"
    );
    assert!(
        !popup_kinds(&h).contains(&json!("confirmStart")),
        "別根拠が加わったのに確認ポップアップを出している: {:?}",
        popup_kinds(&h)
    );
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));

    // 5. MTG-077: 確認を断った capture_only の会議が仕上げ中に再開しても（さらに別根拠が加わっても）録音・確認しない
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let declined_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": declined_id, "record": false }),
    );
    h.meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    let notes_before = note_ids(&h);
    let stopping = enter_finishing(&h);
    h.submit_meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    h.submit_meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    h.submit_meeting(MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord));
    flush_meeting_queue(&h);
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    assert_eq!(
        h.recording_state(),
        "idle",
        "断った会議を仕上げ後に録音している"
    );
    assert_eq!(note_ids(&h), notes_before);
    assert_eq!(h.popup()["kind"], "stopped");
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));

    // 6. 仕上げが終わる前にその会議が終わったら、仕上げ後に録音しない（保留と meetingEnded での取り消しをログに書く）
    let deferred_before = h.debug_log_events("meeting.auto_record.deferred").len();
    let cancelled_before = h
        .debug_log_events("meeting.auto_record.defer_cancelled")
        .len();
    let notes_before = note_ids(&h);
    h.ok("start_recording", json!({ "noteId": manual }));
    h.clear_events();
    let stopping = enter_finishing(&h);
    h.submit_meeting(MeetingEvent::started(MeetingApp::Zoom));
    h.submit_meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    flush_meeting_queue(&h);
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), notes_before);
    assert!(h.events("meeting-popup").is_empty());
    assert!(
        h.debug_log_events("meeting.auto_record.deferred")[deferred_before..]
            .iter()
            .any(|line| line["v"] == 2 && line["fields"]["app"] == "zoom"),
        "Zoom の保留がログに書かれていない"
    );
    assert!(
        h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..]
            .iter()
            .any(|line| line["v"] == 2
                && line["fields"]["app"] == "zoom"
                && line["fields"]["reason"] == "meetingEnded"),
        "meetingEnded の取り消しがログに書かれていない"
    );
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

    // 7. 仕上げが終わる前に自動検出をオフにしたら、仕上げ後に録音しない（autoRecordEnabled・autoRecordOff の取り消しをログに書く）
    let cancelled_before = h
        .debug_log_events("meeting.auto_record.defer_cancelled")
        .len();
    let notes_before = note_ids(&h);
    h.ok("start_recording", json!({ "noteId": manual }));
    h.clear_events();
    let stopping = enter_finishing(&h);
    h.submit_meeting(MeetingEvent::started(MeetingApp::Zoom));
    flush_meeting_queue(&h);
    crate::meeting_watch::settings_changed(h.app.handle(), false, &h.settings());
    flush_meeting_queue(&h);
    h.save_settings(|settings| settings.auto_record_meetings = false);
    flush_meeting_queue(&h);
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), notes_before);
    assert!(h.events("meeting-popup").is_empty());
    let cancelled_step7 =
        &h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..];
    assert!(
        cancelled_step7.iter().any(|line| line["v"] == 2
            && line["fields"]["app"] == "zoom"
            && line["fields"]["reason"] == "autoRecordEnabled"),
        "autoRecordEnabled の取り消しがログに書かれていない: {cancelled_step7:?}"
    );
    assert!(
        cancelled_step7.iter().any(|line| line["v"] == 2
            && line["fields"]["app"] == "zoom"
            && line["fields"]["reason"] == "autoRecordOff"),
        "autoRecordOff の取り消しがログに書かれていない: {cancelled_step7:?}"
    );
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    h.save_settings(|settings| settings.auto_record_meetings = true);

    // 8. 手動の録音が始まると、保留していた会議の開始判定を取り消し、その手動録音を止めても再開しない
    //    また、世代がずれた保留が残っていても再判定で見送る
    let cancelled_before = h
        .debug_log_events("meeting.auto_record.defer_cancelled")
        .len();
    let notes_before = note_ids(&h);
    let idle_generation = match tauri::async_runtime::block_on(
        h.app.state::<crate::recording::RecorderState>().activity(),
    ) {
        crate::recording::RecordingActivity::Idle { generation } => generation,
        other => panic!("待機中のはずが {other:?}"),
    };
    let meeting_state = h.app.state::<crate::meeting_watch::MeetingState>();
    meeting_state.defer_start_for_test(MeetingApp::Teams, idle_generation.wrapping_sub(1));
    assert!(meeting_state.has_deferred_start_for_test());
    h.clear_events();
    h.ok("start_recording", json!({ "noteId": manual }));
    assert!(
        !meeting_state.has_deferred_start_for_test(),
        "手動録音の開始で保留を取り消していない"
    );
    assert!(
        h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..]
            .iter()
            .any(|line| line["v"] == 2
                && line["fields"]["app"] == "teams"
                && line["fields"]["reason"] == "manualRecordingStarted"),
        "manualRecordingStarted の取り消しがログに書かれていない"
    );
    // 古い世代の保留が残ったまま手動録音が終わっても、世代の不一致で見送る
    meeting_state.defer_start_for_test(MeetingApp::Teams, idle_generation.wrapping_sub(1));
    h.ok("stop_recording", json!({}));
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), notes_before);
    assert!(h.events("meeting-popup").is_empty());
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));

    // 9. API キーの誤り（AuthError）による停止の仕上げ中に始まった会議は、仕上げ後に録音しない（エラー表示を維持する）
    //    また、通常停止の仕上げ中に認証エラー（HTTP 401）が起きたときも、保留を authError で取り消す
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    let notes_before = note_ids(&h);
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    let sent = h.transcriptions().len();
    wait_until("AuthError の仕上げ待ち用の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move {
        crate::recording::fail_auth_for_test(&handle).await;
    });
    wait_until("AuthError の仕上げ中", || {
        (h.recording_state() == "finishing").then_some(())
    });
    let skipped_before = h.debug_log_events("meeting.auto_record.skipped").len();
    h.submit_meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "finishing");
    wait_until("AuthError の停止完了", || {
        (h.recording_state() == "idle").then_some(())
    });
    flush_meeting_queue(&h);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), notes_before);
    assert_eq!(h.popup()["kind"], "error");
    assert_eq!(h.popup()["app"], "Zoom");
    assert!(
        h.debug_log_events("meeting.auto_record.skipped")[skipped_before..]
            .iter()
            .any(|line| line["v"] == 2
                && line["fields"]["app"] == "slackHuddle"
                && line["fields"]["reason"] == "alreadyRecording"),
        "AuthError の仕上げ中の見送りがログに書かれていない"
    );
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));

    // 9b. 通常停止の仕上げ中に HTTP 401 が返ったときは、保留していた開始判定を authError で取り消す
    let cancelled_before = h
        .debug_log_events("meeting.auto_record.defer_cancelled")
        .len();
    let notes_before = note_ids(&h);
    h.ok("start_recording", json!({ "noteId": manual }));
    h.clear_events();
    *h.fixture.api.transcription_status.lock().unwrap() = Some(401);
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    let sent = h.transcriptions().len();
    wait_until("仕上げ中 401 用の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中 401 の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });
    h.submit_meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    flush_meeting_queue(&h);
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    *h.fixture.api.transcription_status.lock().unwrap() = None;
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h), notes_before);
    assert!(
        h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..]
            .iter()
            .any(|line| line["v"] == 2
                && line["fields"]["app"] == "slackHuddle"
                && line["fields"]["reason"] == "authError"),
        "authError の取り消しがログに書かれていない"
    );
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));

    // 10. アプリ終了（prepare_quit）は仕上げの完了を待ってから戻り、保留を appQuit で取り消す
    let cancelled_before = h
        .debug_log_events("meeting.auto_record.defer_cancelled")
        .len();
    let skipped_before = h.debug_log_events("meeting.auto_record.skipped").len();
    let notes_before = note_ids(&h);
    h.ok("start_recording", json!({ "noteId": manual }));
    h.clear_events();
    let stopping = enter_finishing(&h);
    h.submit_meeting(MeetingEvent::started(MeetingApp::Teams));
    flush_meeting_queue(&h);
    let handle = h.app.handle().clone();
    tauri::async_runtime::block_on(async move { crate::background::prepare_quit(&handle).await });
    // stopping.join() の前（prepare_quit が戻った直後）に、仕上げが完了して idle になっていること
    assert_eq!(h.recording_state(), "idle");
    stopping.join().unwrap().unwrap();
    flush_meeting_queue(&h);
    assert_eq!(note_ids(&h), notes_before);
    assert!(h.events("meeting-popup").is_empty());
    assert!(
        h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..]
            .iter()
            .any(|line| line["v"] == 2
                && line["fields"]["app"] == "teams"
                && line["fields"]["reason"] == "appQuit"),
        "appQuit の取り消しがログに書かれていない"
    );
    // 終了処理に入ったあとに届いた開始は appQuit で見送る
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert_eq!(note_ids(&h), notes_before);
    assert!(
        h.debug_log_events("meeting.auto_record.skipped")[skipped_before..]
            .iter()
            .any(|line| line["v"] == 2
                && line["fields"]["app"] == "googleMeet"
                && line["fields"]["reason"] == "appQuit"),
        "終了中の見送りが appQuit でログに書かれていない"
    );
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
}

/// 別の会議の終了では録音を止めない。文字起こしの設定の誤りと、ノートを作れない失敗では録音を始めない。
/// どちらも固定の理由を書き、失敗にはエラーの分類と番号を付ける。
// [LOG-047]
#[test]
fn skipped_auto_recordings_are_logged_with_their_reason() {
    let h = Harness::new();
    let last_skipped = |app: &str| -> Value {
        let line = h
            .debug_log_events("meeting.auto_record.skipped")
            .pop()
            .expect("始めなかった理由を書く");
        assert_eq!(line["fields"]["app"], app, "{line}");
        line["fields"].clone()
    };

    h.meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    assert_eq!(h.recording_state(), "recording");
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    let kept = h.debug_log_events("meeting.auto_stop.skipped");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["fields"]["app"], "googleMeet");
    assert_eq!(kept[0]["fields"]["reason"], "otherMeeting");
    assert_eq!(h.recording_state(), "recording");
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    assert_eq!(h.recording_state(), "idle");

    let valid = serde_json::to_string(&h.settings()).unwrap();
    let mut invalid = h.settings();
    invalid.transcription_provider = kiroscribe_core::settings::TranscriptionProvider::Custom;
    invalid.transcription_base_url = String::new();
    h.state()
        .db()
        .set_value("app", &serde_json::to_string(&invalid).unwrap())
        .unwrap();
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    let fields = last_skipped("googleMeet");
    assert_eq!(fields["reason"], "invalidTranscriptionSettings", "{fields}");
    assert!(fields["errorKind"].is_string(), "{fields}");
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));

    // 読み込みはでき、書き込みだけが失敗するデータベースにする
    let path = h.fixture.dir.join("read-only-notes.db");
    kiroscribe_core::Database::open(&path)
        .unwrap()
        .set_value("app", &valid)
        .unwrap();
    *h.state().db() = kiroscribe_core::Database::open_read_only(&path).unwrap();
    h.meeting(MeetingEvent::started(MeetingApp::Teams));
    let fields = last_skipped("teams");
    assert_eq!(fields["reason"], "noteFailed", "{fields}");
    assert_eq!(fields["errorKind"], "readOnly", "{fields}");
    assert!(fields["sqliteCode"].is_number(), "{fields}");
    assert_eq!(h.recording_state(), "idle");
}

/// 仕上げ中に同じ会議の開始が 2 回届いても、前の保留を meetingStarted で取り消して差し替え、
/// 仕上げ後に増えるノートは 1 件だけで、開始失敗のログは残らない。
// [MTG-013][LOG-045]
#[test]
fn duplicate_started_during_finishing_creates_one_note_without_start_failed() {
    let h = Harness::new();
    let manual = h.note("手動ノート", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    let notes_before = note_ids(&h);

    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(900);
    let sent = h.transcriptions().len();
    wait_until("仕上げ待ち用の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });

    h.submit_meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    h.submit_meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    flush_meeting_queue(&h);
    assert_eq!(note_ids(&h), notes_before);

    let deferred = h.debug_log_events("meeting.auto_record.deferred");
    assert_eq!(
        deferred.len(),
        2,
        "2 回の開始それぞれで保留が書かれる: {deferred:?}"
    );
    assert!(deferred
        .iter()
        .all(|line| line["v"] == 2 && line["fields"]["app"] == "slackHuddle"));
    let cancelled = h.debug_log_events("meeting.auto_record.defer_cancelled");
    assert_eq!(
        cancelled.len(),
        1,
        "2 回目の開始で 1 回目の保留が meetingStarted として取り消される: {cancelled:?}"
    );
    assert_eq!(cancelled[0]["v"], 2);
    assert_eq!(cancelled[0]["fields"]["app"], "slackHuddle");
    assert_eq!(cancelled[0]["fields"]["reason"], "meetingStarted");

    stopping.join().unwrap().unwrap();
    let slack_note = wait_until("仕上げ完了後の Slack ハドルのノート", || {
        note_ids(&h)
            .into_iter()
            .find(|id| !notes_before.contains(id))
    });
    wait_until("仕上げ完了後の Slack ハドルの録音", || {
        let status = h.ok("get_recording_status", json!({}));
        (status["state"] == "recording" && status["noteId"] == slack_note.as_str()).then_some(())
    });
    flush_meeting_queue(&h);

    assert_eq!(
        note_ids(&h).len(),
        notes_before.len() + 1,
        "増えたノートは 1 件だけ"
    );
    let started = h.debug_log_events("meeting.auto_record.started");
    assert_eq!(started.len(), 1, "自動録音の開始は 1 回だけ: {started:?}");
    assert_eq!(started[0]["fields"]["app"], "slackHuddle");
    assert!(
        h.debug_log_events("recording.start_failed").is_empty(),
        "recording.start_failed が書かれている"
    );
    assert!(
        !h.debug_log_events("meeting.auto_record.skipped")
            .iter()
            .any(|line| line["fields"]["reason"] == "startFailed"),
        "meeting.auto_record.skipped(startFailed) が書かれている"
    );

    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    assert_eq!(h.recording_state(), "idle");
}

/// 自動で始めた録音の文字起こしの仕上げ中に API が HTTP 401・403 を返したときは、
/// 停止の表示に上書きせず TRN-014・POP-006 のエラーのポップアップを 1 つだけ出す。
/// 仕上げ中に保留していた次の会議の開始は authError で取り消してログに書き、保留の会議のための別ポップアップは出さない。
// [TRN-014][POP-006][MTG-013][LOG-045]
#[test]
fn auth_error_during_finishing_shows_single_popup_for_auto_recording_and_cancels_deferred() {
    for status in [401, 403] {
        // 1. 自動録音を利用者が止めたあとの仕上げ中に HTTP 401・403 が返り、保留中の次の会議も取り消す
        let h = Harness::new();
        h.meeting(MeetingEvent::started(MeetingApp::Zoom));
        let zoom_note = h.popup()["noteId"].as_str().unwrap().to_string();
        assert_eq!(h.recording_state(), "recording");

        *h.fixture.api.transcription_status.lock().unwrap() = Some(status);
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1500);
        let sent = h.transcriptions().len();
        wait_until("仕上げ中 401/403 用の発話", || {
            (h.transcriptions().len() > sent).then_some(())
        });
        h.clear_events();
        let cancelled_before = h
            .debug_log_events("meeting.auto_record.defer_cancelled")
            .len();

        let stopping = h.spawn("stop_recording", json!({}));
        wait_until("仕上げ中の状態", || {
            (h.recording_state() == "finishing").then_some(())
        });
        assert!(
            h.events("recording-error").is_empty(),
            "仕上げ中に入る前に認証エラーが起きています（HTTP {status}）"
        );

        h.submit_meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
        flush_meeting_queue(&h);
        assert!(
            h.app
                .state::<crate::meeting_watch::MeetingState>()
                .has_deferred_start_for_test(),
            "仕上げ中に次の会議の開始判定が保留されていません（HTTP {status}）"
        );

        stopping.join().unwrap().unwrap();
        flush_meeting_queue(&h);
        *h.fixture.api.transcription_status.lock().unwrap() = None;
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

        assert_eq!(h.recording_state(), "idle");
        assert_eq!(
            note_ids(&h),
            std::slice::from_ref(&zoom_note),
            "認証エラーで取り消した保留の会議のノートを作っています（HTTP {status}）"
        );

        let errors = h.events("recording-error");
        assert_eq!(errors.len(), 1, "HTTP {status}: {errors:?}");
        let expected_message = errors[0]["message"].as_str().unwrap();
        assert!(
            expected_message.starts_with("文字起こしを停止しました。API キーを確認してください（"),
            "{expected_message}"
        );
        assert!(
            expected_message.contains(&format!("HTTP {status}")),
            "{expected_message}"
        );

        let popups = h.events("meeting-popup");
        assert_eq!(
            popups.len(),
            1,
            "保留の会議を取り消したときのポップアップは TRN-014 の 1 つだけであること（HTTP {status}）: {popups:?}"
        );
        assert_eq!(
            popups[0],
            json!({
                "kind": "error",
                "app": "Zoom",
                "message": expected_message,
            })
        );
        assert_eq!(h.popup(), popups[0]);
        assert!(
            h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..]
                .iter()
                .any(|line| line["v"] == 2
                    && line["fields"]["app"] == "slackHuddle"
                    && line["fields"]["reason"] == "authError"),
            "authError での保留取り消しがログに書かれていません（HTTP {status}）"
        );
        drop(h);

        // 2. 会議の終了で自動で止まったあとの仕上げ中に HTTP 401・403 が返ったときも、
        //    停止の表示に上書きせずエラーのポップアップを出す
        let h = Harness::new();
        h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
        assert_eq!(h.recording_state(), "recording");

        *h.fixture.api.transcription_status.lock().unwrap() = Some(status);
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1500);
        let sent = h.transcriptions().len();
        wait_until("会議終了の仕上げ中 401/403 用の発話", || {
            (h.transcriptions().len() > sent).then_some(())
        });
        h.clear_events();

        h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
        *h.fixture.api.transcription_status.lock().unwrap() = None;
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

        assert_eq!(h.recording_state(), "idle");
        let errors = h.events("recording-error");
        assert_eq!(errors.len(), 1, "HTTP {status}: {errors:?}");
        let expected_message = errors[0]["message"].as_str().unwrap();
        assert!(
            expected_message.contains(&format!("HTTP {status}")),
            "{expected_message}"
        );
        assert_eq!(
            popup_kinds(&h),
            [json!("finishing"), json!("error")],
            "会議終了の仕上げ中に起きた認証エラーを stopped で上書きしています（HTTP {status}）"
        );
        assert_eq!(
            h.popup(),
            json!({
                "kind": "error",
                "app": "Google Meet",
                "message": expected_message,
            })
        );
    }
}

/// 手動で始めた録音の文字起こしの仕上げ中に API が HTTP 401・403 を返したときは、
/// メイン画面向けのエラー通知だけを行い、ポップアップは出さない（保留中の会議も authError で取り消す）。
// [TRN-014][MTG-013][LOG-045]
#[test]
fn auth_error_during_finishing_keeps_manual_recording_without_error_popup() {
    for status in [401, 403] {
        let h = Harness::new();
        let manual = h.note("手動の録音", "");
        h.ok("start_recording", json!({ "noteId": manual }));

        *h.fixture.api.transcription_status.lock().unwrap() = Some(status);
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1500);
        let sent = h.transcriptions().len();
        wait_until("手動録音の仕上げ中 401/403 用の発話", || {
            (h.transcriptions().len() > sent).then_some(())
        });
        h.clear_events();
        let cancelled_before = h
            .debug_log_events("meeting.auto_record.defer_cancelled")
            .len();

        let stopping = h.spawn("stop_recording", json!({}));
        wait_until("手動録音の仕上げ中の状態", || {
            (h.recording_state() == "finishing").then_some(())
        });
        assert!(
            h.events("recording-error").is_empty(),
            "仕上げ中に入る前に認証エラーが起きています（HTTP {status}）"
        );

        h.submit_meeting(MeetingEvent::started(MeetingApp::Teams));
        flush_meeting_queue(&h);
        assert!(
            h.app
                .state::<crate::meeting_watch::MeetingState>()
                .has_deferred_start_for_test(),
            "仕上げ中に次の会議の開始判定が保留されていません（HTTP {status}）"
        );

        stopping.join().unwrap().unwrap();
        flush_meeting_queue(&h);
        *h.fixture.api.transcription_status.lock().unwrap() = None;
        *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

        assert_eq!(h.recording_state(), "idle");
        assert_eq!(note_ids(&h), std::slice::from_ref(&manual));
        let errors = h.events("recording-error");
        assert_eq!(errors.len(), 1, "HTTP {status}: {errors:?}");
        let message = errors[0]["message"].as_str().unwrap();
        assert!(
            message.starts_with("文字起こしを停止しました。API キーを確認してください（"),
            "{message}"
        );
        assert!(message.contains(&format!("HTTP {status}")), "{message}");
        assert!(
            h.events("meeting-popup").is_empty(),
            "手動録音の仕上げ中 401/403 でポップアップを出しています（HTTP {status}）: {:?}",
            h.events("meeting-popup")
        );
        assert_eq!(h.popup(), Value::Null);
        assert!(
            h.debug_log_events("meeting.auto_record.defer_cancelled")[cancelled_before..]
                .iter()
                .any(|line| line["v"] == 2
                    && line["fields"]["app"] == "teams"
                    && line["fields"]["reason"] == "authError"),
            "authError での保留取り消しがログに書かれていません（HTTP {status}）"
        );
    }
}

/// 録音前の確認に 60 秒答えが無ければ、確認を取り下げてポップアップを閉じ、録音しない（ノートも作らない）。
/// 取り下げたあとは「録音しない」や × と同じく同じ会議で確認を出し直さず、
/// 同じ会議へ別根拠が加わっても自動録音せず、別アプリの会議を挟んでも録音セッションが続いていれば再確認しない。
/// 20 秒以上 Active でなくなったあとの新しい通話や、自動検出のオフ→オンでは確認を出し直す。
// [POP-024][POP-028][MTG-011][MTG-019][MTG-070][MTG-072][MTG-074][MTG-075][MTG-077][MTG-078][MTG-079][MTG-138][MTG-140][MTG-149][LOG-046][LOG-047]
#[test]
fn capture_only_confirmation_withdraws_after_sixty_seconds_and_does_not_reconfirm_same_meeting() {
    use crate::meeting_watch::{
        expire_pending_confirm, expire_pending_confirm_at, CONFIRM_TIMEOUT_MS,
    };
    use kiroscribe_core::slack_log::SlackLineKind;

    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");
    let with_mic = discord_mic_observation();
    let slack_join = slack_with_discord_capture(SlackLineKind::Join, "active");
    let slack_leave = slack_with_discord_capture(SlackLineKind::Leave, "active");
    let mut t = 0_i64;

    // 1. 録音セッションだけの Discord が始まり、60 秒未満では取り下げず、60 秒で取り下げて閉じる
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("4 秒後に開始が確定する");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting_at(started, t);

    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    assert_eq!(confirm["app"], "Discord");
    let first_id = confirm["requestId"].as_u64().unwrap();
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());

    assert!(
        !expire_pending_confirm(h.app.handle(), t + CONFIRM_TIMEOUT_MS - 1),
        "60 秒未満では取り下げない"
    );
    assert_eq!(h.popup()["kind"], "confirmStart");
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .is_empty());

    t += CONFIRM_TIMEOUT_MS;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    assert!(
        expire_pending_confirm(h.app.handle(), t),
        "60 秒で取り下げる"
    );
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    let withdrawn = h.debug_log_events("meeting.auto_record.confirm_withdrawn");
    assert_eq!(withdrawn.len(), 1, "{withdrawn:?}");
    assert_eq!(withdrawn[0]["v"], 2);
    assert_eq!(withdrawn[0]["fields"]["requestId"], first_id);
    assert_eq!(withdrawn[0]["fields"]["reason"], "timeout");

    // すでに片づいたあとで時間がさらに進んでも、重複して取り下げない
    assert!(!expire_pending_confirm(h.app.handle(), t + 10_000));
    assert_eq!(
        h.debug_log_events("meeting.auto_record.confirm_withdrawn")
            .len(),
        1
    );

    // 取り下げのあとに遅れて「録音する」が届いても録音せず、捨てたことをログに書く
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": first_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_ignored")
        .iter()
        .any(|line| line["v"] == 2
            && line["fields"]["requestId"] == first_id
            && line["fields"]["reason"] == "staleRequest"));

    // 2. 同じ会議が続くあいだ（20 秒未満の非 Active を含む）は確認を出し直さない
    t += 4_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &inactive, t), None);
    t += 10_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.recording_state(), "idle");

    // 3. 60 秒の取り下げの後に同じ会議へ別根拠が加わっても、自動録音は始めない（MTG-140・MTG-079）
    t += 2_000;
    let cleared = observe_meeting(&h, &mut tracker, &with_mic, t).expect("CaptureOnlyCleared");
    assert_eq!(
        cleared,
        MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)
    );
    h.meeting_at(cleared, t);
    assert_eq!(
        h.recording_state(),
        "idle",
        "60 秒で取り下げた会議に別根拠が加わっても自動録音しない"
    );
    assert_eq!(h.popup(), Value::Null);
    assert!(note_ids(&h).is_empty());

    // ただし本体の capture_only は外れており、自動検出のオフ→オンでは通常の自動録音になる
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    let popup = wait_until(
        "オフ→オンで通常の自動録音が始まる",
        || {
            let popup = h.popup();
            (popup != Value::Null).then_some(popup)
        },
    );
    assert_eq!(popup["kind"], "recording");
    assert_eq!(h.recording_state(), "recording");
    h.ok("stop_recording", json!({}));
    t += DEFAULT_END_GRACE_MS;
    let ended = observe_meeting(&h, &mut tracker, &inactive, t).expect("20 秒後に終了");
    h.meeting_at(ended, t);
    h.ok("close_popup", json!({}));

    // 4. 60 秒で取り下げたあとに Slack ハドルへ切り替わり、Slack が終わっても Discord が Active のままなら確認を出し直さない
    t += 10_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let started = observe_meeting(&h, &mut tracker, &active, t).expect("Discord 開始");
    h.meeting_at(started, t);
    assert_eq!(h.popup()["kind"], "confirmStart");
    t += CONFIRM_TIMEOUT_MS;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    assert!(expire_pending_confirm(h.app.handle(), t));
    assert_eq!(h.popup(), Value::Null);

    t += 4_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &slack_join, t), None);
    t += 4_000;
    let ended_discord = observe_meeting(&h, &mut tracker, &slack_join, t).expect("Discord 終了");
    assert_eq!(ended_discord, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting_at(ended_discord, t);
    t += 2_000;
    let started_slack =
        observe_meeting(&h, &mut tracker, &slack_join, t).expect("Slack ハドル開始");
    h.meeting_at(started_slack, t);
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["app"], "Slack ハドル");

    t += 10_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &slack_leave, t), None);
    t += 4_000;
    let ended_slack = observe_meeting(&h, &mut tracker, &slack_leave, t).expect("Slack ハドル終了");
    h.meeting_at(ended_slack, t);
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(h.popup()["kind"], "stopped");

    t += 2_000;
    let resumed_discord = observe_meeting(&h, &mut tracker, &slack_leave, t).expect("Discord 再開");
    assert_eq!(
        resumed_discord,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting_at(resumed_discord, t);
    assert_eq!(
        h.popup()["kind"],
        "stopped",
        "60 秒で取り下げた Discord の確認を出し直している"
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(
        h.debug_log_events("meeting.auto_record.skipped")
            .iter()
            .any(|line| line["fields"]["app"] == "discord"
                && line["fields"]["reason"] == "confirmTimedOut"),
        "時間切れ抑止の見送り理由が confirmTimedOut として残る"
    );
    assert!(
        !h.debug_log_events("meeting.auto_record.skipped")
            .iter()
            .any(|line| line["fields"]["reason"] == "userDeclined"),
        "利用者が答えていないため userDeclined は書かない"
    );

    // 5. 同じ会議のあいだに自動検出をオフ→オンにすると抑止が片づき、確認を出し直して新たに 60 秒を数える
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    let reconfirmed = wait_until("オフ→オンで確認を出し直す", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let reconfirmed_id = reconfirmed["requestId"].as_u64().unwrap();
    let asked_at = h
        .app
        .state::<crate::meeting_watch::MeetingState>()
        .pending_confirm_asked_at()
        .expect("確認の開始時刻");
    assert!(!expire_pending_confirm_at(
        h.app.handle(),
        asked_at.offset(CONFIRM_TIMEOUT_MS - 1)
    ));
    assert!(expire_pending_confirm_at(
        h.app.handle(),
        asked_at.offset(CONFIRM_TIMEOUT_MS)
    ));
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == reconfirmed_id
            && line["fields"]["reason"] == "timeout"));

    // 6. 録音していないあいだの終了の猶予は 20 秒。20 秒以上 Active でなくなった後の新しい通話では再び確認を出す
    t += DEFAULT_END_GRACE_MS;
    let ended = observe_meeting(&h, &mut tracker, &inactive, t).expect("20 秒後に終了");
    h.meeting_at(ended, t);
    t += 4_000;
    assert_eq!(observe_meeting(&h, &mut tracker, &active, t), None);
    t += 4_000;
    let next_call = observe_meeting(&h, &mut tracker, &active, t).expect("新しい通話の開始");
    h.meeting_at(next_call, t);
    assert_eq!(
        h.popup()["kind"],
        "confirmStart",
        "20 秒以上途切れたあとの新しい通話では確認を出す"
    );
}

/// 答えの無い録音前の確認が、60 秒で 1 回だけ取り下げられていることを確かめる。
fn assert_confirm_timed_out(h: &Harness, request_id: u64) {
    assert_eq!(h.popup(), Value::Null);
    let withdrawn = h.debug_log_events("meeting.auto_record.confirm_withdrawn");
    assert_eq!(withdrawn.len(), 1, "{withdrawn:?}");
    assert_eq!(withdrawn[0]["fields"]["requestId"], request_id);
    assert_eq!(withdrawn[0]["fields"]["reason"], "timeout");
}

/// 確認を出して 60 秒の時点で処理キューに積む取り下げが、ポップアップを閉じる。
// [POP-024][MTG-074][MTG-149][LOG-046]
#[test]
fn queued_expiry_withdraws_the_confirmation_after_sixty_seconds() {
    use crate::meeting_watch::{expire_pending_confirm_queued, CONFIRM_TIMEOUT_MS};
    use kiroscribe_core::time::Moment;

    let h = Harness::new();
    let asked_at = 10_000;
    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        asked_at,
    );
    let request_id = h.popup()["requestId"].as_u64().unwrap();

    let before = asked_at + CONFIRM_TIMEOUT_MS - 1;
    expire_pending_confirm_queued(h.app.handle(), Moment::simulated(before, before));
    flush_meeting_queue(&h);
    assert_eq!(h.popup()["kind"], "confirmStart");

    let expired = asked_at + CONFIRM_TIMEOUT_MS;
    expire_pending_confirm_queued(h.app.handle(), Moment::simulated(expired, expired));
    flush_meeting_queue(&h);
    assert_confirm_timed_out(&h, request_id);
}

/// 検出の繰り返しの 1 回分が、60 秒答えの無い確認を取り下げる。
// [POP-024][MTG-074][MTG-149][LOG-046]
#[test]
fn a_detection_poll_withdraws_the_confirmation_after_sixty_seconds() {
    use crate::meeting_watch::{poll_once, Detector, CONFIRM_TIMEOUT_MS};
    use kiroscribe_core::time::Moment;

    let h = Harness::new();
    let asked_at = 10_000;
    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        asked_at,
    );
    let request_id = h.popup()["requestId"].as_u64().unwrap();

    // `meeting.txt` が無いので、この回は会議が見えず、新しい判定には進行中の会議も無い。
    let mut detector = Detector::new(None, String::new());
    let expired = asked_at + CONFIRM_TIMEOUT_MS;
    poll_once(
        h.app.handle(),
        &mut detector,
        Moment::simulated(expired, expired),
    );
    flush_meeting_queue(&h);
    assert_confirm_timed_out(&h, request_id);
}

/// ちょうど 60 秒の回に会議の終了が確定したときは、終了を時間切れより先に処理する。
// [POP-024][MTG-074][LOG-046]
#[test]
fn a_detection_poll_processes_the_meeting_end_before_the_confirmation_timeout() {
    use crate::meeting_watch::{poll_once, Detector, CONFIRM_TIMEOUT_MS};
    use kiroscribe_core::time::Moment;

    let h = Harness::new();
    let asked_at = 10_000;
    let mut detector = Detector::new(None, String::new());
    detector.tracker.end_grace_ms = DEFAULT_END_GRACE_MS;
    let active = discord_capture_observation("active");
    let confirming_since = asked_at - detector.tracker.start_confirm_ms;
    assert_eq!(
        detector.tracker.observe(&active, None, confirming_since),
        None
    );
    let started = detector
        .tracker
        .observe(&active, None, asked_at)
        .expect("会議の開始");
    assert_eq!(
        started,
        MeetingEvent::started_capture_only(MeetingApp::Discord)
    );
    h.meeting_at(started, asked_at);
    let request_id = h.popup()["requestId"].as_u64().unwrap();

    // 最後に会議が見えた時刻を、終了の猶予が 60 秒の回で切れる時刻にする。
    let expired = asked_at + CONFIRM_TIMEOUT_MS;
    let last_seen = expired - DEFAULT_END_GRACE_MS;
    assert_eq!(detector.tracker.observe(&active, None, last_seen), None);
    poll_once(
        h.app.handle(),
        &mut detector,
        Moment::simulated(expired, expired),
    );
    flush_meeting_queue(&h);

    assert_eq!(h.popup(), Value::Null);
    let withdrawn = h.debug_log_events("meeting.auto_record.confirm_withdrawn");
    assert_eq!(withdrawn.len(), 1, "{withdrawn:?}");
    assert_eq!(withdrawn[0]["fields"]["requestId"], request_id);
    assert_eq!(withdrawn[0]["fields"]["reason"], "meetingEnded");
}

/// 60 秒より前に答えたとき・既存の取り下げ条件が先に起きたとき・仕上げ中に保留して後から確認を出したときは、
/// 60 秒の取り下げより元の動きが先に効き、確認を出した時点から 60 秒を数える。
// [POP-024][POP-025][POP-026][MTG-013][MTG-073][MTG-074][LOG-046]
#[test]
fn capture_only_confirmation_respects_earlier_answers_and_existing_withdrawals_before_timeout() {
    use crate::meeting_watch::{
        expire_pending_confirm, expire_pending_confirm_at, expire_pending_confirm_queued,
        CONFIRM_TIMEOUT_MS,
    };

    let h = Harness::new();

    // 1. 60 秒より前に「録音する」と答えたときは録音が始まり、60 秒を過ぎても取り下げや停止は起きない
    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        10_000,
    );
    let accept_id = h.popup()["requestId"].as_u64().unwrap();
    assert!(!expire_pending_confirm(
        h.app.handle(),
        10_000 + CONFIRM_TIMEOUT_MS - 1
    ));
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": accept_id, "record": true }),
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["kind"], "recording");
    assert!(!expire_pending_confirm(
        h.app.handle(),
        10_000 + CONFIRM_TIMEOUT_MS
    ));
    assert_eq!(h.recording_state(), "recording");
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .is_empty());
    h.meeting_at(
        MeetingEvent::Ended(MeetingApp::Discord),
        10_000 + CONFIRM_TIMEOUT_MS + 5_000,
    );
    assert_eq!(h.recording_state(), "idle");
    h.ok("close_popup", json!({}));

    // 2. 60 秒より前に「録音しない」と答えたときは、60 秒を過ぎても timeout を記録しない
    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        100_000,
    );
    let decline_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok(
        "answer_meeting_confirm",
        json!({ "requestId": decline_id, "record": false }),
    );
    assert_eq!(h.popup(), Value::Null);
    assert!(!expire_pending_confirm(
        h.app.handle(),
        100_000 + CONFIRM_TIMEOUT_MS
    ));
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .is_empty());
    h.meeting_at(
        MeetingEvent::Ended(MeetingApp::Discord),
        100_000 + CONFIRM_TIMEOUT_MS,
    );

    // 3. ちょうど 60 秒の回に同じ会議へ別根拠が加わったときは、CaptureOnlyCleared が先に効いて自動録音する
    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        200_000,
    );
    let upgrade_id = h.popup()["requestId"].as_u64().unwrap();
    h.submit_meeting(MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord));
    let now = 200_000 + CONFIRM_TIMEOUT_MS;
    expire_pending_confirm_queued(
        h.app.handle(),
        kiroscribe_core::time::Moment::simulated(now, now),
    );
    flush_meeting_queue(&h);
    assert_eq!(
        h.recording_state(),
        "recording",
        "同じ回の CaptureOnlyCleared が先に効く"
    );
    assert_eq!(h.popup()["kind"], "recording");
    let withdrawn = h.debug_log_events("meeting.auto_record.confirm_withdrawn");
    assert!(withdrawn
        .iter()
        .any(|line| line["fields"]["requestId"] == upgrade_id
            && line["fields"]["reason"] == "captureOnlyCleared"));
    assert!(!withdrawn
        .iter()
        .any(|line| line["fields"]["requestId"] == upgrade_id
            && line["fields"]["reason"] == "timeout"));
    h.meeting_at(
        MeetingEvent::Ended(MeetingApp::Discord),
        200_000 + CONFIRM_TIMEOUT_MS + 5_000,
    );
    assert_eq!(h.recording_state(), "idle");
    h.ok("close_popup", json!({}));

    // 4. ちょうど 60 秒の回に会議が終わったときは、MeetingEnded が先に効き、再確認の抑止も付けない
    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        300_000,
    );
    let ended_id = h.popup()["requestId"].as_u64().unwrap();
    h.submit_meeting(MeetingEvent::Ended(MeetingApp::Discord));
    let now = 300_000 + CONFIRM_TIMEOUT_MS;
    expire_pending_confirm_queued(
        h.app.handle(),
        kiroscribe_core::time::Moment::simulated(now, now),
    );
    flush_meeting_queue(&h);
    assert_eq!(h.popup(), Value::Null);
    let withdrawn = h.debug_log_events("meeting.auto_record.confirm_withdrawn");
    assert!(withdrawn
        .iter()
        .any(|line| line["fields"]["requestId"] == ended_id
            && line["fields"]["reason"] == "meetingEnded"));
    assert!(!withdrawn.iter().any(
        |line| line["fields"]["requestId"] == ended_id && line["fields"]["reason"] == "timeout"
    ));
    assert!(
        h.app
            .state::<crate::meeting_watch::MeetingState>()
            .capture_confirm_suppression_reason(MeetingApp::Discord)
            .is_none(),
        "MeetingEnded で取り下げた確認に抑止が付いている"
    );

    // 5. 仕上げ中に保留されて仕上げ後に確認を出したときは、確認を出した時点から 60 秒を数える
    let manual = h.note("仕上げ待ち", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(900);
    let sent = h.transcriptions().len();
    wait_until("仕上げ待ち用の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });

    h.submit_meeting(MeetingEvent::started_capture_only(MeetingApp::Teams));
    flush_meeting_queue(&h);
    assert_eq!(h.popup(), Value::Null, "仕上げ中は確認を出さない");
    stopping.join().unwrap().unwrap();
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

    let deferred_confirm = wait_until("仕上げ後の確認ポップアップ", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let deferred_id = deferred_confirm["requestId"].as_u64().unwrap();
    let asked_at = h
        .app
        .state::<crate::meeting_watch::MeetingState>()
        .pending_confirm_asked_at()
        .expect("確認を出した時刻");
    assert!(!expire_pending_confirm_at(
        h.app.handle(),
        asked_at.offset(CONFIRM_TIMEOUT_MS - 1)
    ));
    assert_eq!(h.popup()["kind"], "confirmStart");
    assert!(expire_pending_confirm_at(
        h.app.handle(),
        asked_at.offset(CONFIRM_TIMEOUT_MS)
    ));
    assert_eq!(h.popup(), Value::Null);
    assert!(h
        .debug_log_events("meeting.auto_record.confirm_withdrawn")
        .iter()
        .any(|line| line["fields"]["requestId"] == deferred_id
            && line["fields"]["reason"] == "timeout"));
}

/// 60 秒で録音前の確認を取り下げてポップアップが閉じると、
/// 止まっていた拡張機能が無いブラウザの知らせ（MTG-203）と、アプリの自動更新の条件（UPD-022）が再開する。
// [POP-024][MTG-203][UPD-022]
#[test]
fn confirm_timeout_resumes_browser_extension_notice_and_auto_update() {
    use crate::meeting_watch::{
        expire_pending_confirm, extension_notice_allowed, CONFIRM_TIMEOUT_MS,
    };
    use crate::update::{auto_install_input, AutoInstallInput};
    use kiroscribe_core::browser_signals::{BrowserView, ExtensionNotices};

    let h = Harness::new();
    let background = h.app.state::<crate::background::BackgroundState>();
    let mut notices = ExtensionNotices::default();
    let mic_exes = ["chrome.exe"];
    let empty_browser = BrowserView::default();

    h.meeting_at(
        MeetingEvent::started_capture_only(MeetingApp::Discord),
        4_000,
    );
    assert_eq!(h.popup()["kind"], "confirmStart");
    assert!(background.confirming_meeting());
    assert!(!extension_notice_allowed(h.app.handle()));
    assert!(
        notices
            .next(&mic_exes, &empty_browser, || extension_notice_allowed(
                h.app.handle()
            ))
            .is_none(),
        "確認を出している間はブラウザの知らせを出さない"
    );

    let (input_before, _) = tauri::async_runtime::block_on(auto_install_input(h.app.handle()));
    assert!(
        input_before.popup_open,
        "確認のポップアップが出ている間は popup_open が真"
    );
    let decision_before = AutoInstallInput {
        has_update: true,
        auto_update: true,
        downloaded: true,
        window_visible: Some(false),
        ..input_before
    }
    .decide();
    assert!(!decision_before.install);
    assert_eq!(decision_before.reason, "popupOpen");

    // 60 秒答えが無いので確認を取り下げてポップアップを閉じる
    let closes_before = background.popup_close_count();
    assert!(expire_pending_confirm(
        h.app.handle(),
        4_000 + CONFIRM_TIMEOUT_MS
    ));
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(
        background.popup_close_count(),
        closes_before + 1,
        "確認を取り下げたときにポップアップのウィンドウを閉じる"
    );
    assert!(!background.confirming_meeting());
    assert!(extension_notice_allowed(h.app.handle()));

    // 確認中に抑えていたブラウザの知らせは 1 回に数えられておらず、閉じたあとに再開する
    let notice = notices
        .next(&mic_exes, &empty_browser, || {
            extension_notice_allowed(h.app.handle())
        })
        .expect("確認が閉じたらブラウザの知らせが再開する");
    assert_eq!(notice.label, "Chrome");

    // ポップアップのウィンドウが閉じた状態では popup_open が偽になり、ほかの条件がそろえば自動更新が再開する
    // （MockRuntime はイベントループを回さず window.close() 後も webview_windows から除かないため、
    // ウィンドウを閉じた後の状態を別インスタンスで確かめる）
    let (closed_app, _main) =
        super::super::mock_app(&format!("{}/update/latest.json", h.fixture.server_uri));
    let (input_after, _) = tauri::async_runtime::block_on(auto_install_input(closed_app.handle()));
    assert!(
        !input_after.popup_open,
        "ポップアップが閉じていれば popup_open が偽になる"
    );
    let decision_after = AutoInstallInput {
        has_update: true,
        auto_update: true,
        downloaded: true,
        window_visible: Some(false),
        ..input_after
    }
    .decide();
    assert!(decision_after.install);
    assert_eq!(decision_after.reason, "ready");
}
