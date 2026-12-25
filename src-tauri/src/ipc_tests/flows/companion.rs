//! 録音中の会議の相棒と、ノートに保存した結果のコマンド。

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kiroscribe_core::companion::ai::JUDGE_MAX_TOKENS;
use kiroscribe_core::meetings::{MeetingApp, MeetingEvent};
use kiroscribe_core::search::browser::{BrowserKind, BrowserRoots, ProfileRef};
use kiroscribe_core::search::Indexer;
use kiroscribe_core::secrets::Provider;
use kiroscribe_core::transcript::Speaker;
use serde_json::{json, Value};
use tauri::Manager;
use wiremock::ResponseTemplate;

use super::super::fixture::{
    companion_response, companion_response_text, wait_until, Harness, ANTHROPIC_KEY, OPENAI_KEY,
    WAIT,
};
use crate::companion::CompanionState;
use crate::recording::{
    pause_recording, stop_by_user, transcript_for_test, RecorderState, RecordingState, StopReason,
    EVENT_SEGMENT,
};

const REQUEST: &str = "経費精算の手順を教えてください。";
const TITLE: &str = "経費精算の手順";
const PASSAGE: &str = "申請は月末まで。";

fn judgement(target: &str) -> ResponseTemplate {
    companion_response(json!({
        "requested": true, "target": target, "terms": ["経費精算", "経理", "申請"], "period": "なし"
    }))
}

fn judgements(h: &Harness) -> usize {
    h.claude_requests()
        .iter()
        .filter(|body| body["max_tokens"] == JUDGE_MAX_TOKENS)
        .count()
}

fn selections(h: &Harness) -> usize {
    h.claude_requests()
        .iter()
        .filter(|body| body["max_tokens"] != JUDGE_MAX_TOKENS)
        .count()
}

fn utter(h: &Harness, speaker: Speaker, text: &str) {
    tauri::async_runtime::block_on(transcript_for_test(h.app.handle(), speaker, text));
}

fn view(h: &Harness, note: &str) -> Value {
    h.ok("get_companion_state", json!({ "noteId": note }))
}

fn wait_badge(h: &Harness, note: &str, state: &str) -> Value {
    wait_until(&format!("{state} のバッジ"), || {
        view(h, note)["live"]["badges"]
            .as_array()?
            .iter()
            .find(|badge| badge["state"] == state)
            .cloned()
    })
}

fn wait_folder_index(h: &Harness, expected_files: usize) {
    let started = Instant::now();
    loop {
        let status = h.ok("get_search_index_status", json!({}));
        if status["state"] == "ready" && status["files"] == expected_files {
            return;
        }
        assert!(
            started.elapsed() < WAIT,
            "資料の索引が {expected_files} 件で完了しませんでした（最後の状態 {}、件数 {}）",
            status["state"],
            status["files"]
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn folder(h: &Harness) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(&h.fixture.dir).unwrap();
    let search = dir.path().join("経理");
    std::fs::create_dir(&search).unwrap();
    let file = search.join(format!("{TITLE}.txt"));
    std::fs::write(&file, PASSAGE).unwrap();
    let dialogs = h.fixture.file("dialogs.json");
    std::fs::write(&dialogs, json!({ "folderPath": search }).to_string()).unwrap();
    h.ok("add_search_folder", json!({}));
    std::fs::remove_file(dialogs).unwrap();
    h.save_settings(|settings| settings.companion = false);
    h.save_settings(|settings| settings.companion = true);
    wait_folder_index(h, 1);
    (dir, file)
}

// [CMP-001][CMP-007][CMP-011][CMP-025][CMP-031][CMP-032][CMP-075][CMP-033][CMP-041][CMP-042][CMP-044][LOG-009][LOG-012][LOG-069][LOG-074][LOG-079][CMP-058]
#[test]
fn companion_searches_saved_utterances_and_logs_only_typed_diagnostics() {
    let h = Harness::new();
    let (_dir, file) = folder(&h);
    let note = h.note("会議の題名", "既存のメモ");
    h.ok("start_recording", json!({ "noteId": note }));
    utter(&h, Speaker::Me, "同じノートの前の発言です。");
    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement("精算方法")
        } else {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": [] }))
                .set_delay(Duration::from_millis(250))
        }
    });
    let question = format!("{REQUEST} https://example.test/manual?code=private-value");
    utter(&h, Speaker::Them, &question);
    wait_badge(&h, &note, "searching");
    let badge = wait_badge(&h, &note, "found");
    let result = &badge["result"];
    assert_eq!(result["title"], TITLE);
    assert_eq!(result["source"], "folder");
    assert_eq!(result["location"], file.to_str().unwrap());
    assert_eq!(result["utterance"], question);
    assert_eq!(result["passage"], PASSAGE);
    assert_eq!(view(&h, &note)["live"]["foundCount"], 1);
    let args = json!({ "noteId": note, "segmentId": result["segmentId"] });

    assert_eq!(h.ok("open_companion_file", args.clone()), Value::Null);
    let opened = std::fs::read_to_string(h.fixture.file("opened-folders.log")).unwrap();
    assert_eq!(
        std::fs::canonicalize(opened.lines().last().unwrap()).unwrap(),
        std::fs::canonicalize(&file).unwrap()
    );
    assert!(h.call("open_companion_note", args.clone()).is_err());
    let wrong_note = h.note("別のノート", "");
    assert!(h
        .call(
            "open_companion_file",
            json!({ "noteId": wrong_note, "segmentId": result["segmentId"], "path": file })
        )
        .is_err());
    let memo = h.ok("append_companion_result", args.clone());
    assert_eq!(
        memo["userNotes"],
        format!("既存のメモ\n- {TITLE}: {}", file.display())
    );
    std::fs::remove_file(&file).unwrap();
    assert_eq!(
        h.call("open_companion_file", args).unwrap_err(),
        "ファイルが見つかりません（移動または削除された可能性があります）"
    );

    h.fixture
        .api
        .companion_reply(|_| companion_response(json!({ "requested": false })));
    utter(&h, Speaker::Me, "手順の資料を参照しますよね？");
    wait_until("求めていない判定", || {
        h.debug_log_events("companion.finished")
            .last()
            .filter(|line| line["fields"]["outcome"] == "notRequested")
            .cloned()
    });
    assert_eq!(
        view(&h, &note)["live"]["badges"].as_array().unwrap().len(),
        1
    );
    assert_eq!(judgements(&h), 2, "候補でない直前の発言では判定しない");
    assert_eq!(selections(&h), 1, "検索語が必要な判定からだけ選択する");
    let sent = h.claude_requests();
    assert!(sent[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("同じノートの前の発言です。"));
    let sent = serde_json::to_string(&sent).unwrap();
    assert!(!sent.contains("private-value"));
    let full_path = serde_json::to_string(&file).unwrap();
    assert!(!sent.contains(full_path.trim_matches('"')));
    assert!(h.requests("").iter().all(|request| {
        ["/anthropic/v1/messages", "/openai/v1/audio/transcriptions"].contains(&request.url.path())
    }));

    h.ok("stop_recording", json!({}));
    assert_eq!(
        view(&h, &note),
        json!({ "live": null, "results": [result] })
    );
    assert_eq!(h.debug_log_events("companion.started").len(), 3);
    assert_eq!(h.debug_log_events("companion.suggested").len(), 1);
    assert_eq!(
        h.debug_log_events("companion.stopped").last().unwrap()["fields"]["reason"],
        "recordingStopped"
    );
    let out = h.fixture.file("companion-bundle.zip");
    let _ = std::fs::remove_file(&out);
    h.ok("save_debug_bundle", json!({ "path": out }));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(out).unwrap()).unwrap();
    let environment: Value =
        serde_json::from_reader(zip.by_name("environment.json").unwrap()).unwrap();
    assert_eq!(environment["settings"]["companion"], true);
    assert_eq!(
        environment["settings"]["companionModel"],
        "claude-haiku-5-5"
    );
    let mut log = String::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        if entry.name().unwrap().starts_with("logs/") {
            entry.read_to_string(&mut log).unwrap();
        }
    }
    assert!(log.contains("companion.suggested") && log.contains("companion.finished"));
    for secret in [
        TITLE,
        PASSAGE,
        &question,
        ANTHROPIC_KEY,
        OPENAI_KEY,
        "private-value",
        "精算方法",
    ] {
        assert!(!log.contains(secret), "ログに本文が入っています");
    }
}

