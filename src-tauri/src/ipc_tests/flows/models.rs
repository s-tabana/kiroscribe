//! モデルの一覧のコマンド。

use std::time::Duration;

use kiroscribe_core::secrets::Provider;
use serde_json::{json, Value};

use super::super::fixture::{wait_until, Harness};

fn refresh(h: &Harness, provider: &str) -> Value {
    h.ok("refresh_model_list", json!({ "provider": provider }))
}

fn saved(h: &Harness, provider: &str) -> Value {
    h.ok("get_model_list", json!({ "provider": provider }))
}

fn ids(view: &Value) -> Vec<&str> {
    view["models"]
        .as_array()
        .map(|models| models.iter().filter_map(|m| m["id"].as_str()).collect())
        .unwrap_or_default()
}

fn list_of(h: &Harness, data: Value) {
    *h.fixture.api.models.lock().unwrap() = Some((200, json!({ "data": data })));
}

fn fail_lists(h: &Harness, status: u16) {
    *h.fixture.api.models.lock().unwrap() = Some((
        status,
        json!({ "error": { "message": "模擬サーバーのエラー" } }),
    ));
}

/// 取り直しに成功したら保存し、失敗したら保存してある一覧と理由を返す。ログには結果だけを残す。
// [SET-022][LOG-014]
#[test]
fn the_list_is_saved_and_kept_when_a_later_fetch_fails() {
    let h = Harness::new();
    assert_eq!(saved(&h, "anthropic")["models"], Value::Null);
    let view = refresh(&h, "anthropic");
    assert_eq!(ids(&view), ["claude-mock-1"]);
    assert_eq!(view["error"], Value::Null);

    fail_lists(&h, 500);
    let view = refresh(&h, "anthropic");
    assert_eq!(ids(&view), ["claude-mock-1"]);
    assert!(view["error"].as_str().unwrap().contains("HTTP 500"));
    assert_eq!(ids(&saved(&h, "anthropic")), ["claude-mock-1"]);

    let fetched = h.debug_log_events("models.fetched");
    assert_eq!(fetched.last().unwrap()["fields"]["count"], 1);
    let failed = h.debug_log_events("models.failed");
    assert_eq!(failed.last().unwrap()["fields"]["status"], 500);
    assert!(!h.debug_log_text().contains("claude-mock-1"));
}

/// キーを保存し直すと前のキーの一覧は消え、接続先 URL を変えると前の URL の一覧は出ない。
// [SET-022][SEC-004]
#[test]
fn saving_a_key_or_url_drops_the_previous_list() {
    let h = Harness::new();
    refresh(&h, "anthropic");
    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": "sk-ant-another" }),
    );
    assert_eq!(saved(&h, "anthropic")["models"], Value::Null);

    h.save_settings(|settings| {
        settings.transcription_provider = kiroscribe_core::settings::TranscriptionProvider::Custom;
        settings.transcription_base_url = "https://first.example.test/v1".into();
        settings.transcription_model = "corp-stt".into();
    });
    h.ok(
        "set_api_key",
        json!({ "provider": Provider::Custom, "value": "custom-key" }),
    );
    list_of(&h, json!([{ "id": "corp-stt" }, { "id": "corp-chat" }]));
    assert_eq!(ids(&refresh(&h, "custom")), ["corp-stt", "corp-chat"]);
    assert!(!h.debug_log_text().contains("corp-chat"));

    h.save_settings(|settings| {
        settings.transcription_base_url = "https://second.example.test/v1".into();
    });
    assert_eq!(saved(&h, "custom")["models"], Value::Null);
}

/// 「その他」の接続先が一覧を返さないときは、理由を返し、手で入力したモデル名で保存できる。
// [SET-022][SET-021]
#[test]
fn a_custom_endpoint_without_a_list_still_takes_a_typed_model() {
    let h = Harness::new();
    let custom = |model: &'static str| {
        move |settings: &mut kiroscribe_core::settings::Settings| {
            settings.transcription_provider =
                kiroscribe_core::settings::TranscriptionProvider::Custom;
            settings.transcription_base_url = "https://stt.example.test/v1".into();
            settings.transcription_model = model.into();
        }
    };
    h.save_settings(custom("first-model"));
    h.ok(
        "set_api_key",
        json!({ "provider": Provider::Custom, "value": "custom-key" }),
    );
    fail_lists(&h, 404);
    let view = refresh(&h, "custom");
    assert_eq!(view["models"], Value::Null);
    assert!(view["error"].as_str().unwrap().contains("HTTP 404"));

    h.save_settings(custom("typed-model"));
    assert_eq!(
        h.ok("get_settings", json!({}))["transcriptionModel"],
        "typed-model"
    );
}

/// 一覧の取得を待っている間と、失敗したときも、録音と文字起こしは続く。
// [SET-022]
#[test]
fn recording_continues_while_the_model_list_is_pending_and_when_it_fails() {
    let h = Harness::new();
    fail_lists(&h, 500);
    *h.fixture.api.models_delay.lock().unwrap() = Duration::from_secs(3);
    let skip = h.request_count();
    let pending = h.spawn("refresh_model_list", json!({ "provider": "openai" }));
    wait_until("一覧の要求", || {
        (!h.fixture
            .requests_after(skip, "/openai/v1/models")
            .is_empty())
        .then_some(())
    });
    let note = h.note("一覧の取得中の録音", "");
    h.record_until_transcribed(&note);
    assert!(!pending.is_finished(), "一覧の取得を待たずに文字起こしする");
    let view = pending.join().unwrap().unwrap();
    assert!(view["error"].as_str().unwrap().contains("HTTP 500"));
    assert_eq!(h.recording_state()["state"], "recording");
    h.ok("stop_recording", json!({}));
}

/// 一覧にあるモデルの項目に合わせて、議事録と AI チャットの要求を送る。
/// コードに書いていない ID のモデルでも送れる。
// [SET-022][MIN-014][CHT-008]
#[test]
fn ai_requests_follow_the_saved_model_list() {
    let h = Harness::new();
    list_of(
        &h,
        json!([{
            "id": "claude-new-9", "display_name": "Claude New 9", "line": "newline",
            "created_at": "2026-12-01T00:00:00Z", "lifecycle": "active", "max_tokens": 8_000,
            "capabilities": { "effort": { "supported": false } }
        }]),
    );
    refresh(&h, "anthropic");
    h.save_settings(|settings| settings.claude_model = "claude-new-9".into());
    let note = h.note("一覧のモデル", "- メモ");

    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": "決まったことは？" }),
    );
    let bodies = h.claude_requests();
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        assert_eq!(body["model"], "claude-new-9");
        assert!(body.get("output_config").is_none(), "{body}");
        assert!(body.get("fallbacks").is_none(), "{body}");
        assert_eq!(body["max_tokens"], 8_000);
    }
}
