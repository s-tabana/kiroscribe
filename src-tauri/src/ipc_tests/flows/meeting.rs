//! 会議の自動検出: 確定した開始・終了を受けたときの、ノートの作成・録音・ポップアップ。
//! 検出そのもの（マイクの使用状況と拡張機能の通知からの判定、開始・終了の確定）は kiroscribe-core のテストにある。

use std::time::Duration;

use kiroscribe_core::meetings::{
    CaptureSignal, CaptureSnap, MeetingApp, MeetingEvent, MeetingTracker, MicUser, Observation,
    CAPTURE_ONLY_END_GRACE_MS, DEFAULT_END_GRACE_MS,
};
use serde_json::{json, Value};
use tauri::Manager;

use super::super::fixture::{wait_until, Harness};

fn popup_kinds(h: &Harness) -> Vec<Value> {
    h.events("meeting-popup").iter().map(|popup| popup["kind"].clone()).collect()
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
    assert!(day.split('/').count() == 2 && day.split('/').all(|part| part.parse::<u8>().is_ok()), "{title}");
    assert!(time.len() == 5 && time.split(':').all(|part| part.len() == 2 && part.parse::<u8>().is_ok()), "{title}");
    let note_id = created[0]["id"].as_str().unwrap().to_string();
    assert_eq!(note_ids(&h), std::slice::from_ref(&note_id));

    // 録音と文字起こしが始まり、ポップアップで知らせる
    let status = h.ok("get_recording_status", json!({}));
    assert_eq!((&status["state"], &status["noteId"]), (&json!("recording"), &json!(note_id)));
    assert_eq!(h.popup(), json!({ "kind": "recording", "app": "Zoom", "noteId": note_id, "title": title }));
    wait_until("会議の文字起こし", || (!h.segments(&note_id).is_empty()).then_some(()));

    // 別のアプリの会議の終了では止めない
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));
    assert_eq!(h.recording_state(), "recording");

    // 会議の終了: 「仕上げ中」を知らせて止め、残りの文字起こしが終わったら「停止」を知らせる
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(popup_kinds(&h), [json!("recording"), json!("finishing"), json!("stopped")]);
    assert_eq!(h.popup(), json!({ "kind": "stopped", "app": "Zoom", "noteId": note_id, "title": title }));
    let states: Vec<Value> = h.events("recording-status").iter().map(|status| status["state"].clone()).collect();
    assert_eq!(states, [json!("recording"), json!("finishing"), json!("idle")]);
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
    assert_eq!(h.request_count(), 0, "会議の検出のために、外部と通信している");

    // 会議の途中でオフにしても、自動で始めて続いている録音は、会議の終了で止まる
    h.save_settings(|settings| settings.auto_record_meetings = true);
    h.meeting(MeetingEvent::started(MeetingApp::Discord));
    assert_eq!(h.recording_state(), "recording");
    h.save_settings(|settings| settings.auto_record_meetings = false);
    assert_eq!(h.recording_state(), "recording", "オフにしただけでは止めない");
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(h.popup()["kind"], "stopped");
}