// [CMP-001][CMP-002][CMP-038][SET-005][LOG-074][CMP-076]
#[test]
fn companion_only_accepts_transcripts_while_recording_and_cancels_on_setting_change() {
    let h = Harness::without_keys();
    h.set_key(Provider::OpenAi, OPENAI_KEY);
    let (_dir, _file) = folder(&h);
    let note = h.note("設定の切り替え", "");
    h.record_until_transcribed(&note);
    assert_eq!(view(&h, &note)["live"]["status"], "apiKey");
    utter(&h, Speaker::Me, REQUEST);
    assert!(h.claude_requests().is_empty());
    assert_eq!(h.recording_state(), "recording");

    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": ANTHROPIC_KEY }),
    );
    h.ok("pause_recording", json!({}));
    utter(&h, Speaker::Them, "一時停止より前の資料はどこですか？");
    assert!(view(&h, &note)["live"]["status"].is_null());
    assert!(h.claude_requests().is_empty());
    h.ok("resume_recording", json!({}));
    h.save_settings(|settings| {
        settings.companion_model = "claude-sonnet-5-5".into();
        settings.capture_system_audio = false;
    });
    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement(TITLE)
        } else {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": [] }))
                .set_delay(Duration::from_millis(800))
        }
    });
    utter(&h, Speaker::Them, REQUEST);
    wait_until("選択が始まった状態", || {
        (selections(&h) == 1).then_some(())
    });
    h.save_settings(|settings| settings.companion = false);
    assert_eq!(view(&h, &note)["live"]["badges"], json!([]));
    assert!(view(&h, &note)["live"]["status"].is_null());
    utter(&h, Speaker::Them, "オフで保存した資料はどこですか？");
    // すぐにオンに戻しても、オフにする前の選択の結果が出ない。
    h.save_settings(|settings| settings.companion = true);
    assert_eq!(view(&h, &note)["live"]["status"], "listening");
    let before = h.transcriptions().len();
    wait_until(
        "設定を保存したあとも文字起こしが続く",
        || (h.transcriptions().len() > before).then_some(()),
    );
    assert_eq!(
        h.ok("get_recording_status", json!({}))["sources"],
        json!(["me", "them"])
    );
    h.ok("stop_recording", json!({}));
    assert_eq!(view(&h, &note)["results"], json!([]));
    assert_eq!((judgements(&h), selections(&h)), (1, 1));
    assert!(h
        .claude_requests()
        .iter()
        .all(|body| body["model"] == "claude-sonnet-5-5"));
    let stops = h.debug_log_events("companion.stopped");
    for reason in ["missingApiKey", "paused", "disabled", "recordingStopped"] {
        assert!(stops.iter().any(|line| line["fields"]["reason"] == reason));
    }
}

// [CMP-038][SET-005]
#[test]
fn companion_reuses_the_client_until_the_model_or_api_key_changes() {
    const MODEL: &str = "claude-sonnet-5-5";
    const NEW_KEY: &str = "sk-ant-changed";

    let h = Harness::new();
    let model = h.settings().companion_model;
    h.fixture
        .api
        .companion_reply(|_| companion_response(json!({ "requested": false })));
    let note = h.note("会議の相棒の設定", "");
    h.record_until_transcribed(&note);
    let recorder = h.app.state::<RecorderState>();
    let send_and_get_client = |count| {
        utter(&h, Speaker::Them, REQUEST);
        wait_until("判定のリクエスト", || {
            (judgements(&h) == count).then_some(())
        });
        tauri::async_runtime::block_on(
            recorder.with_companion(|live| live.unwrap().initialized_client_for_test()),
        )
        .unwrap()
    };
    let first = send_and_get_client(1);
    h.save_settings(|settings| settings.capture_system_audio = false);
    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": ANTHROPIC_KEY }),
    );
    let second = send_and_get_client(2);
    assert!(Arc::ptr_eq(&first, &second));

    h.save_settings(|settings| settings.companion_model = MODEL.into());
    let third = send_and_get_client(3);
    assert!(!Arc::ptr_eq(&second, &third));

    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": NEW_KEY }),
    );
    let fourth = send_and_get_client(4);
    assert!(!Arc::ptr_eq(&third, &fourth));

    let requests = h.requests("/anthropic/v1/messages");
    let settings: Vec<_> = requests
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let key = request.headers["x-api-key"].to_str().unwrap();
            (body["model"].as_str().unwrap().to_string(), key)
        })
        .collect();
    assert_eq!(
        settings,
        [
            (model.clone(), ANTHROPIC_KEY),
            (model, ANTHROPIC_KEY),
            (MODEL.into(), ANTHROPIC_KEY),
            (MODEL.into(), NEW_KEY),
        ]
    );
    h.ok("stop_recording", json!({}));
}

// [CMP-002]
#[test]
fn companion_stops_sending_when_the_api_key_is_deleted_during_recording() {
    let h = Harness::new();
    let (_dir, _file) = folder(&h);
    let note = h.note("API キーの削除", "");
    h.record_until_transcribed(&note);
    let delay = Duration::from_secs(2);
    h.fixture.api.companion_reply(move |body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement(TITLE).set_delay(delay)
        } else {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": [] }))
        }
    });
    utter(&h, Speaker::Them, REQUEST);
    wait_until("判定のリクエスト", || {
        (judgements(&h) == 1).then_some(())
    });

    let status = h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": "" }),
    );
    let removed_at = Instant::now();
    assert_eq!(status["anthropic"], false);
    assert_eq!(view(&h, &note)["live"]["status"], "apiKey");
    let transcriptions = h.transcriptions().len();
    let question = "経費精算の申請書はどこですか？";
    utter(&h, Speaker::Me, question);
    assert!(h
        .segments(&note)
        .iter()
        .any(|segment| segment["text"] == question));
    wait_until(
        "判定の応答の待ち時間を過ぎても文字起こしが続く",
        || {
            (removed_at.elapsed() >= delay && h.transcriptions().len() > transcriptions)
                .then_some(())
        },
    );
    assert_eq!(h.recording_state(), "recording");
    assert_eq!(view(&h, &note)["live"]["badges"], json!([]));
    let requests = h.requests("/anthropic/v1/messages");
    assert_eq!(requests.len(), 1, "キーの削除後は選択も判定も送らない");
    assert_eq!(
        requests[0].headers["x-api-key"].to_str().unwrap(),
        ANTHROPIC_KEY
    );
    h.ok("stop_recording", json!({}));
}

fn hold_note_search(indexer: &Indexer, terms: &[String]) -> (mpsc::Sender<()>, JoinHandle<()>) {
    wait_until("過去のノートの索引", || {
        (indexer.search(terms, None, 2).1.len() == 2).then_some(())
    });

    // 過去のノートを並べ替える間は、索引の検索用の接続を閉じられない。
    let (search_started, started) = mpsc::channel();
    let (release_search, release) = mpsc::channel::<()>();
    let indexer = indexer.clone();
    let terms = terms.to_vec();
    let search = std::thread::spawn(move || {
        let once = Once::new();
        indexer.search_by(&terms, None, 2, |_| {
            once.call_once(|| {
                search_started.send(()).unwrap();
                let _ = release.recv();
            });
        });
    });
    started.recv_timeout(WAIT).unwrap();
    (release_search, search)
}

// [IDX-089]
#[test]
fn enabling_companion_notifies_the_index_status_at_acceptance() {
    let h = Harness::without_keys();
    let events = || h.events(crate::companion::EVENT_SEARCH_INDEX_STATUS);
    for _ in 0..10 {
        h.save_settings(|settings| settings.companion = false);
        let off = wait_until("索引の消去完了", || {
            let status = h.ok("get_search_index_status", json!({}));
            (status["state"] == "off").then_some(status)
        });
        let accepted = off["revision"].as_u64().unwrap() + 1;
        h.save_settings(|settings| settings.companion = true);
        // 作業用のスレッドが最初に送る通知は、受け付け時よりも番号が大きい。
        assert!(events()
            .iter()
            .any(|s| s["revision"] == accepted && s["state"] == "building"));
        wait_until("作成完了の通知", || {
            events()
                .iter()
                .any(|s| s["state"] == "ready" && s["revision"].as_u64().unwrap() > accepted)
                .then_some(())
        });

        h.clear_events();
        h.save_settings(|settings| settings.companion_notes = !settings.companion_notes);
        assert!(
            events().is_empty(),
            "ノートの設定だけを変えても、資料の索引の状態を通知しない"
        );
    }
}

