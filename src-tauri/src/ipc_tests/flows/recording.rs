//! 録音のコマンド（開始・一時停止・再開・停止）と、設定・API キーとの関わり。

use std::time::Duration;

use kiroscribe_core::secrets::Provider;
use kiroscribe_core::time::now_ms;
use serde_json::{json, Value};
use wiremock::Request;

use super::super::fixture::{wait_until, Harness, ANTHROPIC_KEY, OPENAI_KEY, TRANSCRIPT};

/// multipart/form-data の中の、文字の項目の値。
fn field(request: &Request, name: &str) -> Option<String> {
    let body = String::from_utf8_lossy(&request.body);
    let start = body.find(&format!("name=\"{name}\"\r\n\r\n"))? + name.len() + 11;
    Some(
        body[start..]
            .split("\r\n")
            .next()
            .unwrap_or_default()
            .to_string(),
    )
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// 録音の一連の操作と、してはいけない操作の断り方。
// [REC-001][REC-003][REC-004][REC-005][REC-006][REC-007][REC-008][REC-009][REC-010][NOTE-016]
#[test]
fn recording_lifecycle_through_the_commands() {
    let h = Harness::new();
    let note = h.note("週次定例", "");
    let other = h.note("別のノート", "");

    // 録音していないとき: 停止はエラーにせず今の状態を返す。一時停止・再開は断る
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
    assert_eq!(
        h.call("pause_recording", json!({})).unwrap_err(),
        "録音していません"
    );
    assert_eq!(
        h.call("resume_recording", json!({})).unwrap_err(),
        "録音していません"
    );
    // 存在しないノートでは始められない
    let missing = h
        .call("start_recording", json!({ "noteId": "no-such-note" }))
        .unwrap_err();
    assert_eq!(missing, "ノートが見つかりません: no-such-note");
    assert_eq!(h.recording_state(), "idle");

    // 開始: 自分と相手の音源を取り込み、録音中になる
    let before_start = now_ms();
    let started = h.ok("start_recording", json!({ "noteId": note }));
    assert_eq!(started["state"], "recording");
    assert_eq!(started["noteId"], note.as_str());
    assert_eq!(started["sources"], json!(["me", "them"]));
    assert_eq!(started["elapsedMs"], 0);
    let running_since = started["runningSince"]
        .as_i64()
        .expect("録音中は、区間の開始時刻がある");
    assert!(running_since >= before_start);
    assert_eq!(
        h.events("recording-status").last().unwrap()["state"],
        "recording"
    );

    // 同じノートでもう一度開始しても、二重には始まらない。別のノートでは始められない
    let again = h.ok("start_recording", json!({ "noteId": note }));
    assert_eq!(
        again["runningSince"], running_since,
        "録音を始め直していない"
    );
    assert_eq!(again["sources"], json!(["me", "them"]));
    let refused = h
        .call("start_recording", json!({ "noteId": other }))
        .unwrap_err();
    assert_eq!(
        refused,
        "別のノートで録音中です。先にそちらの録音を停止してください"
    );
    // 録音中のノートは削除できない
    let refused = h.call("delete_note", json!({ "id": note })).unwrap_err();
    assert_eq!(
        refused,
        "録音中のノートは削除できません。先に録音を停止してください"
    );
    assert_eq!(h.ok("get_note", json!({ "id": note }))["id"], note.as_str());

    wait_until("最初の発話の文字起こし", || {
        (!h.segments(&note).is_empty()).then_some(())
    });
    assert!(h.segments(&note)[0]["text"]
        .as_str()
        .unwrap()
        .starts_with(TRANSCRIPT));

    // 一時停止: 経過時間が止まり、一時停止中の音声はどこにも送らない
    let paused = h.ok("pause_recording", json!({}));
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["runningSince"], Value::Null);
    let elapsed = paused["elapsedMs"].as_i64().unwrap();
    assert!(elapsed > 0, "一時停止までの録音時間が残る");
    let paused_again = h.ok("pause_recording", json!({}));
    assert_eq!(
        (&paused_again["state"], &paused_again["elapsedMs"]),
        (&json!("paused"), &json!(elapsed))
    );
    std::thread::sleep(Duration::from_millis(1500)); // 一時停止した時点までの発話が送られ終わるまで
    let sent_before = h.transcriptions().len();
    // 模擬の音声は実時間で届き、一時停止中の音声は捨てるだけで知らせが無いため、処理の完了を知る手段がない。
    // そのため、模擬の音声の発話 1 回ぶんより長い固定の時間を待つ
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(
        h.transcriptions().len(),
        sent_before,
        "一時停止中の音声を送っている"
    );

    // 再開: 経過時間は一時停止していた時間を除いて続きから。再開後の発話には、再開後の時刻が付く
    let resumed_at = now_ms();
    let resumed = h.ok("resume_recording", json!({}));
    assert_eq!(resumed["state"], "recording");
    assert_eq!(resumed["elapsedMs"], elapsed);
    assert!(resumed["runningSince"].as_i64().unwrap() >= resumed_at);
    let resumed_again = h.ok("resume_recording", json!({}));
    assert_eq!(
        resumed_again["runningSince"], resumed["runningSince"],
        "録音中の再開では何も変わらない"
    );
    let known = h.segments(&note).len();
    let fresh = wait_until("再開後の自分の発話", || {
        h.segments(&note)
            .into_iter()
            .skip(known)
            .find(|segment| segment["speaker"] == "me")
    });
    assert!(
        fresh["startedAt"].as_i64().unwrap() >= resumed_at - 400,
        "再開後の発話に、一時停止中の時刻が付いている: {fresh}"
    );

    // 停止: 話している途中の発話も文字起こしに回し、終わるまで「仕上げ中」になる
    // （自分の発話が区切られた直後から 1.2 秒後は、次の発話の途中にあたる）
    std::thread::sleep(Duration::from_millis(1200));
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_millis(1200);
    let sent_before_stop = h.transcriptions().len();
    let stopping = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中の状態", || {
        (h.recording_state() == "finishing").then_some(())
    });
    let finishing = h.ok("get_recording_status", json!({}));
    assert_eq!(finishing["noteId"], note.as_str());
    assert_eq!(finishing["runningSince"], Value::Null);
    // 仕上げ中は、次の録音を始められない。一時停止・再開もできない。ノートも消せない
    let refused = h
        .call("start_recording", json!({ "noteId": other }))
        .unwrap_err();
    assert_eq!(
        refused,
        "前の録音の文字起こしを仕上げています。少し待ってから開始してください"
    );
    assert_eq!(
        h.call("pause_recording", json!({})).unwrap_err(),
        "録音していません"
    );
    assert_eq!(
        h.call("resume_recording", json!({})).unwrap_err(),
        "録音していません"
    );
    let refused = h.call("delete_note", json!({ "id": note })).unwrap_err();
    assert_eq!(
        refused,
        "録音中のノートは削除できません。先に録音を停止してください"
    );

    let stopped = stopping.join().unwrap().expect("停止できる");
    assert_eq!(stopped["state"], "idle");
    assert_eq!(stopped["noteId"], Value::Null);
    assert!(
        h.transcriptions().len() > sent_before_stop,
        "話している途中だった発話が、文字起こしに回っていない"
    );
    let states: Vec<Value> = h
        .events("recording-status")
        .iter()
        .map(|status| status["state"].clone())
        .collect();
    assert_eq!(
        &states[states.len() - 2..],
        [json!("finishing"), json!("idle")],
        "{states:?}"
    );

    // 止めたあとは、ほかのノートで録音でき、止めたノートは消せる
    assert_eq!(h.ok("delete_note", json!({ "id": note })), Value::Null);
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::ZERO;
    assert_eq!(
        h.ok("start_recording", json!({ "noteId": other }))["state"],
        "recording"
    );
}