/// すでに録音しているときは、会議の開始を検出しても何もしない。手動の録音は、会議が終わっても止めない。
// [MTG-013][MTG-017]
#[test]
fn a_recording_in_progress_is_left_alone() {
    let h = Harness::new();
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));

    h.meeting(MeetingEvent::started(MeetingApp::SlackHuddle));
    assert_eq!(note_ids(&h), std::slice::from_ref(&manual), "会議のノートを作っている");
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.ok("get_recording_status", json!({}))["noteId"], manual.as_str());

    // 手動の録音は、会議が終わっても続く
    h.meeting(MeetingEvent::Ended(MeetingApp::SlackHuddle));
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup(), Value::Null);

    // 停止後の仕上げ中に始まった会議も、録音しない
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    wait_until("文字起こし中の発話", || (!h.transcriptions().is_empty()).then_some(()));
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || (h.recording_state() == "finishing").then_some(()));
    h.meeting(MeetingEvent::started(MeetingApp::Teams));
    assert_eq!(note_ids(&h), std::slice::from_ref(&manual));
    assert_eq!(h.popup(), Value::Null);
    stopping.join().unwrap().unwrap();
    assert_eq!(h.recording_state(), "idle");
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

    // 自動で始めた録音を利用者が先に止めていたら、会議が終わっても何もしない
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "recording");
    h.ok("stop_recording", json!({}));
    let manual_again = h.note("会議のあとの手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual_again }));
    h.clear_events();
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(h.ok("get_recording_status", json!({}))["noteId"], manual_again.as_str(), "手動の録音を止めている");
    assert!(h.events("meeting-popup").is_empty(), "会議の終了を知らせている");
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
    assert!(note_ids(&h).is_empty(), "録音できないのにノートを作っている");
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
    let popup = wait_until("ポップアップでの知らせ", || Some(h.popup()).filter(|popup| popup["kind"] == "error"));
    assert_eq!(popup["app"], "Google Meet");
    let message = popup["message"].as_str().unwrap();
    assert!(message.starts_with("文字起こしを停止しました。API キーを確認してください（"), "{message}");
    wait_until("録音の停止", || (h.recording_state() == "idle").then_some(()));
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
    h.ok("update_note", json!({ "id": note_id, "patch": { "title": "顧客との打ち合わせ" } }));

    // メインウィンドウの「停止」と同じコマンド
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
    let stopped = json!({ "kind": "stopped", "app": "Zoom", "noteId": note_id, "title": "顧客との打ち合わせ" });
    assert_eq!(h.popup(), stopped, "ポップアップが録音中の表示のまま残っている");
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
    assert_eq!((&popup["kind"], &popup["app"]), (&json!("error"), &json!("Zoom")));
    assert!(popup["message"].as_str().unwrap().contains(reason), "{popup}");
    assert!(note_ids(&h).is_empty(), "録音できなかった会議の、空のノートが残っている");
    assert!(h.events("note-created").is_empty(), "消すノートを、画面の一覧に加えている");
    assert_eq!(h.recording_state(), "idle");

    // マイクが使えるようになれば、次の会議は録音できる
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(note_ids(&h).len(), 1);
    assert_eq!(h.events("note-created").len(), 1);
}

/// 自動検出をオンにした時点で会議中なら、その会議の録音を始める。利用者が録音を止めたあとは、勝手に始め直さない。
// [MTG-019]
#[test]
fn turning_automatic_recording_on_during_a_meeting_starts_recording() {
    let h = Harness::new();
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert_eq!(h.recording_state(), "idle");

    // 会議の途中でオンにする → その会議の録音が始まる
    h.save_settings(|settings| settings.auto_record_meetings = true);
    wait_until("会議の録音の開始", || (h.recording_state() == "recording").then_some(()));
    let popup = wait_until("ポップアップでの知らせ", || Some(h.popup()).filter(|popup| popup["kind"] == "recording"));
    assert_eq!(popup["app"], "Google Meet");
    assert_eq!(note_ids(&h).len(), 1);
    assert!(h.events("note-created")[0]["title"].as_str().unwrap().starts_with("Google Meet "));

    // 自動で始めた録音を利用者が止めたあとは、同じ会議が続いていても、設定を保存し直しても、始め直さない
    h.ok("stop_recording", json!({}));
    h.save_settings(|settings| settings.my_name = "田中".into());
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(h.recording_state(), "idle", "止めた録音を、勝手に始め直している");
    assert_eq!(note_ids(&h).len(), 1);

    // 手動の録音を止めたあとも、続いている会議を勝手に録音し始めない
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    h.ok("stop_recording", json!({}));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(h.recording_state(), "idle", "手動の録音を止めた直後に、会議の録音を始めている");
    assert_eq!(note_ids(&h).len(), 2);

    // オフにしてオンにし直すと（利用者が、いまの会議を録音したいと示した）、録音を始める
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    wait_until("会議の録音の開始", || (h.recording_state() == "recording").then_some(()));
    assert_eq!(note_ids(&h).len(), 3);
    h.ok("stop_recording", json!({}));

    // 会議が終わったあとでオンにしても、何も始めない
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    h.save_settings(|settings| settings.auto_record_meetings = false);
    h.save_settings(|settings| settings.auto_record_meetings = true);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(note_ids(&h).len(), 3);
}