// [CMP-078][IDX-087]
#[test]
fn companion_settings_keep_transcripts_flowing_and_update_the_index_in_save_order() {
    const TEXT: &str = "索引の検索中に届いた発言です。";
    let h = Harness::new();
    h.save_settings(|settings| settings.companion = false);
    h.note("経費精算の手順", "");
    h.note("経費精算の例", "");
    h.save_settings(|settings| {
        settings.companion = true;
        settings.companion_notes = true;
    });
    let note = h.note("録音中の会議", "");
    h.ok("start_recording", json!({ "noteId": note }));
    let indexer = h.app.state::<CompanionState>().indexer.clone();
    let terms = ["経費精算".into()];
    let (release_search, search) = hold_note_search(&indexer, &terms);

    let mut settings = h.settings();
    settings.companion = false;
    let off = h.spawn("save_settings", json!({ "settings": settings }));
    wait_until("相棒をオフにした設定の保存", || {
        (!h.settings().companion).then_some(())
    });
    settings.companion = true;
    let on = h.spawn("save_settings", json!({ "settings": settings }));

    let app = h.app.handle().clone();
    let transcript = std::thread::spawn(move || {
        tauri::async_runtime::block_on(transcript_for_test(&app, Speaker::Me, TEXT));
    });
    wait_until(
        "索引の終了を待つ間の発言の保存と通知",
        || {
            h.events(EVENT_SEGMENT)
                .iter()
                .any(|segment| segment["text"] == TEXT)
                .then_some(())
        },
    );
    transcript.join().unwrap();
    assert!(h
        .segments(&note)
        .iter()
        .any(|segment| segment["text"] == TEXT));
    assert!(!off.is_finished());

    drop(release_search);
    search.join().unwrap();
    assert_eq!(off.join().unwrap().unwrap()["companion"], false);
    assert_eq!(on.join().unwrap().unwrap()["companion"], true);
    assert!(h.settings().companion);
    wait_until(
        "最後に保存した設定でノートの索引を作成した状態",
        || (indexer.search(&terms, None, 2).1.len() == 2).then_some(()),
    );
}

// [TRY-022]
#[test]
fn tray_click_during_search_wait_is_saved_before_quit() {
    use crate::background::{on_tray_menu, prepare_quit};
    let h = Harness::new();
    h.save_settings(|settings| settings.companion = false);
    h.note("経費精算の手順", "");
    h.note("経費精算の例", "");
    h.save_settings(|settings| settings.companion = true);
    let item = super::misc::register_auto_item(&h);
    let companion = h.app.state::<CompanionState>();
    let (release, search) = hold_note_search(&companion.indexer, &["経費精算".into()]);
    let mut settings = h.settings();
    settings.companion = false;
    let app = h.app.handle().clone();
    let save = tauri::async_runtime::spawn(async move {
        crate::commands::save_settings(app.clone(), app.state(), settings).await
    });
    wait_until("相棒をオフにした設定の保存", || {
        (!h.settings().companion).then_some(())
    });
    assert!(h.state().settings_save.try_lock().is_err());
    item.set_checked(false).unwrap();
    on_tray_menu(h.app.handle(), "auto-record");
    assert_eq!(h.state().tray_revision(), 1);
    assert!(h.settings().auto_record_meetings);

    tauri::async_runtime::block_on(async {
        let quit = prepare_quit(h.app.handle());
        tokio::pin!(quit);
        tokio::select! {
            biased;
            _ = &mut quit => panic!("保存中に終了しました"),
            _ = std::future::ready(()) => {}
        }
        drop(release);
        quit.await;
        assert!(!h.settings().auto_record_meetings);
        assert!(!item.is_checked().unwrap());
        assert_eq!(
            h.events("settings-changed").last().unwrap()["autoRecordMeetings"],
            false
        );
        save.await.unwrap().unwrap();
    });
    search.join().unwrap();
}

// [CMP-078][SET-005]
#[test]
fn companion_settings_waiting_for_search_allow_recording_controls_on_one_worker() {
    let h = Harness::new();
    h.save_settings(|settings| settings.companion = false);
    h.note("経費精算の手順", "");
    h.note("経費精算の例", "");
    h.save_settings(|settings| settings.companion = true);
    let note = h.note("録音中の会議", "");
    h.ok("start_recording", json!({ "noteId": note }));

    // 実行用スレッドが 1 本でも、設定保存が索引を待つ間に一時停止と停止を実行する。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let companion = h.app.state::<CompanionState>();
    let (release_search, search) = hold_note_search(&companion.indexer, &["経費精算".into()]);

    let mut settings = h.settings();
    settings.companion = false;
    let app = h.app.handle().clone();
    let save = runtime.spawn(async move {
        crate::commands::save_settings(app.clone(), app.state(), settings).await
    });
    wait_until("相棒をオフにした設定の保存", || {
        (!h.settings().companion).then_some(())
    });

    let app = h.app.handle().clone();
    let (completed, result) = mpsc::channel();
    let controls = runtime.spawn(async move {
        let paused = pause_recording(app.clone(), app.state()).await;
        let stopped = stop_by_user(&app, StopReason::UserMain).await;
        completed.send((paused, stopped)).unwrap();
    });
    let statuses = result.recv_timeout(WAIT);
    let save_finished = save.is_finished();
    drop(release_search);
    search.join().unwrap();
    assert!(!runtime.block_on(save).unwrap().unwrap().settings.companion);
    runtime.block_on(controls).unwrap();

    assert!(!save_finished, "検索が続く間は、設定保存が完了しない");
    let (paused, stopped) = statuses.expect("索引を待つ間に録音を操作できませんでした");
    assert_eq!(paused.unwrap().state, RecordingState::Paused);
    assert_eq!(stopped.state, RecordingState::Idle);
}

// [CMP-001]
#[test]
fn companion_ignores_candidate_utterances_that_arrive_while_finishing() {
    let h = Harness::new();
    let note = h.note("停止時の文字起こし", "");
    h.record_until_transcribed(&note);
    let before = h.transcriptions().len();
    *h.fixture.api.transcription_delay.lock().unwrap() = Duration::from_secs(2);
    *h.fixture.api.transcription_text.lock().unwrap() = Some(REQUEST.into());
    wait_until("停止までに送り始めた文字起こし", || {
        (h.transcriptions().len() > before).then_some(())
    });
    let stop = h.spawn("stop_recording", json!({}));
    wait_until("仕上げ中", || {
        (h.recording_state() == "finishing").then_some(())
    });
    assert!(stop.join().unwrap().is_ok());
    assert!(h
        .segments(&note)
        .iter()
        .any(|segment| segment["text"].as_str().unwrap().starts_with(REQUEST)));
    assert_eq!(view(&h, &note)["results"], json!([]));
    assert!(h.claude_requests().is_empty());
}