/// 保存した設定は、次に始める録音と、次の議事録・AI チャットから使われる（始まっている録音は変えない）。
// [REC-017][SET-005]
#[test]
fn saved_settings_apply_from_the_next_recording_and_ai_request() {
    let h = Harness::new();
    let note = h.note("設定のテスト", "- メモ");
    h.save_settings(|settings| {
        settings.capture_system_audio = false;
        settings.language = "en".into();
        settings.transcription_model = "whisper-1".into();
    });

    // 相手の声を取り込まない設定なら、マイクだけ。文字起こしのモデルは gpt-transcribe だけを送る
    let started = h.ok("start_recording", json!({ "noteId": note }));
    assert_eq!(started["sources"], json!(["me"]));
    wait_until("最初の発話の文字起こし", || {
        (!h.segments(&note).is_empty()).then_some(())
    });
    let first = &h.transcriptions()[0];
    assert_eq!(field(first, "model").as_deref(), Some("gpt-transcribe"));
    assert_eq!(field(first, "languages[]").as_deref(), Some("en"));
    assert_eq!(field(first, "language"), None);

    // 録音の途中で設定を変えても、その録音には効かない
    h.save_settings(|settings| {
        settings.capture_system_audio = true;
        settings.language = "ja".into();
        settings.transcription_model = "gpt-4o-mini-transcribe".into();
        settings.claude_model = "claude-haiku-5-5".into();
    });
    let sent = h.transcriptions().len();
    wait_until("設定を変えたあとの発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    assert_eq!(
        field(h.transcriptions().last().unwrap(), "model").as_deref(),
        Some("gpt-transcribe")
    );
    assert_eq!(
        field(h.transcriptions().last().unwrap(), "languages[]").as_deref(),
        Some("en")
    );
    assert_eq!(
        h.ok("get_recording_status", json!({}))["sources"],
        json!(["me"])
    );
    h.ok("stop_recording", json!({}));
    assert!(h
        .segments(&note)
        .iter()
        .all(|segment| segment["speaker"] == "me"));

    // 次の録音からは、新しい設定
    let sent = h.transcriptions().len();
    assert_eq!(
        h.ok("start_recording", json!({ "noteId": note }))["sources"],
        json!(["me", "them"])
    );
    wait_until("次の録音の発話", || {
        (h.transcriptions().len() > sent).then_some(())
    });
    let transcriptions = h.transcriptions();
    let next = transcriptions.last().unwrap();
    assert_eq!(field(next, "model").as_deref(), Some("gpt-transcribe"));
    assert_eq!(field(next, "languages[]").as_deref(), Some("ja"));
    assert_eq!(field(next, "language"), None);
    h.ok("stop_recording", json!({}));

    // 議事録と AI チャットも、保存した Claude のモデルを使う
    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": "決まったことは？" }),
    );
    let requests = h.claude_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request["model"] == "claude-haiku-5-5"),
        "{requests:?}"
    );
}