/// 会議が終わってすぐ別のアプリの会議が始まったら、前の録音を止めて、新しいノートで録音を始める。
/// 前の録音の仕上げ（残りの文字起こし）に時間がかかっていても、次の会議の録音を取りこぼさない。
// [MTG-010]
#[test]
fn a_meeting_in_another_app_is_recorded_into_a_new_note() {
    let h = Harness::new();
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    let first = note_ids(&h)[0].clone();
    wait_until("最初の会議の文字起こし", || (!h.segments(&first).is_empty()).then_some(()));

    // 会議の検出は、前の会議の終了と、次の会議の開始を、続けて知らせる。前の録音の仕上げには時間がかかる
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    h.submit_meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));
    h.submit_meeting(MeetingEvent::started(MeetingApp::Zoom));

    let second = wait_until("次の会議のノート", || note_ids(&h).into_iter().find(|id| *id != first));
    wait_until("次の会議の録音", || {
        let status = h.ok("get_recording_status", json!({}));
        (status["state"] == "recording" && status["noteId"] == second.as_str()).then_some(())
    });
    assert_eq!(note_ids(&h), [second.clone(), first.clone()], "会議ごとに、別のノートに分ける");
    let titles: Vec<String> = h
        .events("note-created")
        .iter()
        .map(|note| note["title"].as_str().unwrap().split(' ').next().unwrap().to_string())
        .collect();
    assert_eq!(titles, ["Google", "Zoom"]);
    // 前の録音は、仕上げまで終わっている（順に処理している）
    assert_eq!(
        popup_kinds(&h),
        [json!("recording"), json!("finishing"), json!("stopped"), json!("recording")]
    );
    assert_eq!(h.popup()["app"], "Zoom");
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;

    // 新しい会議の発話は、新しいノートにだけ入る
    let known = h.segments(&first).len();
    wait_until("次の会議の文字起こし", || (!h.segments(&second).is_empty()).then_some(()));
    assert_eq!(h.segments(&first).len(), known, "次の会議の発話が、前の会議のノートに入っている");
    h.meeting(MeetingEvent::Ended(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "idle");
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

/// 録音セッションだけを根拠にした Discord の一連の流れ:
/// 参加 → 確認 → 録音開始、5 分未満のミュート → 録音が続く、退出 → 5 分後に録音停止。
// [MTG-008][MTG-011][MTG-016][MTG-064][POP-016]
#[test]
fn capture_only_discord_confirms_continues_through_short_mute_and_stops_after_five_minutes() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");

    // 通話の外（Inactive）では何も起きない
    assert_eq!(tracker.observe(&inactive, None, 0), None);
    assert_eq!(h.popup(), Value::Null);
    assert!(note_ids(&h).is_empty());

    // 参加: 4 秒続けて Active になると開始が確定するが、録音は始めず確認のポップアップだけ出す
    assert_eq!(tracker.observe(&active, None, 10_000), None);
    let started = tracker
        .observe(&active, None, 14_000)
        .expect("4 秒後に開始が確定する");
    assert_eq!(started, MeetingEvent::started_capture_only(MeetingApp::Discord));
    h.meeting(started);

    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    assert_eq!(confirm["app"], "Discord");
    let request_id = confirm["requestId"].as_u64().unwrap();
    assert_eq!(h.recording_state(), "idle", "確認に答える前に録音を始めている");
    assert!(note_ids(&h).is_empty(), "確認に答える前にノートを作っている");
    assert!(h.events("note-created").is_empty());

    // 確認で「録音する」を選ぶと、ノートを作って録音と文字起こしを始める
    assert_eq!(
        h.ok("answer_meeting_confirm", json!({ "requestId": request_id, "record": true })),
        Value::Null
    );
    assert_eq!(note_ids(&h).len(), 1);
    let note_id = note_ids(&h)[0].clone();
    assert!(h.events("note-created")[0]["title"].as_str().unwrap().starts_with("Discord "));
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(h.popup()["kind"], "recording");
    assert_eq!(h.popup()["noteId"], note_id.as_str());
    wait_until("Discord の文字起こし", || (!h.segments(&note_id).is_empty()).then_some(()));

    // 同じ確認への重複した答えは、新しいノートを作らない
    assert_eq!(
        h.ok("answer_meeting_confirm", json!({ "requestId": request_id, "record": true })),
        Value::Null
    );
    assert_eq!(note_ids(&h).len(), 1);

    // ミュート（5 分未満: 4 分 58 秒間 Inactive）→ 20 秒を過ぎても録音が続く
    assert_eq!(tracker.observe(&active, None, 20_000), None);
    assert_eq!(tracker.observe(&inactive, None, 20_000 + DEFAULT_END_GRACE_MS), None);
    assert_eq!(
        tracker.observe(&inactive, None, 20_000 + CAPTURE_ONLY_END_GRACE_MS - 2_000),
        None
    );
    assert_eq!(h.recording_state(), "recording", "5 分未満のミュートで録音が止まった");

    // ミュート解除で Active に戻る → 引き続き録音中
    let resumed_at = 20_000 + CAPTURE_ONLY_END_GRACE_MS - 1_000;
    assert_eq!(tracker.observe(&active, None, resumed_at), None);
    assert_eq!(h.recording_state(), "recording");

    // 退出: 5 分未満は録音が続き、5 分後に終了が確定して録音が止まる
    assert_eq!(
        tracker.observe(&inactive, None, resumed_at + DEFAULT_END_GRACE_MS),
        None
    );
    assert_eq!(
        tracker.observe(&inactive, None, resumed_at + CAPTURE_ONLY_END_GRACE_MS - 2_000),
        None
    );
    assert_eq!(h.recording_state(), "recording");
    let ended = tracker
        .observe(&inactive, None, resumed_at + CAPTURE_ONLY_END_GRACE_MS)
        .expect("5 分後に終了が確定する");
    assert_eq!(ended, MeetingEvent::Ended(MeetingApp::Discord));
    h.meeting(ended);

    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        popup_kinds(&h),
        [json!("confirmStart"), json!("recording"), json!("finishing"), json!("stopped")]
    );
    assert_eq!(h.popup()["noteId"], note_id.as_str());
    assert_eq!(
        h.debug_log_events("recording.stopping").last().unwrap()["fields"]["reason"],
        "meetingEnded"
    );
}