// [CMP-017][CMP-018][LOG-012][LOG-074][LOG-079]
#[test]
fn companion_reports_three_failures_once_and_auth_errors_stop_only_the_companion() {
    let h = Harness::new();
    let (_dir, _file) = folder(&h);
    let note = h.note("失敗時の録音", "");
    for status in [401, 403] {
        h.ok("start_recording", json!({ "noteId": note }));
        h.clear_events();
        let before = judgements(&h);
        h.fixture
            .api
            .companion_reply(|_| companion_response_text("形の違う応答"));
        for i in 0..4 {
            utter(&h, Speaker::Me, &format!("資料の手順 {i} はどこですか？"));
        }
        wait_until("連続した失敗の通知", || {
            h.events("companion-notice").last().cloned()
        });
        wait_until("4 回目の失敗", || {
            (judgements(&h) == before + 4).then_some(())
        });
        assert_eq!(h.events("companion-notice").len(), 1);
        assert!(h.events("companion-notice")[0]["message"]
            .as_str()
            .unwrap()
            .contains("応答の形が違います"));
        assert_eq!(view(&h, &note)["live"]["status"], "listening");

        h.fixture.api.companion_reply(move |body| {
            if status == 403 && body["max_tokens"] == JUDGE_MAX_TOKENS {
                return judgement(TITLE);
            }
            ResponseTemplate::new(status)
                .set_body_json(json!({ "error": { "message": "記録しない応答本文" } }))
        });
        utter(&h, Speaker::Them, REQUEST);
        let notice = wait_until("API キーの通知", || {
            h.events("companion-notice")
                .into_iter()
                .find(|notice| notice["openSettings"] == true)
        });
        assert!(notice["message"]
            .as_str()
            .unwrap()
            .contains(&format!("（HTTP {status}）")));
        assert_eq!(view(&h, &note)["live"]["status"], "apiKey");
        if status == 403 {
            assert_eq!(view(&h, &note)["live"]["badges"][0]["state"], "notFound");
        }
        utter(&h, Speaker::Me, "停止後に別の資料を教えてください。");
        let sent = h.transcriptions().len();
        wait_until("認証エラー後も文字起こし", || {
            (h.transcriptions().len() > sent).then_some(())
        });
        h.ok("stop_recording", json!({}));
        assert_eq!(
            judgements(&h) - before,
            5,
            "認証エラーの再試行も、新しい判定も行わない"
        );
        assert_eq!(h.events("companion-notice").len(), 2);
        let failure = h.debug_log_events("companion.failed").pop().unwrap();
        let op = if status == 401 { "judge" } else { "select" };
        assert_eq!(
            failure["fields"],
            json!({ "op": op, "kind": "api", "status": status })
        );
        assert!(h
            .debug_log_events("companion.stopped")
            .iter()
            .any(|line| line["fields"]["reason"] == "authError"));
        assert_eq!(selections(&h), usize::from(status == 403));
        assert!(!h.debug_log_text().contains("記録しない応答本文"));
    }
}

// [CMP-009][CMP-023][CMP-040]
#[test]
fn companion_bounds_concurrent_searches_and_counts_time_spent_waiting() {
    let h = Harness::new();
    let (_dir, _file) = folder(&h);
    let note = h.note("検索の順番", "");
    h.ok("start_recording", json!({ "noteId": note }));
    let n = AtomicUsize::new(0);
    h.fixture.api.companion_reply(move |body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement(&format!("手順{}", n.fetch_add(1, Ordering::Relaxed)))
        } else {
            companion_response(json!({ "choice": 0, "passage": "", "clues": [] }))
                .set_delay(Duration::from_secs(2))
        }
    });
    utter(&h, Speaker::Me, REQUEST);
    utter(&h, Speaker::Them, "経費精算の資料はありますか？");
    wait_until("2 件の選択が始まった状態", || {
        (selections(&h) == 2).then_some(())
    });
    let recorder = h.app.state::<RecorderState>();
    tauri::async_runtime::block_on(recorder.with_companion(|active| {
        *active.unwrap().search_timeout.lock().unwrap() = Duration::from_millis(250);
    }));
    utter(&h, Speaker::Me, "経費精算のマニュアルはどこですか？");
    let missed = wait_badge(&h, &note, "notFound");
    assert_eq!(missed["target"], "手順2");
    assert!(h.events("companion-updated").iter().any(|live| {
        live["badges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|badge| badge["target"] == "手順2" && badge["state"] == "searching")
    }));
    assert_eq!(selections(&h), 2, "待ち時間で打ち切った依頼は選択しない");
    wait_until("選択の回答がなしのバッジ", || {
        let live = &view(&h, &note)["live"];
        live["badges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|badge| badge["state"] == "notFound")
            .then_some(())
    });
    utter(&h, Speaker::Me, "経費精算のファイルはどこですか？");
    let timeout = wait_until("選択中の打ち切り", || {
        h.debug_log_events("companion.failed").pop()
    });
    assert_eq!(
        timeout["fields"],
        json!({ "op": "select", "kind": "timeout" })
    );
    assert_eq!(selections(&h), 3);
    h.ok("stop_recording", json!({}));
    assert_eq!(view(&h, &note)["results"], json!([]));
}

// [CMP-008][CMP-010][LOG-074][CMP-060]
#[test]
fn companion_stops_new_calls_after_the_hundredth_judgement() {
    let h = Harness::new();
    let note = h.note("上限の確認", "");
    let n = AtomicUsize::new(0);
    h.fixture
        .api
        .companion_reply(move |_| match n.fetch_add(1, Ordering::Relaxed) {
            0 => judgement("手順 Ａ"),
            1 => judgement("手順a"),
            99 => judgement("最後の手順"),
            _ => companion_response(json!({ "requested": false })),
        });
    h.ok("start_recording", json!({ "noteId": note }));
    utter(&h, Speaker::Me, REQUEST);
    wait_badge(&h, &note, "notFound");
    utter(&h, Speaker::Me, "前の手順も教えてください。");
    wait_until("繰り返しの判定", || {
        (h.debug_log_events("companion.finished").len() == 2).then_some(())
    });
    assert_eq!(
        view(&h, &note)["live"]["badges"].as_array().unwrap().len(),
        1
    );
    for i in 2..100 {
        utter(&h, Speaker::Me, &format!("手順の資料 {i} はどこですか？"));
    }
    wait_until("100 回目の判定結果", || {
        let live = &view(&h, &note)["live"];
        live["badges"]
            .as_array()?
            .iter()
            .find(|badge| badge["target"] == "最後の手順" && badge["state"] == "notFound")
            .cloned()
    });
    assert_eq!(view(&h, &note)["live"]["status"], "limit");
    utter(
        &h,
        Speaker::Them,
        "上限に達したあとの資料を教えてください。",
    );
    h.ok("stop_recording", json!({}));
    assert_eq!((judgements(&h), selections(&h)), (100, 0));
    assert_eq!(
        h.debug_log_events("companion.stopped")[0]["fields"]["reason"],
        "limit"
    );
}

/// 一時的な失敗のあとの再試行は、同じ 1 回に数える。100 回目の判定で上限に達したら、候補があっても選択を始めず、
/// そのバッジを「見つかりませんでした」にする。
// [CMP-010][CMP-061]
#[test]
fn a_retried_judgement_counts_once_and_no_selection_starts_after_the_limit() {
    let h = Harness::new();
    let (_dir, _file) = folder(&h);
    let note = h.note("再試行と上限", "");
    let n = AtomicUsize::new(0);
    h.fixture
        .api
        .companion_reply(move |_| match n.fetch_add(1, Ordering::Relaxed) {
            0 => ResponseTemplate::new(529),
            100 => judgement("経費精算の手順"),
            _ => companion_response(json!({ "requested": false })),
        });
    h.ok("start_recording", json!({ "noteId": note }));
    for i in 0..99 {
        utter(&h, Speaker::Me, &format!("手順の資料 {i} はどこですか？"));
    }
    wait_until("99 件の判定結果", || {
        (h.debug_log_events("companion.finished").len() == 99).then_some(())
    });
    assert_eq!(judgements(&h), 100, "再試行を含む要求の数");
    assert_eq!(view(&h, &note)["live"]["status"], "listening");

    utter(&h, Speaker::Me, REQUEST);
    let missed = wait_badge(&h, &note, "notFound");
    assert_eq!(missed["target"], "経費精算の手順");
    assert_eq!(view(&h, &note)["live"]["status"], "limit");
    assert_eq!((judgements(&h), selections(&h)), (101, 0));
    h.ok("stop_recording", json!({}));
}

/// 会議の検出で自動で始めた録音でも、相棒のウィンドウを帯で表示し、会議のポップアップを閉じても残す。
// [CMP-046][CMP-048]
#[test]
fn companion_window_opens_for_automatic_recording_and_stays_after_the_popup_is_closed() {
    let h = Harness::new();
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    assert_eq!(h.recording_state(), "recording");
    let opened = h.ok("get_companion_window_state", json!({}));
    assert_eq!(opened["mode"], "pill");

    h.close_recording_popup();
    assert!(h
        .app
        .get_webview_window(crate::background::POPUP_LABEL)
        .is_none());
    assert_eq!(h.ok("get_companion_window_state", json!({})), opened);
    assert!(h
        .app
        .get_webview_window(crate::companion::COMPANION_LABEL)
        .is_some());
    h.ok("stop_recording", json!({}));
}

/// 相棒のウィンドウの「ノートを開く」と「詳細」は、メインウィンドウを表示し、会議のポップアップと相棒のウィンドウを閉じない。
// [CMP-094][CMP-095]
#[test]
fn opening_the_main_window_from_the_companion_keeps_the_popup_and_the_companion_window() {
    let h = Harness::new();
    h.save_settings(|settings| settings.companion = false);
    h.save_settings(|settings| settings.companion = true);
    h.note("交通費の規程", "交通費の上限は 5000 円。");
    let index = &h.app.state::<CompanionState>().indexer;
    wait_until("過去ノートの索引", || {
        (!index.search(&["交通費".into()], None, 1).1.is_empty()).then_some(())
    });
    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            companion_response(json!({
                "requested": true, "target": "交通費の上限", "terms": ["交通費", "上限", "規程"], "period": "なし"
            }))
        } else {
            companion_response(json!({ "choice": 1, "passage": "交通費の上限は 5000 円。", "clues": ["交通費"] }))
        }
    });
    h.meeting(MeetingEvent::started(MeetingApp::Zoom));
    let status = h.ok("get_recording_status", json!({}));
    let note = status["noteId"].as_str().unwrap();
    utter(&h, Speaker::Me, "交通費の上限の資料はどこですか？");
    let segment = wait_badge(&h, note, "found")["result"]["segmentId"].clone();

    for (command, event) in [
        ("open_companion_note_in_main", "open-note"),
        ("open_companion_detail", "open-companion-detail"),
    ] {
        h.clear_events();
        h.ok(command, json!({ "noteId": note, "segmentId": segment }));
        assert_eq!(h.events("main-shown"), [Value::Null], "{command}");
        assert_eq!(h.events(event).len(), 1, "{command}");
        for label in [
            crate::background::POPUP_LABEL,
            crate::companion::COMPANION_LABEL,
        ] {
            assert!(h.app.get_webview_window(label).is_some(), "{label}");
        }
    }
    h.ok("stop_recording", json!({}));
}