/// API キーがなければ始まらず、保存すればアプリを起動し直さなくても使われる。キーの値は画面に返さない。
// [REC-002][MIN-003][CHT-004][KEY-001][KEY-006][SEC-001]
#[test]
fn api_keys_are_required_and_used_as_soon_as_they_are_saved() {
    let h = Harness::without_keys();
    let note = h.note("キーのテスト", "- メモ");

    // 未設定: 録音・議事録・AI チャットは始まらず、理由を知らせる
    let refused = h
        .call("start_recording", json!({ "noteId": note }))
        .unwrap_err();
    assert_eq!(
        refused,
        "API キーが設定されていません（OpenAI）。設定画面から入力してください"
    );
    assert_eq!(h.recording_state(), "idle");
    let refused = h
        .call("enhance_note", json!({ "noteId": note }))
        .unwrap_err();
    assert_eq!(
        refused,
        "API キーが設定されていません（Anthropic）。設定画面から入力してください"
    );
    assert_eq!(
        h.ok("get_note", json!({ "id": note }))["enhancedNotes"],
        Value::Null
    );
    let refused = h
        .call(
            "send_chat_message",
            json!({ "noteId": note, "content": "決まったことは？" }),
        )
        .unwrap_err();
    assert_eq!(
        refused,
        "API キーが設定されていません（Anthropic）。設定画面から入力してください"
    );
    assert_eq!(
        h.ok("list_chat_messages", json!({ "noteId": note })),
        json!([]),
        "送れなかった質問は履歴に残さない"
    );
    assert!(h.transcriptions().is_empty() && h.claude_requests().is_empty());

    // 保存: 前後の空白を除いて、その場で保存する。画面に返すのは「設定済みかどうか」と保存先の説明だけ
    let status = h.ok(
        "set_api_key",
        json!({ "provider": "openai", "value": format!("  {OPENAI_KEY}\n") }),
    );
    assert_eq!(
        (&status["openai"], &status["anthropic"]),
        (&json!(true), &json!(false))
    );
    let mut keys: Vec<&String> = status.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["anthropic", "custom", "openai", "openrouter", "storage"]
    );
    assert!(status["storage"].is_string());
    let status = h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": ANTHROPIC_KEY }),
    );
    assert_eq!(status["anthropic"], true);
    for shown in [
        status,
        h.ok("get_api_key_status", json!({})),
        h.ok("get_settings", json!({})),
    ] {
        let text = shown.to_string();
        assert!(
            !text.contains(OPENAI_KEY) && !text.contains(ANTHROPIC_KEY),
            "キーの値を画面に返している: {text}"
        );
    }
    assert_eq!(
        h.secrets().get(Provider::OpenAi).unwrap().as_deref(),
        Some(OPENAI_KEY)
    );

    // 起動し直さなくても、次の録音・議事録・AI チャットから使われる
    h.record_until_transcribed(&note);
    h.ok("stop_recording", json!({}));
    let sent = h.transcriptions();
    assert_eq!(
        header(&sent[0], "authorization"),
        Some(format!("Bearer {OPENAI_KEY}").as_str())
    );
    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": "決まったことは？" }),
    );
    let sent = h.requests("/anthropic/v1/messages");
    assert_eq!(sent.len(), 2);
    assert!(sent
        .iter()
        .all(|request| header(request, "x-api-key") == Some(ANTHROPIC_KEY)));

    // 削除すると、次の操作からまた断る
    let status = h.ok("set_api_key", json!({ "provider": "openai", "value": "" }));
    assert_eq!(status["openai"], false);
    assert!(h
        .call("start_recording", json!({ "noteId": note }))
        .unwrap_err()
        .contains("（OpenAI）"));
}