/// 通話の外の入力の確認（マイクテスト）で 4 秒以上 Active になっても、確認が出るだけで答えなければ録音しない。
/// 5 分後に終了が確定すると確認を取り下げ、その後に遅れて答えが届いても録音しない。
// [MTG-011][MTG-064][POP-016]
#[test]
fn unanswered_capture_only_confirmation_never_records_and_withdraws_on_end() {
    let h = Harness::new();
    let mut tracker = MeetingTracker::default();
    let active = discord_capture_observation("active");
    let inactive = discord_capture_observation("inactive");

    assert_eq!(tracker.observe(&active, None, 0), None);
    let started = tracker.observe(&active, None, 4_000).expect("4 秒で検出");
    assert_eq!(started, MeetingEvent::started_capture_only(MeetingApp::Discord));
    h.meeting(started);

    let confirm = h.popup();
    assert_eq!(confirm["kind"], "confirmStart");
    let request_id = confirm["requestId"].as_u64().unwrap();
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());

    // 入力の確認を止めたあと答えずに待つ: 録音せず、5 分後に確認を取り下げる
    assert_eq!(tracker.observe(&active, None, 8_000), None);
    assert_eq!(
        tracker.observe(&inactive, None, 8_000 + CAPTURE_ONLY_END_GRACE_MS - 2_000),
        None
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert_eq!(h.request_count(), 0);

    let ended = tracker
        .observe(&inactive, None, 8_000 + CAPTURE_ONLY_END_GRACE_MS)
        .expect("5 分後に終了");
    h.meeting(ended);
    assert_eq!(h.popup(), Value::Null, "会議の終了で確認のポップアップを取り下げる");
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());

    // 取り下げたあとに遅れて「録音する」が届いても、録音しない
    assert_eq!(
        h.ok("answer_meeting_confirm", json!({ "requestId": request_id, "record": true })),
        Value::Null
    );
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert_eq!(h.popup(), Value::Null);
}