// [CMP-046][CMP-094][CMP-095][CMP-052][CMP-098][CMP-053][LOG-075][LOG-076][LOG-079]
#[test]
fn companion_window_follows_manual_recording_collapse_close_actions_and_logs_without_content() {
    let h = Harness::new();
    let (_dir, file) = folder(&h);
    let past = h.note("交通費の規程", "交通費の上限は 5000 円。");
    let index = &h.app.state::<CompanionState>().indexer;
    wait_until("過去ノートの索引", || {
        (!index.search(&["交通費".into()], None, 1).1.is_empty()).then_some(())
    });

    // 相棒がオフのときは手動録音でもウィンドウを出さない
    h.save_settings(|s| s.companion = false);
    let off_note = h.note("相棒オフ", "");
    h.ok("start_recording", json!({ "noteId": off_note }));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    assert!(h
        .app
        .get_webview_window(crate::companion::COMPANION_LABEL)
        .is_none());
    h.ok("stop_recording", json!({}));

    // 相棒をオンに戻して手動録音を始めると帯で開く
    h.save_settings(|s| s.companion = true);
    wait_folder_index(&h, 1);
    wait_until("過去ノートの再索引", || {
        (!index.search(&["交通費".into()], None, 1).1.is_empty()).then_some(())
    });
    let note = h.note("手動録音の会議", "");
    h.ok("start_recording", json!({ "noteId": note }));
    let initial = h.ok("get_companion_window_state", json!({}));
    assert_eq!(initial["mode"], "pill");
    assert_eq!(initial["found"], json!([]));
    assert!(h
        .app
        .get_webview_window(crate::companion::COMPANION_LABEL)
        .is_some());
    // 本体のコマンドは、標準機能とプラグインの権限が少ない相棒のウィンドウからも呼べる
    let from_companion = h.ok_from(
        crate::companion::COMPANION_LABEL,
        "get_companion_window_state",
        json!({}),
    );
    assert_eq!(from_companion["mode"], "pill");

    // 1 件目が見つかり自動展開する
    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement("経費精算の手順")
        } else {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": ["経費精算"] }))
        }
    });
    utter(&h, Speaker::Them, REQUEST);
    let badge1 = wait_badge(&h, &note, "found");
    let seg1 = badge1["result"]["segmentId"].as_i64().unwrap();
    let expanded = h.ok("get_companion_window_state", json!({}));
    assert_eq!(expanded["mode"], "expanded");
    assert_eq!(expanded["found"].as_array().unwrap().len(), 1);

    // 詳細・ノートを開くの検証
    assert_eq!(
        h.ok(
            "open_companion_detail",
            json!({ "noteId": note, "segmentId": seg1 })
        ),
        Value::Null
    );
    let detail_events = h.events("open-companion-detail");
    assert_eq!(
        detail_events.last(),
        Some(&json!({ "noteId": note, "segmentId": seg1 }))
    );
    assert!(h
        .call(
            "open_companion_note_in_main",
            json!({ "noteId": note, "segmentId": seg1 })
        )
        .is_err());

    // 畳んで閉じたあとに 2 件目（過去ノート）が見つかると、自動展開せず新着の帯で出す
    assert_eq!(h.ok("collapse_companion_window", json!({}))["mode"], "pill");
    assert_eq!(h.ok("close_companion_window", json!({})), Value::Null);
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);

    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            companion_response(json!({
                "requested": true, "target": "交通費の上限", "terms": ["交通費", "上限", "規程"], "period": "なし"
            }))
        } else {
            companion_response(json!({ "choice": 1, "passage": "交通費の上限は 5000 円。", "clues": ["交通費"] }))
        }
    });
    utter(&h, Speaker::Me, "交通費の上限の資料はどこですか？");
    let seg2 = wait_until("2 件目の発見", || {
        let items = view(&h, &note)["results"].as_array()?.clone();
        (items.len() == 2).then(|| items[1]["segmentId"].as_i64().unwrap())
    });
    let pill_new = h.ok("get_companion_window_state", json!({}));
    assert_eq!(pill_new["mode"], "pill");
    assert_eq!(pill_new["hasUnreadNew"], true);
    assert_eq!(pill_new["freshSegmentId"], seg2);
    assert_eq!(
        h.ok(
            "open_companion_note_in_main",
            json!({ "noteId": note, "segmentId": seg2 })
        ),
        Value::Null
    );
    assert_eq!(
        h.events("open-note").last(),
        Some(&json!({ "noteId": past, "enhance": false }))
    );

    // 録音を止めるとウィンドウを閉じる
    h.ok("stop_recording", json!({}));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);

    // 保護状態・状態変化がログに記録され、資料名・パス・発言・探した言葉は含まれない
    let state_logs = h.debug_log_events("companion.window.state");
    assert!(
        state_logs.iter().any(|e| e["fields"]["state"] == "pill" && e["fields"]["trigger"] == "recordingStarted"),
        "{state_logs:?}"
    );
    assert!(
        state_logs
            .iter()
            .any(|e| e["fields"]["state"] == "expanded" && e["fields"]["trigger"] == "found"),
        "{state_logs:?}"
    );
    assert!(
        state_logs
            .iter()
            .any(|e| e["fields"]["state"] == "hidden" && e["fields"]["trigger"] == "userClose"),
        "{state_logs:?}"
    );
    assert!(
        state_logs
            .iter()
            .any(|e| e["fields"]["state"] == "closed"
                && e["fields"]["trigger"] == "recordingStopped"),
        "{state_logs:?}"
    );
    let prot_logs = h.debug_log_events("companion.window.protection");
    assert!(!prot_logs.is_empty(), "画面取り込み除外の記録が残る");

    let out = h.fixture.file("companion-window-bundle.zip");
    let _ = std::fs::remove_file(&out);
    h.ok("save_debug_bundle", json!({ "path": out }));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(out).unwrap()).unwrap();
    let mut all_logs = String::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        if entry.name().unwrap().starts_with("logs/") {
            entry.read_to_string(&mut all_logs).unwrap();
        }
    }
    assert!(all_logs.contains("companion.window.state"));
    assert!(all_logs.contains("companion.window.protection"));
    for (label, forbidden) in [
        ("TITLE", TITLE),
        ("PASSAGE", PASSAGE),
        ("REQUEST", REQUEST),
        ("探した言葉", "交通費の上限"),
        ("資料のパス", file.to_str().unwrap()),
    ] {
        assert!(
            !all_logs.contains(forbidden),
            "ログに本文が混入しています: {label}"
        );
    }
}