/// 文字起こしを保存できなかったときは、理由を知らせる。
// [TRN-017]
#[test]
fn a_transcript_that_cannot_be_saved_is_reported() {
    let h = Harness::new();
    let note = h.note("消えるノート", "");
    h.ok("start_recording", json!({ "noteId": note }));
    // 録音中にノートがなくなった（コマンドは録音中の削除を断るので、データベースを直接書き換える）
    h.state().db().delete_note(&note).unwrap();
    let error = wait_until("保存の失敗の知らせ", || {
        h.events("recording-error").into_iter().next()
    });
    assert_eq!(error["noteId"], note.as_str());
    let message = error["message"].as_str().unwrap();
    assert!(
        message.starts_with("文字起こしを保存できませんでした: "),
        "{message}"
    );
    assert!(
        h.events("transcript-segment").is_empty(),
        "保存できなかった発話を画面に送っている"
    );
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
}

/// API キーが誤っている（401・403）ときは、文字起こしだけでなく録音も止め、知らせは 1 回だけ出す。
// [TRN-014][LOG-007]
#[test]
fn a_rejected_api_key_stops_the_recording_with_a_single_notice() {
    for status in [401, 403] {
        let h = Harness::new();
        *h.fixture.api.transcription_status.lock().unwrap() = Some(status);
        let note = h.note("キーの誤り", "");
        let started = h.ok("start_recording", json!({ "noteId": note }));
        assert_eq!(started["sources"], json!(["me", "them"]));

        // 最初の発話が拒否されたら、録音が止まる（利用者が「停止」を押さなくても、録音していない状態に戻る）
        let error = wait_until("キーの誤りの知らせ", || {
            h.events("recording-error").into_iter().next()
        });
        assert_eq!(error["noteId"], note.as_str());
        let message = error["message"].as_str().unwrap();
        assert!(
            message.starts_with("文字起こしを停止しました。API キーを確認してください（"),
            "{message}"
        );
        assert!(message.contains(&format!("HTTP {status}")), "{message}");
        wait_until("録音の停止", || {
            (h.recording_state() == "idle").then_some(())
        });
        let states: Vec<Value> = h
            .events("recording-status")
            .iter()
            .map(|status| status["state"].clone())
            .collect();
        assert_eq!(
            states,
            [json!("recording"), json!("finishing"), json!("idle")]
        );

        // 自分と相手の両方の発話が拒否されても、知らせは 1 回だけ。止まったあとは、何も送らない。
        // recording.stopped は、取り込みと処理のスレッドと文字起こしのワーカーがすべて終わってから書く
        let stopped = h.debug_log_events("recording.stopped");
        assert_eq!(
            stopped.len(),
            1,
            "取り込みと文字起こしが終わっていない: {stopped:?}"
        );
        let sent = h.transcriptions().len();
        assert_eq!(
            stopped[0]["fields"]["transcriptionFailed"], sent,
            "結果の出ていない送信がある"
        );
        // 停止の記録の後にも製品の処理が動き、起きないことの完了を知る手段がない。
        // そのため、模擬の音声の発話 1 回ぶんより長い固定の時間を待つ
        std::thread::sleep(Duration::from_millis(3500));
        assert_eq!(
            h.events("recording-error").len(),
            1,
            "{:?}",
            h.events("recording-error")
        );
        assert_eq!(
            h.transcriptions().len(),
            sent,
            "録音を止めたあとも、音声を送っている"
        );
        assert!(
            sent <= 2,
            "拒否されたあとも、発話を送り続けている（{sent} 回）"
        );
        assert!(h.segments(&note).is_empty());

        // キーを直せば、また録音できる
        *h.fixture.api.transcription_status.lock().unwrap() = None;
        h.record_until_transcribed(&note);
        assert_eq!(h.events("recording-error").len(), 1);
    }
}