/// 録音前の確認で「録音しない」や × を選んだとき、設定をオフにしたとき、手動の録音が始まったときは、
/// 録音せず確認を片づける。自動検出をオフからオンにしたときも、録音セッションだけの会議なら確認を出す。
// [MTG-011][MTG-019][POP-016][LOG-005]
#[test]
fn capture_only_confirmation_handles_decline_close_toggle_and_manual_recording() {
    let h = Harness::new();

    // 「録音しない」: 録音せず、ポップアップを閉じ、理由をログに書く
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let declined_id = h.popup()["requestId"].as_u64().unwrap();
    h.ok("answer_meeting_confirm", json!({ "requestId": declined_id, "record": false }));
    assert_eq!(h.popup(), Value::Null);
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    assert!(
        h.debug_log_events("meeting.auto_record.skipped")
            .iter()
            .any(|line| line["fields"]["reason"] == "userDeclined")
    );
    // 同じ会議が続いている間に別の設定を保存しても、確認は出し直さない
    h.save_settings(|settings| settings.my_name = "佐藤".into());
    std::thread::sleep(Duration::from_millis(200));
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
    h.ok("answer_meeting_confirm", json!({ "requestId": closed_id, "record": true }));
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());

    // トレイのメニューでオフ→オンにしたときも同じ確認が出る。さらにオフにすると確認を取り下げる
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    let confirm = wait_until("トレイのオフ→オンで確認が出る", || {
        let popup = h.popup();
        (popup["kind"] == "confirmStart").then_some(popup)
    });
    let disabled_id = confirm["requestId"].as_u64().unwrap();
    crate::background::toggle_auto_record(h.app.handle()).unwrap();
    wait_until("オフで確認を取り下げる", || (h.popup() == Value::Null).then_some(()));
    h.ok("answer_meeting_confirm", json!({ "requestId": disabled_id, "record": true }));
    assert_eq!(h.recording_state(), "idle");
    assert!(note_ids(&h).is_empty());
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));

    // 手動の録音が始まると確認を取り下げ、手動の録音を邪魔しない
    h.save_settings(|settings| settings.auto_record_meetings = true);
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let manual_race_id = h.popup()["requestId"].as_u64().unwrap();
    let manual = h.note("手動の録音", "");
    h.ok("start_recording", json!({ "noteId": manual }));
    assert_eq!(h.popup(), Value::Null);
    h.ok("answer_meeting_confirm", json!({ "requestId": manual_race_id, "record": true }));
    assert_eq!(h.ok("get_recording_status", json!({}))["noteId"], manual.as_str());
    assert_eq!(note_ids(&h), std::slice::from_ref(&manual));
    h.ok("stop_recording", json!({}));
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));
}

/// 録音前の確認で「録音する」を選んだあと録音を始められなかったときは、空のノートを消してエラーを知らせる。
/// 確認のあいだに API キーが消えたときもノートを作らずエラーを知らせる。
// [MTG-014][MTG-015][POP-016]
#[test]
fn capture_only_confirmation_cleans_up_on_start_failure_and_missing_key() {
    let h = Harness::new();
    let reason = "マイクが見つかりません。接続と Windows のプライバシー設定（マイクへのアクセス）を確認してください";
    std::fs::write(h.fixture.file("mic-error.txt"), reason).unwrap();

    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let id = h.popup()["requestId"].as_u64().unwrap();
    h.ok("answer_meeting_confirm", json!({ "requestId": id, "record": true }));
    assert_eq!(h.popup()["kind"], "error");
    assert!(h.popup()["message"].as_str().unwrap().contains(reason));
    assert!(note_ids(&h).is_empty(), "録音できなかった空のノートが残っている");
    assert!(h.events("note-created").is_empty());
    assert_eq!(h.recording_state(), "idle");
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    h.meeting(MeetingEvent::Ended(MeetingApp::Discord));

    // 確認を出したあとに API キーを削除して「録音する」を押す
    h.meeting(MeetingEvent::started_capture_only(MeetingApp::Discord));
    let id = h.popup()["requestId"].as_u64().unwrap();
    h.ok("set_api_key", json!({ "provider": "openai", "value": "" }));
    h.ok("answer_meeting_confirm", json!({ "requestId": id, "record": true }));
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

/// 録音前の確認を出しているあいだは、拡張機能が無いブラウザの知らせを抑える。
// [MTG-048][POP-016]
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