// [CMP-046][LOG-075]
#[test]
fn companion_window_closes_on_recording_failure_missing_key_and_app_quit() {
    let h = Harness::new();

    // Anthropic API キーが無いときはウィンドウを出さない
    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": "" }),
    );
    let note1 = h.note("キー未設定", "");
    h.ok("start_recording", json!({ "noteId": note1 }));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    h.ok("stop_recording", json!({}));

    // キーを入れて録音開始 → マイク異常（録音失敗による停止）で閉じる
    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": ANTHROPIC_KEY }),
    );
    let note2 = h.note("録音失敗で終了", "");
    h.ok("start_recording", json!({ "noteId": note2 }));
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );
    tauri::async_runtime::block_on(crate::recording::stop_now(
        h.app.handle(),
        StopReason::DeviceLost,
    ));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);

    // 録音中にアプリ終了処理に入ると閉じる
    let note3 = h.note("アプリ終了", "");
    h.ok("start_recording", json!({ "noteId": note3 }));
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );
    tauri::async_runtime::block_on(crate::background::prepare_quit(h.app.handle()));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    let state_logs = h.debug_log_events("companion.window.state");
    assert!(
        state_logs
            .iter()
            .any(|e| e["fields"]["state"] == "closed" && e["fields"]["trigger"] == "appQuit"),
        "{state_logs:?}"
    );
}

// [CMP-046][CMP-052][LOG-075][REC-032]
#[test]
fn companion_window_closes_and_logs_triggers_for_pause_disable_key_removal_external_close_and_auth_error(
) {
    let h = Harness::new();
    let (_dir, _file) = folder(&h);
    let note = h.note("各閉じる経路の確認", "");

    h.ok("start_recording", json!({ "noteId": note }));
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );

    // 利用者が手動で広げる（userExpand）→ OS 側から閉じられたときは hidden になり windowClosed を記録する
    assert_eq!(
        h.ok("expand_companion_window", json!({}))["mode"],
        "expanded"
    );
    crate::companion::window::on_window_close_requested(h.app.handle());
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    crate::companion::window::on_window_destroyed(h.app.handle());
    h.ok("stop_recording", json!({}));

    // 録音の一時停止で閉じ、再開で戻る（paused・companionResumed）
    let note2 = h.note("一時停止と設定とキーの確認", "");
    h.ok("start_recording", json!({ "noteId": note2 }));
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );
    h.ok("pause_recording", json!({}));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    h.ok("resume_recording", json!({}));
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );

    // 実行中の検索がある状態で設定をオフにすると閉じ、オフ前の遅延応答でも再び開かない（disabled）
    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement("遅延する手順")
        } else {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": ["経費精算"] }))
                .set_delay(Duration::from_secs(5))
        }
    });
    utter(&h, Speaker::Them, REQUEST);
    wait_until("選択が始まった状態", || {
        (selections(&h) == 1).then_some(())
    });
    // 相棒の検索のタスクは、終わるまで Claude のクライアントの設定を参照する。参照の数で、タスクの終了を知る
    let recorder = h.app.state::<RecorderState>();
    let client = tauri::async_runtime::block_on(
        recorder.with_companion(|live| live.unwrap().initialized_client_for_test()),
    )
    .unwrap();
    assert!(
        Arc::strong_count(&client) > 2,
        "検索のタスクがクライアントの設定を参照していない"
    );
    h.save_settings(|s| s.companion = false);
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    // 参照が、録音中の相棒とこのテストの 2 つになれば、検索のタスクはすべて終わっている
    wait_until("検索のタスクの終了", || {
        (Arc::strong_count(&client) == 2).then_some(())
    });
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);

    // 設定をオンに戻すと再表示する（companionResumed）
    h.save_settings(|s| s.companion = true);
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );
    // 相棒のオフ時に消去されたフォルダの索引が再作成されるのを待ってから以降の検索へ進む
    wait_folder_index(&h, 1);

    // 録音中に API キーを削除すると閉じ、入れ直すと再表示する（missingApiKey・companionResumed）
    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": "" }),
    );
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    h.ok(
        "set_api_key",
        json!({ "provider": "anthropic", "value": ANTHROPIC_KEY }),
    );
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );
    h.ok("stop_recording", json!({}));

    // 判定（401）と選択（403）の認証エラーでウィンドウを閉じ、authError を記録する
    for status in [401, 403] {
        let auth_note = h.note(&format!("認証エラー {status}"), "");
        h.ok("start_recording", json!({ "noteId": auth_note }));
        h.clear_events();
        assert_eq!(
            h.ok("get_companion_window_state", json!({}))["mode"],
            "pill"
        );
        let target = format!("認証確認{status}");
        h.fixture.api.companion_reply(move |body| {
            if status == 403 && body["max_tokens"] == JUDGE_MAX_TOKENS {
                return judgement(&target);
            }
            ResponseTemplate::new(status)
                .set_body_json(json!({ "error": { "message": "記録しないエラー本文" } }))
        });
        utter(&h, Speaker::Them, REQUEST);
        wait_until("認証エラーの通知", || {
            h.events("companion-notice")
                .into_iter()
                .find(|notice| notice["openSettings"] == true)
        });
        assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
        h.ok("stop_recording", json!({}));
    }

    let state_logs = h.debug_log_events("companion.window.state");
    for (expected_state, expected_trigger) in [
        ("expanded", "userExpand"),
        ("closed", "paused"),
        ("pill", "companionResumed"),
        ("closed", "disabled"),
        ("closed", "missingApiKey"),
        ("hidden", "windowClosed"),
        ("closed", "authError"),
    ] {
        assert!(
            state_logs.iter().any(|e| {
                e["fields"]["state"] == expected_state && e["fields"]["trigger"] == expected_trigger
            }),
            "ログに ({expected_state}, {expected_trigger}) がありません: {state_logs:?}"
        );
    }
    let auth_closes = state_logs
        .iter()
        .filter(|e| e["fields"]["state"] == "closed" && e["fields"]["trigger"] == "authError")
        .count();
    assert_eq!(
        auth_closes, 2,
        "401 と 403 の両方で authError の閉じる記録が出る"
    );
}