/// 文字起こしのあるノートで録音を始めると、始めた位置に区切りを付ける。何も話さずに止めた回の区切りは残さない。
// [TRN-023][TRN-031][REC-015]
#[test]
fn resuming_a_note_adds_a_break_and_drops_it_when_nothing_was_said() {
    let h = Harness::new();
    let note = h.note("定例", "");
    let breaks = |h: &Harness| h.ok("list_transcript_breaks", json!({ "noteId": note }));

    // 1 回目（文字起こしのないノート）には、区切りを付けない
    h.record_until_transcribed(&note);
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
    assert_eq!(breaks(&h), json!([]));
    assert!(h.events("transcript-break").is_empty());

    // 2 回目: 始めた時刻に「2 回目」の区切りが付き、新しい発話はその後に入る
    let known = h.segments(&note).len();
    let before = now_ms();
    h.ok("start_recording", json!({ "noteId": note }));
    let added = h
        .events("transcript-break")
        .pop()
        .expect("区切りを画面に知らせる");
    assert_eq!(added["noteId"], note.as_str());
    assert_eq!(added["round"], 2);
    let started_at = added["startedAt"].as_i64().unwrap();
    assert!(started_at >= before && started_at <= now_ms());
    let fresh = wait_until("再開後の発話", || {
        h.segments(&note).into_iter().nth(known)
    });
    assert!(
        fresh["startedAt"].as_i64().unwrap() >= started_at,
        "{fresh}"
    );
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
    assert_eq!(breaks(&h), json!([added]));

    // 3 回目: 何も話さないまま止めたら、区切りは消える
    h.ok("start_recording", json!({ "noteId": note }));
    h.ok("pause_recording", json!({}));
    assert_eq!(h.events("transcript-break").last().unwrap()["round"], 3);
    assert_eq!(
        breaks(&h).as_array().unwrap().len(),
        2,
        "録音中は区切りがある"
    );
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");
    assert_eq!(breaks(&h), json!([added]));
}

/// 文字起こしのあるノートで録音を始められなかったときも、区切りを残さない。
// [TRN-031]
#[test]
fn a_failed_start_leaves_no_break() {
    let h = Harness::new();
    let note = h.note("定例", "");
    h.record_until_transcribed(&note);
    assert_eq!(h.ok("stop_recording", json!({}))["state"], "idle");

    std::fs::write(h.fixture.file("mic-error.txt"), "マイクが見つかりません").unwrap();
    let err = h
        .call("start_recording", json!({ "noteId": note }))
        .unwrap_err();
    std::fs::remove_file(h.fixture.file("mic-error.txt")).unwrap();
    assert!(err.contains("マイクが見つかりません"), "{err}");
    assert_eq!(h.recording_state(), "idle");
    assert_eq!(
        h.ok("list_transcript_breaks", json!({ "noteId": note })),
        json!([])
    );
}

/// OpenRouter と「その他（OpenAI 互換）」で、接続先ごとのキー分離・URL の検証とホスト変更時の削除・
/// 録音中の設定不変（SET-005）・手動と自動での同じ扱い・デバッグログへの URL 非出力を確かめる。
// [SET-005][SET-055][SET-056][KEY-010][KEY-015][TRN-008][TRN-009][REC-002][MTG-014][SEC-004][LOG-006][LOG-061]
#[test]
fn openrouter_and_custom_endpoints_work_across_manual_and_auto_recording() {
    use kiroscribe_core::meetings::{MeetingApp, MeetingEvent};
    use kiroscribe_core::settings::TranscriptionProvider;

    let h = Harness::new();
    let note = h.note("接続先テスト", "");

    // OpenRouter へ切り替え: OpenAI のキーが入っていても OpenRouter のキーが無ければ録音できない
    h.save_settings(|s| {
        s.transcription_provider = TranscriptionProvider::OpenRouter;
        s.transcription_model = "openai/gpt-transcribe".into();
        s.language = "ja".into();
    });
    assert_eq!(
        h.call("start_recording", json!({ "noteId": note }))
            .unwrap_err(),
        "API キーが設定されていません（OpenRouter）。設定画面から入力してください"
    );
    h.meeting(MeetingEvent::started(MeetingApp::GoogleMeet));
    assert_eq!(
        h.popup()["message"],
        "OpenRouter の API キーが設定されていないため、自動で録音できませんでした"
    );
    h.meeting(MeetingEvent::Ended(MeetingApp::GoogleMeet));

    // OpenRouter のキーを保存して録音開始: language で送り、OpenAI のキーは送らない
    let status = h.ok(
        "set_api_key",
        json!({ "provider": "openrouter", "value": "sk-or-v1-test-key" }),
    );
    assert_eq!(status["openrouter"], true);
    h.record_until_transcribed(&note);
    let sent_before = h.requests("/openrouter/v1/audio/transcriptions");
    assert!(!sent_before.is_empty());
    assert_eq!(
        header(&sent_before[0], "authorization"),
        Some("Bearer sk-or-v1-test-key")
    );
    assert_eq!(
        field(&sent_before[0], "model").as_deref(),
        Some("openai/gpt-transcribe")
    );
    assert_eq!(field(&sent_before[0], "language").as_deref(), Some("ja"));
    assert_eq!(field(&sent_before[0], "languages[]"), None);
    assert!(
        h.requests("/openai/v1/audio/transcriptions").is_empty(),
        "OpenRouter 選択時に OpenAI へ送っている"
    );

    // 録音中に設定を OpenAI へ変え、OpenRouter のキーを消しても、始まっている録音は変わらない（SET-005）
    h.save_settings(|s| {
        s.transcription_provider = TranscriptionProvider::OpenAi;
        s.transcription_model = "gpt-transcribe".into();
    });
    h.ok(
        "set_api_key",
        json!({ "provider": "openrouter", "value": "" }),
    );
    let count_before = h.requests("/openrouter/v1/audio/transcriptions").len();
    wait_until("設定変更後の発話", || {
        (h.requests("/openrouter/v1/audio/transcriptions").len() > count_before).then_some(())
    });
    assert!(h.requests("/openai/v1/audio/transcriptions").is_empty());
    h.ok("stop_recording", json!({}));

    // その他（OpenAI 互換）: URL を保存する前はキーを保存できない
    let refused = h
        .call(
            "set_api_key",
            json!({ "provider": "custom", "value": "sk-custom-a" }),
        )
        .unwrap_err();
    assert!(refused.contains("接続先 URL を保存してから"), "{refused}");

    // URL（末尾の /audio/transcriptions/ を除く）とモデルを保存してからキーを保存する
    let saved = h.save_settings(|s| {
        s.transcription_provider = TranscriptionProvider::Custom;
        s.transcription_base_url = "https://stt-a.example.com/v1/audio/transcriptions/".into();
        s.transcription_model = "corp-stt-secret".into();
        s.language = "en".into();
    });
    assert_eq!(
        saved["transcriptionBaseUrl"],
        "https://stt-a.example.com/v1"
    );
    let status = h.ok(
        "set_api_key",
        json!({ "provider": "custom", "value": "sk-custom-a" }),
    );
    assert_eq!(status["custom"], true);

    let custom_note = h.note("互換 API テスト", "");
    h.record_until_transcribed(&custom_note);
    h.ok("stop_recording", json!({}));
    let custom_reqs = h.requests("/custom/v1/audio/transcriptions");
    assert!(!custom_reqs.is_empty());
    assert_eq!(
        header(&custom_reqs[0], "authorization"),
        Some("Bearer sk-custom-a")
    );
    assert_eq!(
        field(&custom_reqs[0], "model").as_deref(),
        Some("corp-stt-secret")
    );
    assert_eq!(field(&custom_reqs[0], "language").as_deref(), Some("en"));
    assert_eq!(field(&custom_reqs[0], "languages[]"), None);

    // デバッグ用のログには接続先の区分（custom）だけを残し、URL・ホスト名・自由入力モデルは残さない
    let started_custom = h.debug_log_events("recording.started").pop().unwrap();
    assert_eq!(started_custom["fields"]["transcriptionProvider"], "custom");
    assert_eq!(started_custom["fields"]["transcriptionModel"], "other");
    let log_text = h.debug_log_text();
    for forbidden in [
        "stt-a.example.com",
        "corp-stt-secret",
        "sk-custom-a",
        "sk-or-v1-test-key",
    ] {
        assert!(
            !log_text.contains(forbidden),
            "ログに禁止文字列が残っています: {forbidden}"
        );
    }

    // 別のホストへ URL を変更して保存すると、前のホスト用のキーは削除され、新しいホストへ送られない
    h.save_settings(|s| {
        s.transcription_base_url = "https://stt-b.example.com/v1".into();
    });
    assert_eq!(h.ok("get_api_key_status", json!({}))["custom"], false);
    assert_eq!(
        h.call("start_recording", json!({ "noteId": custom_note }))
            .unwrap_err(),
        "API キーが設定されていません（OpenAI 互換 API）。設定画面から入力してください"
    );
    h.meeting(MeetingEvent::started(MeetingApp::Teams));
    assert_eq!(
        h.popup()["message"],
        "OpenAI 互換 API の API キーが設定されていないため、自動で録音できませんでした"
    );
    h.meeting(MeetingEvent::Ended(MeetingApp::Teams));
}