// [CMP-010][CMP-060][CMP-083][CMP-092][LOG-075]
#[test]
fn companion_window_handles_limit_for_zero_found_fortieth_select_and_concurrent_searches() {
    let h = Harness::new();
    let (_dir, _file) = folder(&h);

    // 1. 100 回の判定で資料が見つからず 0 件のまま上限に達すると、trigger: limit で閉じる
    let zero_note = h.note("上限0件", "");
    let n = AtomicUsize::new(0);
    h.fixture
        .api
        .companion_reply(move |_| match n.fetch_add(1, Ordering::Relaxed) {
            99 => judgement("百回目の手順"),
            _ => companion_response(json!({ "requested": false })),
        });
    h.ok("start_recording", json!({ "noteId": zero_note }));
    assert_eq!(
        h.ok("get_companion_window_state", json!({}))["mode"],
        "pill"
    );
    for i in 0..100 {
        utter(&h, Speaker::Me, &format!("手順の資料 {i} はどこですか？"));
    }
    wait_until("100 回目の判定完了", || {
        let live = &view(&h, &zero_note)["live"];
        live["badges"]
            .as_array()?
            .iter()
            .find(|badge| badge["target"] == "百回目の手順" && badge["state"] == "notFound")
            .cloned()
    });
    assert_eq!(view(&h, &zero_note)["live"]["status"], "limit");
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    let limit_logs = h.debug_log_events("companion.window.state");
    assert!(
        limit_logs
            .iter()
            .any(|e| e["fields"]["state"] == "closed" && e["fields"]["trigger"] == "limit"),
        "{limit_logs:?}"
    );
    h.ok("stop_recording", json!({}));

    // 2. 40 回目の選択で見つかった資料が相棒ウィンドウに表示され、帯に畳むと上限表示になる
    let fortieth_note = h.note("40回目で発見", "");
    let judge_n = AtomicUsize::new(0);
    let select_n = AtomicUsize::new(0);
    h.fixture.api.companion_reply(move |body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            let idx = judge_n.fetch_add(1, Ordering::Relaxed);
            judgement(&format!("単独手順{idx}"))
        } else {
            let idx = select_n.fetch_add(1, Ordering::Relaxed);
            if idx == 39 {
                companion_response(
                    json!({ "choice": 1, "passage": PASSAGE, "clues": ["経費精算"] }),
                )
                .set_delay(Duration::from_millis(200))
            } else {
                companion_response(json!({ "choice": 0, "passage": "", "clues": [] }))
            }
        }
    });
    h.ok("start_recording", json!({ "noteId": fortieth_note }));
    for i in 0..39 {
        utter(&h, Speaker::Me, &format!("単独の資料 {i} はどこですか？"));
    }
    wait_until("39 回目までの選択完了", || {
        let badges = view(&h, &fortieth_note)["live"]["badges"]
            .as_array()?
            .clone();
        (badges.len() == 39 && badges.iter().all(|b| b["state"] == "notFound")).then_some(())
    });
    utter(&h, Speaker::Them, "40 回目の資料はどこですか？");
    let found_40 = wait_badge(&h, &fortieth_note, "found");
    let seg_40 = found_40["result"]["segmentId"].as_i64().unwrap();
    assert_eq!(view(&h, &fortieth_note)["live"]["status"], "limit");
    let state_40 = h.ok("get_companion_window_state", json!({}));
    assert_eq!(state_40["mode"], "expanded");
    assert_eq!(state_40["limitReached"], true);
    assert_eq!(state_40["freshSegmentId"], seg_40);
    assert_eq!(state_40["found"].as_array().unwrap().len(), 1);
    assert_eq!(state_40["found"][0]["segmentId"], seg_40);

    // 帯に畳むと limitReached: true のままになり、一時停止で閉じ、再開しても上限のため開かない
    let collapsed = h.ok("collapse_companion_window", json!({}));
    assert_eq!(collapsed["mode"], "pill");
    assert_eq!(collapsed["limitReached"], true);
    h.ok("pause_recording", json!({}));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    h.ok("resume_recording", json!({}));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
    h.ok("stop_recording", json!({}));

    // 3. 並行して動く 39 回目と 40 回目の検索の両方で見つかった資料が、見つかった順で表示される
    let concurrent_note = h.note("並行検索の上限", "");
    let judge_n = AtomicUsize::new(0);
    h.fixture.api.companion_reply(move |body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            let idx = judge_n.fetch_add(1, Ordering::Relaxed);
            judgement(&format!("並行手順{idx}"))
        } else {
            companion_response(json!({ "choice": 0, "passage": "", "clues": [] }))
        }
    });
    h.ok("start_recording", json!({ "noteId": concurrent_note }));
    for i in 0..38 {
        utter(&h, Speaker::Me, &format!("並行の資料 {i} はどこですか？"));
    }
    wait_until("38 回目までの選択完了", || {
        let badges = view(&h, &concurrent_note)["live"]["badges"]
            .as_array()?
            .clone();
        (badges.len() == 38 && badges.iter().all(|b| b["state"] == "notFound")).then_some(())
    });

    // 39 回目は遅く、40 回目は速く終わる設定にして並行実行する
    let base_selections = selections(&h);
    let final_judge_n = AtomicUsize::new(0);
    h.fixture.api.companion_reply(move |body| {
        let prompt = body["messages"][0]["content"].as_str().unwrap_or_default();
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            if final_judge_n.fetch_add(1, Ordering::Relaxed) == 0 {
                judgement("並行最終A")
            } else {
                judgement("並行最終B")
            }
        } else if prompt.contains("並行最終A") {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": ["経費精算"] }))
                .set_delay(Duration::from_millis(1_200))
        } else {
            companion_response(json!({ "choice": 1, "passage": PASSAGE, "clues": ["経費精算"] }))
        }
    });
    utter(&h, Speaker::Them, "39 回目の並行資料はどこですか？");
    wait_until("39 回目の選択開始", || {
        (selections(&h) == base_selections + 1).then_some(())
    });
    utter(&h, Speaker::Me, "40 回目の並行資料はどこですか？");

    // 先に 40 回目が終わり、39 回目が検索中の間もウィンドウは閉じずに 40 回目の資料を表示する
    let seg_first = wait_until("40 回目の先行発見", || {
        let results = view(&h, &concurrent_note)["results"].as_array()?.clone();
        (results.len() == 1).then(|| results[0]["segmentId"].as_i64().unwrap())
    });
    assert_eq!(view(&h, &concurrent_note)["live"]["status"], "limit");
    let mid_state = h.ok("get_companion_window_state", json!({}));
    assert_eq!(mid_state["mode"], "expanded");
    assert_eq!(mid_state["limitReached"], true);
    assert_eq!(mid_state["found"].as_array().unwrap().len(), 1);
    assert_eq!(mid_state["found"][0]["segmentId"], seg_first);

    // 遅れて 39 回目も終わると、両方とも残り、後から見つかった 39 回目が一覧の先頭になる
    let seg_second = wait_until("39 回目の後続発見", || {
        let results = view(&h, &concurrent_note)["results"].as_array()?.clone();
        if results.len() != 2 {
            return None;
        }
        results
            .iter()
            .map(|r| r["segmentId"].as_i64().unwrap())
            .find(|&id| id != seg_first)
    });
    let final_state = h.ok("get_companion_window_state", json!({}));
    assert_eq!(final_state["mode"], "expanded");
    assert_eq!(final_state["limitReached"], true);
    assert_eq!(final_state["freshSegmentId"], seg_second);
    let found_ids: Vec<i64> = final_state["found"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["segmentId"].as_i64().unwrap())
        .collect();
    assert_eq!(found_ids, vec![seg_second, seg_first]);

    h.ok("stop_recording", json!({}));
    assert_eq!(h.ok("get_companion_window_state", json!({})), Value::Null);
}

/// 「設定を保存」でプロファイルを選んだ時点・録音を始めた時点・「索引を作り直す」で読み直し、オフにすると探さない。
/// ブックマークは、作業フォルダの中の架空のプロファイルから読む。
// [IDX-023][IDX-080][IDX-030][IDX-102]
#[test]
fn saving_recording_and_rebuilding_read_the_selected_browser_profile() {
    let h = Harness::new();
    let user_data = BrowserRoots::from_local_app_data(&h.fixture.file("browser"))
        .chrome
        .unwrap();
    let profile = user_data.join("IpcBrowser");
    std::fs::create_dir_all(&profile).unwrap();
    let write = |url: &str| {
        std::fs::write(
            profile.join("Bookmarks"),
            json!({ "version": 1, "roots": { "other": { "type": "folder", "name": "other", "children": [
                { "type": "url", "name": "架空の経費のページ", "url": url }
            ] } } })
            .to_string(),
        )
        .unwrap();
    };
    let indexer = h.app.state::<CompanionState>().indexer.clone();
    let wait_page = |url: &str| {
        wait_until(&format!("ブラウザの資料 {url}"), || {
            indexer.has_page(url).then_some(())
        });
    };
    write("https://first.example/");
    // テストの土台の索引は、相棒がオフの状態で始まる。オンへの切り替えで索引を動かす
    h.save_settings(|settings| settings.companion = false);
    h.save_settings(|settings| {
        settings.companion = true;
        settings.companion_browser = true;
        settings.browser_profiles = vec![ProfileRef {
            browser: BrowserKind::Chrome,
            dir: "IpcBrowser".into(),
        }];
    });
    wait_page("https://first.example/");

    write("https://recording.example/");
    // 前の読み直しを反映し終える前に録音を始めると読み直さないので、終わるのを待つ。
    // このプロファイルには履歴がないので、読み直しを終えると、読めなかった理由が入る
    wait_until("読み直しの終了", || {
        (!indexer.browser_failures().is_empty()).then_some(())
    });
    let note = h.note("録音中の会議", "");
    h.ok("start_recording", json!({ "noteId": note }));
    wait_page("https://recording.example/");
    h.ok("stop_recording", json!({}));

    write("https://rebuilt.example/");
    h.ok("rebuild_search_index", json!({}));
    wait_page("https://rebuilt.example/");

    h.save_settings(|settings| settings.companion_browser = false);
    assert!(!indexer.has_page("https://rebuilt.example/"));
    h.save_settings(|settings| settings.companion_browser = true);
    wait_page("https://rebuilt.example/");
    h.save_settings(|settings| settings.companion = false);
    assert!(!indexer.has_page("https://rebuilt.example/"));
}

/// 捨てるときに、ファイルとフォルダを消す。
struct RemoveOnDrop(Vec<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
        }
    }
}

/// 画面は、ブラウザの欄のチェックを入れるとプロファイルの一覧を取得する。この時点では履歴とブックマークを読まず、
/// 設定を保存した時点から読む。読み直しを始めたことは、デバッグ用のログで確かめる。
// [IDX-080]
#[test]
fn listing_browser_profiles_reads_nothing_until_the_settings_are_saved() {
    const BEFORE: &str = "https://before-save.example/";
    const AFTER: &str = "https://after-save.example/";
    let h = Harness::new();
    let user_data = BrowserRoots::from_local_app_data(&h.fixture.file("browser"))
        .chrome
        .unwrap();
    let profile = user_data.join("IpcToggle");
    std::fs::create_dir_all(&profile).unwrap();
    // ブラウザの置き場所はテストで共有するので、失敗したときも消す。
    let _files = RemoveOnDrop(vec![profile.clone(), user_data.join("Local State")]);
    std::fs::write(
        user_data.join("Local State"),
        json!({ "profile": { "info_cache": { "IpcToggle": { "name": "架空の仕事用" } } } })
            .to_string(),
    )
    .unwrap();
    let write = |url: &str| {
        std::fs::write(
            profile.join("Bookmarks"),
            json!({ "version": 1, "roots": { "other": { "type": "folder", "name": "other", "children": [
                { "type": "url", "name": "架空の経費のページ", "url": url }
            ] } } })
            .to_string(),
        )
        .unwrap();
    };
    write(BEFORE);
    h.save_settings(|settings| settings.companion = false);
    // 以前に選んだプロファイルが残っていて、ブラウザの欄だけがオフの状態
    h.save_settings(|settings| {
        settings.companion = true;
        settings.companion_browser = false;
        settings.browser_profiles = vec![ProfileRef {
            browser: BrowserKind::Chrome,
            dir: "IpcToggle".into(),
        }];
    });
    let indexer = h.app.state::<CompanionState>().indexer.clone();

    let listed = h.ok("get_browser_profiles", json!({}));
    assert!(listed
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|browser| browser["profiles"].as_array().unwrap())
        .any(|profile| profile["dir"] == "IpcToggle"));
    assert!(h.debug_log_events("companion.browser.started").is_empty());
    assert!(!indexer.has_page(BEFORE));

    // 一覧の取得で読み直していると、保存しても同じ選択は読み直さず、書き換えた後のページは索引に入らない
    write(AFTER);
    h.save_settings(|settings| settings.companion_browser = true);
    wait_until("保存した後の読み直し", || {
        indexer.has_page(AFTER).then_some(())
    });
    assert!(!indexer.has_page(BEFORE));
    assert_eq!(h.debug_log_events("companion.browser.started").len(), 1);
}

/// ブックマークのページは、答えの資料になり、索引にあるあいだだけ既定のブラウザで開ける。
/// AI には、クエリを除いた URL を送る。
// [CMP-031][CMP-079][IDX-024][IDX-026][IDX-086]
#[test]
fn a_bookmarked_page_is_found_and_opened_only_while_it_is_indexed() {
    const URL: &str = "http://wiki.example.com/expense?id=EXAMPLE";
    let h = Harness::new();
    let user_data = BrowserRoots::from_local_app_data(&h.fixture.file("browser"))
        .chrome
        .unwrap();
    let profile = user_data.join("IpcPages");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("Bookmarks"),
        json!({ "version": 1, "roots": { "other": { "type": "folder", "name": "other", "children": [
            { "type": "url", "name": TITLE, "url": URL }
        ] } } })
        .to_string(),
    )
    .unwrap();
    h.save_settings(|settings| settings.companion = false);
    h.save_settings(|settings| {
        settings.companion = true;
        settings.companion_browser = true;
        settings.browser_profiles = vec![ProfileRef {
            browser: BrowserKind::Chrome,
            dir: "IpcPages".into(),
        }];
    });
    let indexer = h.app.state::<CompanionState>().indexer.clone();
    wait_until("ブックマークの索引", || {
        indexer.has_page(URL).then_some(())
    });

    let note = h.note("会議の題名", "");
    h.ok("start_recording", json!({ "noteId": note }));
    h.fixture.api.companion_reply(|body| {
        if body["max_tokens"] == JUDGE_MAX_TOKENS {
            judgement("精算の手順")
        } else {
            companion_response(json!({ "choice": 1, "passage": TITLE, "clues": [] }))
        }
    });
    utter(&h, Speaker::Them, REQUEST);
    let badge = wait_badge(&h, &note, "found");
    let result = &badge["result"];
    assert_eq!(result["source"], "browser");
    assert_eq!(result["title"], TITLE);
    assert_eq!(result["location"], URL);
    let sent = h
        .claude_requests()
        .iter()
        .map(|body| body.to_string())
        .collect::<String>();
    assert!(sent.contains("ブラウザ（wiki.example.com）"), "{sent}");
    assert!(sent.contains("http://wiki.example.com/expense"), "{sent}");
    assert!(!sent.contains("id=EXAMPLE"), "{sent}");

    let args = json!({ "noteId": note, "segmentId": result["segmentId"] });
    assert!(h.call("open_companion_file", args.clone()).is_err());
    assert_eq!(h.ok("open_companion_page", args.clone()), Value::Null);
    let opened = std::fs::read_to_string(h.fixture.file("opened-urls.log")).unwrap();
    assert_eq!(opened.trim(), URL);
    h.ok("stop_recording", json!({}));

    h.save_settings(|settings| settings.companion_browser = false);
    assert_eq!(
        h.call("open_companion_page", args.clone()).unwrap_err(),
        "このページは、ブラウザの履歴とブックマークの索引にありません"
    );
    let opened = std::fs::read_to_string(h.fixture.file("opened-urls.log")).unwrap();
    assert_eq!(opened.trim(), URL, "索引にないページは開かない");
    assert_eq!(view(&h, &note)["results"][0]["location"], URL);
}

/// 一覧の取得を待っている間も、議事録・AI チャット・相棒の判定は進む。
// [SET-065]
#[test]
fn ai_work_does_not_wait_for_a_pending_model_list() {
    let h = Harness::new();
    let note = h.note("一覧の取得中の AI", "- メモ");
    h.record_until_transcribed(&note);
    *h.fixture.api.models_delay.lock().unwrap() = Duration::from_secs(12);
    let pending = h.spawn("refresh_model_list", json!({ "provider": "anthropic" }));
    wait_until("一覧の要求", || {
        (!h.requests("/anthropic/v1/models").is_empty()).then_some(())
    });

    let before = judgements(&h);
    utter(&h, Speaker::Them, REQUEST);
    wait_until("相棒の判定のリクエスト", || {
        (judgements(&h) > before).then_some(())
    });
    h.ok("stop_recording", json!({}));
    h.ok("enhance_note", json!({ "noteId": note }));
    h.ok(
        "send_chat_message",
        json!({ "noteId": note, "content": "決まったことは？" }),
    );
    assert!(
        !pending.is_finished(),
        "一覧の取得を待たずに AI の処理が終わる"
    );
    pending.join().unwrap().unwrap();
}

/// 一覧にあるモデルの項目に合わせて、相棒の要求を送る。
// [SET-022][CMP-068]
#[test]
fn companion_requests_follow_the_saved_model_list() {
    const MODEL: &str = "claude-new-9";

    let h = Harness::new();
    *h.fixture.api.models.lock().unwrap() = Some((
        200,
        json!({ "data": [{
            "id": MODEL, "line": "newline", "lifecycle": "active",
            "capabilities": {
                "effort": { "supported": false },
                "structured_outputs": { "supported": true }
            }
        }] }),
    ));
    h.ok("refresh_model_list", json!({ "provider": "anthropic" }));
    h.save_settings(|settings| settings.companion_model = MODEL.into());
    h.fixture
        .api
        .companion_reply(|_| companion_response(json!({ "requested": false })));
    let note = h.note("一覧のモデル", "");
    h.record_until_transcribed(&note);
    utter(&h, Speaker::Them, REQUEST);
    wait_until("判定のリクエスト", || {
        (judgements(&h) == 1).then_some(())
    });

    let body = h.claude_requests().pop().unwrap();
    assert_eq!(body["model"], MODEL);
    assert!(body["output_config"].get("effort").is_none(), "{body}");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    h.ok("stop_recording", json!({}));
}