/// 前のホスト用のキーの削除に失敗したときは設定は保存済みでエラーを返し、
/// 残ったキーは新しいホストには送らず、次の保存で再試行して成功したときに削除される。
// [KEY-015][KEY-016][IPC-011][SEC-004]
#[test]
fn custom_key_delete_failure_retries_on_next_save_without_leaking_to_new_host() {
    use kiroscribe_core::settings::TranscriptionProvider;

    let h = Harness::new();
    let note = h.note("キー削除再試行テスト", "");

    h.save_settings(|s| {
        s.transcription_provider = TranscriptionProvider::Custom;
        s.transcription_base_url = "https://stt-a.example.com/v1".into();
        s.transcription_model = "whisper-1".into();
    });
    assert_eq!(
        h.ok(
            "set_api_key",
            json!({ "provider": "custom", "value": "sk-custom-a" })
        )["custom"],
        true
    );

    // 1 回目の保存: DB は新しい URL へ保存されるが、前のホスト用のキーの削除に失敗する
    h.set_fail_custom_delete(true);
    let mut next = h.settings();
    next.transcription_base_url = "https://stt-b.example.com/v1".into();
    let err = h
        .call("save_settings", json!({ "settings": next }))
        .unwrap_err();
    assert!(
        err.starts_with(
            "設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした"
        ),
        "{err}"
    );
    assert_eq!(
        h.ok("get_settings", json!({}))["transcriptionBaseUrl"],
        "https://stt-b.example.com/v1"
    );
    assert!(
        h.secrets().get(Provider::Custom).unwrap().is_some(),
        "削除失敗時はストアに前のキーが残っている"
    );
    assert_eq!(h.ok("get_api_key_status", json!({}))["custom"], false);
    assert_eq!(
        h.call("start_recording", json!({ "noteId": note }))
            .unwrap_err(),
        "API キーが設定されていません（OpenAI 互換 API）。設定画面から入力してください"
    );

    // 2 回目の保存（保存前と保存後のオリジンが同じまま）: 障害が続く間はもう一度失敗する
    let again = h.settings();
    let err_again = h
        .call("save_settings", json!({ "settings": again }))
        .unwrap_err();
    assert!(
        err_again.starts_with(
            "設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした"
        ),
        "{err_again}"
    );
    assert!(h.secrets().get(Provider::Custom).unwrap().is_some());

    // 3 回目の保存: 障害が解消していればオリジン変化がなくても前のキーを削除して成功する
    h.set_fail_custom_delete(false);
    let saved = h.save_settings(|_| {});
    assert_eq!(
        saved["transcriptionBaseUrl"],
        "https://stt-b.example.com/v1"
    );
    assert_eq!(saved["deletedCustomKey"], true);
    assert_eq!(h.secrets().get(Provider::Custom).unwrap(), None);
    assert_eq!(h.ok("get_api_key_status", json!({}))["custom"], false);

    // 新しいホスト用のキーを保存したあとの保存では、一致するキーを消さない
    assert_eq!(
        h.ok(
            "set_api_key",
            json!({ "provider": "custom", "value": "sk-custom-b" })
        )["custom"],
        true
    );
    let saved = h.save_settings(|s| {
        s.my_name = "田花".into();
    });
    assert!(saved.get("deletedCustomKey").is_none());
    assert_eq!(h.ok("get_api_key_status", json!({}))["custom"], true);
}
