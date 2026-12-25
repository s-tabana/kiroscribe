//! アプリ内更新のコマンドと、自動の確認・ダウンロード。
//! 模擬の配布元が配るファイルはインストーラではないので、署名が正しくても、インストールの段階で必ず止まる
//! （模擬のランタイムではメインウィンドウが常に「表示中」なので、自動のインストールには進まない）。
//! 追加の署名（ML-DSA-65）の鍵は、テストの中で作る使い捨てのもの。

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _, PqdsaKeyPair, ML_DSA_65_SIGNING};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kiroscribe_core::time::now_ms;
use serde_json::{json, Value};
use tauri::Manager;
use tauri_plugin_updater::UpdaterExt;
use update_trust::Refusal;

use super::super::fixture::{
    mldsa65, update_manifest, update_package, wait_until, ClaudeReply, Harness, PACKAGE_SIGNATURE,
};
use crate::state::AppState;
use crate::update::verified::Checked;
use crate::update::{UpdateError, UpdateState};

/// `latest.json` をテストの中で差し替える配布元
const CHANGING: &str = "/update-changing/latest.json";
const ARTIFACT_MISMATCH: &str = "取得したファイルが、署名された内容と一致しません";

/// 両方の署名が正しい `latest.json`（バージョン 99.0.0）
fn valid_manifest(h: &Harness) -> Value {
    let url = format!("{}/update-changing/package", h.fixture.server_uri);
    update_manifest(PACKAGE_SIGNATURE, &url)
}

fn publish_bytes(h: &Harness, body: Vec<u8>) {
    *h.fixture.api.latest_json.lock().unwrap() = Some(body);
}

fn publish(h: &Harness, manifest: &Value) {
    publish_bytes(h, manifest.to_string().into_bytes());
}

/// 全部の環境向けの項目を変える。
fn change_platforms(manifest: &mut Value, change: impl Fn(&mut serde_json::Map<String, Value>)) {
    for platform in manifest["platforms"].as_object_mut().unwrap().values_mut() {
        change(platform.as_object_mut().unwrap());
    }
}

/// 製品の鍵でも試験用の鍵でもない鍵で作った追加の署名
fn mldsa65_by_another_key(version: &str) -> Value {
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
    mldsa65(&key, version, &update_package())
}

/// アプリが信頼しない鍵で作った、版を含む既存の署名（minisign の形式）
fn minisign_by_another_key(artifact: &[u8], version: &str) -> String {
    let key = Ed25519KeyPair::generate().unwrap();
    let signature = key.sign(artifact);
    let mut body = b"Ed".to_vec();
    body.extend_from_slice(b"otherkey");
    body.extend_from_slice(signature.as_ref());
    let comment = format!("timestamp:1\tfile:package.bin\tversion:{version}");
    let mut global = signature.as_ref().to_vec();
    global.extend_from_slice(comment.as_bytes());
    STANDARD.encode(format!(
        "untrusted comment: signature\n{}\ntrusted comment: {comment}\n{}\n",
        STANDARD.encode(body),
        STANDARD.encode(key.sign(&global).as_ref())
    ))
}

fn downloads(h: &Harness) -> usize {
    h.requests("/update-changing/package").len()
}

fn phases(h: &Harness) -> Vec<Value> {
    h.events("update-status")
        .iter()
        .map(|status| status["phase"].clone())
        .collect()
}

/// 中止後は変更番号が進み、更新の内容と進捗は開始前に戻る。
fn assert_status_restored(h: &Harness, before: &Value) -> Value {
    let after = h.ok("get_update_status", json!({}));
    assert!(after["revision"].as_u64().unwrap() > before["revision"].as_u64().unwrap());
    let mut expected = before.clone();
    expected["revision"] = after["revision"].clone();
    assert_eq!(after, expected, "中止後も新しいバージョンの知らせは残る");
    after
}

/// 自動の確認を始める（製品では、起動時に始まる）。
fn start_auto_check(h: &Harness) {
    crate::update::spawn_auto_check(h.app.handle().clone());
}

/// 自動更新の処理（定期処理が呼ぶものと同じ）を 1 回呼び、終わるまで待つ。
fn run_auto_update_step(h: &Harness) {
    tauri::async_runtime::block_on(crate::update::auto_update_step(h.app.handle()));
}

/// 手動の確認: 見つかれば状態に出し、確認できなければ理由を返す。
// [UPD-006][UPD-020]
#[test]
fn checking_by_hand_reports_the_result_or_the_reason() {
    let h = Harness::new();
    assert_eq!(
        h.ok("get_update_status", json!({}))["available"],
        Value::Null
    );
    let status = h.ok("check_for_update", json!({}));
    assert_eq!(status["available"]["version"], "99.0.0");
    assert_eq!(status["available"]["notes"], "- 模擬サーバーの更新");
    assert_eq!(
        (&status["phase"], &status["ready"]),
        (&json!("idle"), &json!(false))
    );
    assert!(status["checkedAt"].as_i64().unwrap() <= now_ms());
    assert_eq!(h.ok("get_update_status", json!({})), status);
    // 自動インストールがオフ（最初の値）なら、見つけても知らせるだけで、ダウンロードしない。
    // 定期処理を始めていないので、確認のあとに定期処理が行う自動更新の処理を、ここで呼ぶ
    run_auto_update_step(&h);
    assert!(h.requests("/update/package").is_empty());
    assert_eq!(
        h.ok("get_update_status", json!({})),
        status,
        "ダウンロードを始めている"
    );
    drop(h);

    let h = Harness::with_endpoint("/update-none/latest.json");
    let err = h.call("check_for_update", json!({})).unwrap_err();
    assert_eq!(
        err,
        "更新の情報を取得できませんでした。まだリリースが公開されていないか、一時的に取得できない状態です"
    );
    assert_eq!(
        h.ok("get_update_status", json!({}))["available"],
        Value::Null
    );
}

/// 自動の確認が失敗しても、画面には何も出さない。
// [UPD-002]
#[test]
fn a_failed_automatic_check_stays_silent() {
    let h = Harness::with_endpoint("/update-none/latest.json");
    start_auto_check(&h);
    wait_until("自動の確認", || {
        (!h.requests("/update-none/latest.json").is_empty()).then_some(())
    });
    h.wait_debug_log_event("update.check_failed", |_| true);
    // 確認の失敗を記録したあとの定期処理は、知らせもログも出さないため、処理の完了を知る手段がない。
    // そのため、固定の時間を待つ
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        h.events("update-status").is_empty(),
        "失敗を画面に知らせている"
    );
    let status = h.ok("get_update_status", json!({}));
    assert_eq!(
        (&status["available"], &status["checkedAt"]),
        (&Value::Null, &Value::Null)
    );
}

/// 録音中と AI の作成中は、更新を始めない（画面の確認をすり抜けても、本体が断る）。
// [UPD-008]
#[test]
fn updating_is_refused_while_recording_or_generating() {
    let h = Harness::new();
    h.ok("check_for_update", json!({}));
    let note = h.note("更新のテスト", "- メモ");

    h.ok("start_recording", json!({ "noteId": note }));
    for pause in [false, true] {
        if pause {
            h.ok("pause_recording", json!({}));
        }
        let err = h.call("install_update", json!({})).unwrap_err();
        assert_eq!(err, "録音を停止してから更新してください");
    }
    h.ok("stop_recording", json!({}));

    *h.fixture.api.claude.lock().unwrap() =
        ClaudeReply::text(&["# タイトル\n\n本文"]).after(Duration::from_millis(1500));
    let generating = h.spawn("enhance_note", json!({ "noteId": note }));
    wait_until("議事録の作成の開始", || {
        (h.claude_requests().len() == 1).then_some(())
    });
    let err = h.call("install_update", json!({})).unwrap_err();
    assert_eq!(
        err,
        "AI が議事録や回答を作成しています。終わってから更新してください"
    );
    generating.join().unwrap().unwrap();

    assert!(
        h.requests("/update/package").is_empty(),
        "断ったのにダウンロードしている"
    );
    assert!(
        phases(&h).iter().all(|phase| phase == "idle"),
        "{:?}",
        phases(&h)
    );
}

/// 署名の合わない更新は、ダウンロードしてもインストールしない。知らせは残り、もう一度試せる。
// [UPD-010][UPD-015][SEC-010]
#[test]
fn an_update_with_a_wrong_signature_is_not_installed() {
    let h = Harness::new();
    let status = h.ok("check_for_update", json!({}));
    let err = h.call("install_update", json!({})).unwrap_err();
    assert_eq!(
        err,
        "ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました"
    );
    assert_eq!(h.requests("/update/package").len(), 1);
    assert!(phases(&h).contains(&json!("downloading")));
    assert!(
        !phases(&h).contains(&json!("installing")),
        "署名を確かめる前に、インストールへ進んでいる"
    );
    // 元の状態に戻り、新しいバージョンの知らせは残る（もう一度試せる）
    assert_status_restored(&h, &status);
    let err = h.call("install_update", json!({})).unwrap_err();
    assert!(err.contains("署名を確認できなかった"), "{err}");
    assert_eq!(
        h.requests("/update/package").len(),
        2,
        "失敗したファイルを使い回さず、ダウンロードからやり直す"
    );
    // 更新のための再起動の印を残していない（次の起動を、更新の直後として扱わない）
    let state = h.app.state::<AppState>();
    assert_eq!(
        crate::update::take_restart(&state.db(), "0.1.0", now_ms()),
        None
    );
}

/// 署名が正しくても、ダウンロードの間に録音が始まっていたら、インストールせずに中止する。
// [UPD-011][UPD-015]
#[test]
fn a_recording_started_during_the_download_stops_the_install() {
    let h = Harness::with_endpoint("/update-signed-slow/latest.json");
    h.set_key(
        kiroscribe_core::secrets::Provider::OpenAi,
        super::super::fixture::OPENAI_KEY,
    );
    let note = h.note("更新のテスト", "");
    let status = h.ok("check_for_update", json!({}));

    let installing = h.spawn("install_update", json!({}));
    wait_until("ダウンロードの開始", || {
        phases(&h).contains(&json!("downloading")).then_some(())
    });
    // 更新の進行中は、もう 1 つ始められない
    assert_eq!(
        h.call("install_update", json!({})).unwrap_err(),
        "更新を実行中です"
    );
    h.ok("start_recording", json!({ "noteId": note }));
    assert_eq!(
        installing.join().unwrap().unwrap_err(),
        "録音を停止してから更新してください"
    );
    assert!(!phases(&h).contains(&json!("installing")));
    assert_eq!(h.recording_state(), "recording", "録音を止めている");
    let status = assert_status_restored(&h, &status);
    h.ok("stop_recording", json!({}));

    // 録音していなければ、署名の確認を通ってインストールへ進む（このファイルはインストーラではないので、そこで止まる）
    let err = h.call("install_update", json!({})).unwrap_err();
    assert!(
        err.starts_with("更新をインストールできませんでした: "),
        "{err}"
    );
    assert!(phases(&h).contains(&json!("installing")));
    assert_status_restored(&h, &status);
}

/// 自動インストールの設定: オフなら知らせるだけ。オンにすると、すぐダウンロードして署名を確かめておく。
/// オフに戻すと、ダウンロード済みのファイルを捨てて、知らせるだけに戻る。
// [UPD-020][UPD-021][UPD-022][UPD-026][IPC-008][LOG-019][LOG-023][LOG-024]
#[test]
fn automatic_download_follows_the_setting_without_a_restart() {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    assert!(!h.settings().auto_update, "最初はオフ");
    start_auto_check(&h);
    let found = wait_until("自動の確認で見つかる", || {
        h.events("update-status")
            .into_iter()
            .find(|status| status["available"]["version"] == "99.0.0")
    });
    // 定期処理が、確認のあとの自動更新の判断を書くまで待つ。同じ処理をもう一度呼んで、終わるのを待っても変わらない
    h.wait_debug_log_event("update.auto_decision", |line| {
        line["fields"]["reason"] == "autoOff"
    });
    run_auto_update_step(&h);
    assert_eq!(
        h.debug_log_events("update.auto_decision").len(),
        1,
        "同じ版で同じ理由が続くあいだは、判断を繰り返して書かない"
    );
    assert!(
        h.requests("/update-signed/package").is_empty(),
        "オフなのにダウンロードしている"
    );
    let status = h.ok("get_update_status", json!({}));
    assert_eq!(status["ready"], false);
    assert_eq!(
        status["revision"], found["revision"],
        "オフなのにダウンロードを始めている"
    );

    // オンにして保存すると、利用者の操作なしでダウンロードし、署名を確かめておく
    h.clear_events();
    let saved = h.save_settings(|settings| settings.auto_update = true);
    assert_eq!(saved["autoUpdate"], true);
    wait_until("ダウンロードと署名の確認", || {
        (h.ok("get_update_status", json!({}))["ready"] == true).then_some(())
    });
    assert_eq!(h.requests("/update-signed/package").len(), 1);
    assert!(
        phases(&h).contains(&json!("downloading")),
        "ダウンロードの間の進み具合を知らせる: {:?}",
        phases(&h)
    );
    assert!(
        h.events("update-status")
            .iter()
            .any(|status| status["downloadedBytes"] == update_package().len()),
        "受け取った大きさを知らせる"
    );
    // メインウィンドウを表示している間は、インストールへ進まない。
    // 定期処理がダウンロードのあとの判断を書くまで待ち、同じ処理をもう一度呼んで、終わるのを待つ
    let decision = h.wait_debug_log_event("update.auto_decision", |line| {
        line["fields"]["downloaded"] == true
    });
    assert_eq!(decision["fields"]["reason"], "windowVisible");
    run_auto_update_step(&h);
    let status = h.ok("get_update_status", json!({}));
    assert_eq!(
        (&status["phase"], &status["ready"]),
        (&json!("idle"), &json!(true))
    );
    assert!(!phases(&h).contains(&json!("installing")));
    assert!(
        h.debug_log_events("update.installing").is_empty(),
        "インストールを見送った回は update.installing を書かない"
    );
    // 「更新を確認」をもう一度押しても、同じバージョンならダウンロードし直さない
    let checked = h.ok("check_for_update", json!({}));
    assert_eq!(
        checked["ready"], true,
        "ダウンロード済みのファイルを捨てている"
    );
    run_auto_update_step(&h);
    assert_eq!(
        h.ok("get_update_status", json!({})),
        checked,
        "ダウンロードし直している"
    );
    assert_eq!(h.requests("/update-signed/package").len(), 1);

    // オフに戻すと、待つのをやめて、知らせるだけに戻る
    let saved = h.save_settings(|settings| settings.auto_update = false);
    assert_eq!(saved["autoUpdate"], false);
    let status = h.ok("get_update_status", json!({}));
    assert_eq!(status["ready"], false);
    assert_eq!(
        status["available"]["version"], "99.0.0",
        "新しいバージョンの知らせは残す"
    );
    assert_eq!(h.events("update-status").last().unwrap()["ready"], false);
}

/// 手動で取得したファイルの署名が合わないときは、次の確認が成功するまで自動で再取得しない。
// [UPD-010][UPD-015][UPD-021]
#[test]
fn failed_manual_download_waits_for_a_successful_check_before_downloading_again() {
    let h = Harness::new();
    let step = || tauri::async_runtime::block_on(crate::update::auto_update_step(h.app.handle()));
    let downloads = || h.requests("/update/package").len();
    h.save_settings(|settings| settings.auto_update = true);
    let status = h.ok("check_for_update", json!({}));
    assert_eq!(downloads(), 0);

    let err = h.call("install_update", json!({})).unwrap_err();
    assert!(err.contains("署名を確認できなかった"), "{err}");
    assert_eq!(downloads(), 1);
    assert_status_restored(&h, &status);
    step();
    assert_eq!(downloads(), 1, "次の確認を待たずにダウンロードしている");

    h.ok("check_for_update", json!({}));
    step();
    assert_eq!(downloads(), 2);
}

/// 手動でのインストールに失敗した後は、次の更新確認が成功するまで自動では再試行しない。
// [UPD-015][UPD-021][UPD-023][UPD-026]
#[test]
fn failed_manual_install_waits_for_a_successful_check_before_downloading_again() {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    // 定期処理を直接呼び出し、設定の変更とインストールの前後に実行する順序を固定する。
    let step = || tauri::async_runtime::block_on(crate::update::auto_update_step(h.app.handle()));
    let downloads = || h.requests("/update-signed/package").len();
    h.ok("check_for_update", json!({}));
    for enabled in [true, false, true] {
        h.save_settings(|settings| settings.auto_update = enabled);
        step();
        assert_eq!(h.ok("get_update_status", json!({}))["ready"], enabled);
    }
    assert_eq!(downloads(), 2);

    let err = h.call("install_update", json!({})).unwrap_err();
    assert!(
        err.starts_with("更新をインストールできませんでした: "),
        "{err}"
    );
    let failed = h.ok("get_update_status", json!({}));
    assert_eq!(failed["phase"], "idle");
    assert_eq!(failed["ready"], false);
    assert!(failed["available"].is_object());
    assert_eq!(downloads(), 2);
    step();
    assert_eq!(downloads(), 2, "次の確認を待たずにダウンロードしている");
    assert_eq!(h.ok("get_update_status", json!({})), failed);

    h.ok("check_for_update", json!({}));
    step();
    assert_eq!(downloads(), 3);
    assert_eq!(h.ok("get_update_status", json!({}))["ready"], true);
}

/// 自動インストールがオンでも、署名の合わない更新は持たない。そのことは画面に知らせず、すぐには試し直さない。
// [UPD-021][UPD-027]
#[test]
fn an_automatic_download_with_a_wrong_signature_is_dropped_silently() {
    let h = Harness::new();
    h.save_settings(|settings| settings.auto_update = true);
    start_auto_check(&h);
    wait_until("自動のダウンロード", || {
        (!h.requests("/update/package").is_empty()).then_some(())
    });
    wait_until("ダウンロードの後始末", || {
        (h.events("update-status").last()?["phase"] == "idle").then_some(())
    });
    let status = h.ok("get_update_status", json!({}));
    assert_eq!(status["ready"], false, "署名の合わないファイルを持っている");
    assert_eq!(
        status["available"]["version"], "99.0.0",
        "新しいバージョンの知らせ（「更新」ボタン）は残す"
    );
    assert!(!phases(&h).contains(&json!("installing")));
    // 失敗は、更新の状態のほかには何も知らせない。次に確認できるまで、自動では試し直さない
    assert!(h.events("recording-error").is_empty());
    h.save_settings(|settings| settings.my_name = "田中".into());
    // 定期処理の次の回にあたる処理を呼んで、終わるのを待っても、試し直さない
    run_auto_update_step(&h);
    assert_eq!(
        h.ok("get_update_status", json!({}))["phase"],
        "idle",
        "ダウンロードを始めている"
    );
    assert_eq!(h.requests("/update/package").len(), 1);
    // 利用者がボタンを押して更新することはできる（署名が合わないので、理由を知らせて止まる）
    assert!(h
        .call("install_update", json!({}))
        .unwrap_err()
        .contains("署名を確認できなかった"));
}

/// 自動で更新したあとの知らせは、メインウィンドウを表示しているときに 1 回だけ渡す。
// [IPC-015][IPC-016]
#[test]
fn the_notice_after_an_automatic_update_is_handed_over_once() {
    let h = Harness::new();
    assert_eq!(
        h.ok("take_update_notice", json!({})),
        Value::Null,
        "知らせるものがなければ null"
    );
    {
        // 自動で 0.0.9 から更新して起動し直した直後の状態（模擬のアプリのバージョンは 0.1.0）
        let state = h.app.state::<AppState>();
        let db = state.db();
        crate::update::mark_auto_restart(&db, "0.0.9", "0.1.0", now_ms());
        assert_eq!(
            crate::update::take_restart(&db, "0.1.0", now_ms()),
            Some(crate::update::Restart::Auto)
        );
    }
    assert_eq!(h.ok("take_update_notice", json!({})), "0.1.0");
    assert_eq!(
        h.ok("take_update_notice", json!({})),
        Value::Null,
        "2 回目は渡さない"
    );

    // 閉じていたメインウィンドウを表示したときは、画面に知らせる（画面は、そこで知らせを受け取りに来る）
    assert!(h.events("main-shown").is_empty());
    h.ok("open_settings_from_popup", json!({}));
    assert_eq!(h.events("main-shown"), [Value::Null]);
}

fn ready_update() -> Harness {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    h.save_settings(|settings| settings.auto_update = true);
    h.ok("check_for_update", json!({}));
    tauri::async_runtime::block_on(crate::update::auto_update_step(h.app.handle()));
    assert_eq!(h.ok("get_update_status", json!({}))["ready"], true);
    h.clear_events();
    h
}

// [UPD-012][TRY-004]
#[test]
fn manual_install_waits_for_the_tray_save() {
    let h = ready_update();
    let install = crate::update::install_update(h.app.handle().clone());
    let err = super::misc::assert_waits_for_tray_save(&h, install).unwrap_err();
    assert!(err.0.starts_with("更新をインストールできませんでした"));
    assert!(phases(&h).contains(&json!("installing")));
}

// [UPD-022][TRY-004]
#[test]
fn automatic_install_waits_for_the_tray_save_before_checking_visibility() {
    let h = ready_update();
    super::misc::assert_waits_for_tray_save(&h, crate::update::auto_update_step(h.app.handle()));
    // 模擬のウィンドウは表示中なので、保存後もインストールは見送る。
    assert!(!phases(&h).contains(&json!("installing")));
    assert_eq!(h.ok("get_update_status", json!({}))["ready"], true);
}

/// 追加の署名が合格しない更新は知らせず、手動の確認には理由を返す。記録には種類と版だけを書く。
// [UPD-034][LOG-020][LOG-021][SEC-010]
#[test]
fn an_update_without_a_valid_additional_signature_is_not_offered() {
    let h = Harness::with_endpoint(CHANGING);
    let valid = valid_manifest(&h);
    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("mldsa65");
    let mut other_key = valid.clone();
    other_key["mldsa65"] = mldsa65_by_another_key("99.0.0");
    let mut other_version = valid.clone();
    other_version["version"] = json!("99.0.1");

    for (latest, message, cause) in [
        (
            missing,
            "追加の署名がないか、形式が正しくありません",
            "envelope",
        ),
        (other_key, "追加の署名を確認できませんでした", "signature"),
        (
            other_version,
            "署名された内容と更新情報の版が一致しません",
            "versionMismatch",
        ),
    ] {
        publish(&h, &latest);
        assert_eq!(h.call("check_for_update", json!({})).unwrap_err(), message);
        assert_eq!(
            h.ok("get_update_status", json!({}))["available"],
            Value::Null
        );
        let line = h.wait_debug_log_event("update.check_failed", |line| {
            line["fields"]["cause"] == cause
        });
        assert_eq!(line["fields"]["kind"], "signature");
        assert_eq!(line["fields"]["version"], latest["version"]);
    }
    assert_eq!(downloads(&h), 0);
    assert_eq!(
        h.call("install_update", json!({})).unwrap_err(),
        "新しいバージョンは見つかっていません。先に更新を確認してください"
    );
    let log = h.debug_log_text();
    for hidden in [
        valid["mldsa65"]["statement"].as_str().unwrap(),
        valid["mldsa65"]["signatures"][0].as_str().unwrap(),
        PACKAGE_SIGNATURE,
        "模擬サーバーの更新",
    ] {
        assert!(!log.contains(hidden), "記録に残っている: {hidden}");
    }
}

/// 自動の確認が追加の署名で断っても画面には何も出さず、30 分後に確かめ直す。
// [UPD-034][UPD-002][UPD-027]
#[test]
fn an_automatic_check_refuses_silently_and_retries_in_30_minutes() {
    let h = Harness::with_endpoint(CHANGING);
    let mut latest = valid_manifest(&h);
    latest.as_object_mut().unwrap().remove("mldsa65");
    publish(&h, &latest);
    h.save_settings(|settings| settings.auto_update = true);
    h.clear_events();

    let started = now_ms();
    start_auto_check(&h);
    h.wait_debug_log_event("update.check_failed", |line| {
        line["fields"]["cause"] == "envelope"
    });
    // 確認の失敗を記録したあとの定期処理は、知らせもログも出さないため、固定の時間を待つ
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        h.events("update-status").is_empty(),
        "失敗を画面に知らせている"
    );
    assert_eq!(downloads(&h), 0);
    let state = h.app.state::<UpdateState>();
    assert!(!state.check_due(started + 29 * 60 * 1000));
    assert!(state.check_due(now_ms() + 30 * 60 * 1000));
}

/// 後の確認が不合格でも、前に見つけた更新とダウンロードしたファイルは残す。
/// 同じバージョンで記述が変わったら、ダウンロードしたファイルは使わない。
// [UPD-034][UPD-036]
#[test]
fn a_downloaded_file_is_kept_after_a_refused_check_but_not_after_a_changed_statement() {
    let h = Harness::with_endpoint(CHANGING);
    let valid = valid_manifest(&h);
    publish(&h, &valid);
    h.save_settings(|settings| settings.auto_update = true);
    h.ok("check_for_update", json!({}));
    run_auto_update_step(&h);
    assert_eq!(h.ok("get_update_status", json!({}))["ready"], true);

    let mut refused = valid.clone();
    refused["mldsa65"] = mldsa65_by_another_key("99.0.0");
    publish(&h, &refused);
    h.call("check_for_update", json!({})).unwrap_err();
    let status = h.ok("get_update_status", json!({}));
    assert_eq!(
        (&status["ready"], &status["available"]["version"]),
        (&json!(true), &json!("99.0.0"))
    );

    // 記述が同じなら、署名のバイト列が違ってもファイルを残す
    publish(&h, &valid_manifest(&h));
    assert_eq!(h.ok("check_for_update", json!({}))["ready"], true);

    let mut changed = valid.clone();
    changed["mldsa65"] = mldsa65(super::super::mldsa65_key(), "99.0.0", &[8; 4096]);
    publish(&h, &changed);
    assert_eq!(h.ok("check_for_update", json!({}))["ready"], false);
    assert_eq!(downloads(&h), 1);
    run_auto_update_step(&h);
    assert_eq!(downloads(&h), 2, "新しい記述で取り直す");
    assert_eq!(h.ok("get_update_status", json!({}))["ready"], false);
}

/// 記述と大きさか内容が違うファイルは、既存の署名が正しくてもインストールしない。
// [UPD-035][UPD-015][UPD-027][SEC-010]
#[test]
fn a_package_that_differs_from_the_statement_is_not_installed() {
    // 同じ大きさで内容が違う記述と、ファイルより小さい大きさの記述
    for described in [vec![8; 4096], vec![7; 4095]] {
        let h = Harness::with_endpoint(CHANGING);
        let mut latest = valid_manifest(&h);
        latest["mldsa65"] = mldsa65(super::super::mldsa65_key(), "99.0.0", &described);
        publish(&h, &latest);

        let status = h.ok("check_for_update", json!({}));
        assert_eq!(
            h.call("install_update", json!({})).unwrap_err(),
            ARTIFACT_MISMATCH
        );
        assert_status_restored(&h, &status);
        let line = h.wait_debug_log_event("update.download_failed", |_| true);
        assert_eq!(
            (&line["fields"]["kind"], &line["fields"]["cause"]),
            (&json!("signature"), &json!("artifact"))
        );
        assert_eq!(line["fields"]["version"], "99.0.0");

        // 自動では、画面に知らせない
        h.save_settings(|settings| settings.auto_update = true);
        h.ok("check_for_update", json!({}));
        run_auto_update_step(&h);
        assert_eq!(h.ok("get_update_status", json!({}))["ready"], false);
        assert_eq!(downloads(&h), 2);
        assert!(!phases(&h).contains(&json!("installing")));
    }
}

/// 追加の署名が正しくても、既存の署名が無いか、別の鍵のものならインストールしない。
// [UPD-010][UPD-015][SEC-010]
#[test]
fn an_update_without_a_valid_existing_signature_is_not_installed() {
    let h = Harness::with_endpoint(CHANGING);
    let mut other_key = valid_manifest(&h);
    let signature = minisign_by_another_key(&update_package(), "99.0.0");
    change_platforms(&mut other_key, |platform| {
        platform.insert("signature".into(), json!(signature));
    });
    publish(&h, &other_key);
    h.ok("check_for_update", json!({}));
    assert_eq!(
        h.call("install_update", json!({})).unwrap_err(),
        "ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました"
    );

    let mut missing = valid_manifest(&h);
    change_platforms(&mut missing, |platform| {
        platform.remove("signature");
    });
    publish(&h, &missing);
    let err = h.call("check_for_update", json!({})).unwrap_err();
    assert!(err.starts_with("更新を確認できませんでした: "), "{err}");
    assert_eq!(downloads(&h), 1);
    assert!(!phases(&h).contains(&json!("installing")));
}

/// 1 バイト違うファイルは、既存の署名と記述のそれぞれが単独で断る。
// [UPD-010][UPD-035]
#[test]
fn one_changed_byte_is_refused_by_each_signature_alone() {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    let package = update_package();
    let mut changed = package.clone();
    changed[3] ^= 1;

    let manifest = update_manifest(
        PACKAGE_SIGNATURE,
        &format!("{}/update-signed/package", h.fixture.server_uri),
    );
    let update = h
        .app
        .handle()
        .updater_builder()
        .build()
        .unwrap()
        .restore_update(manifest.clone())
        .unwrap()
        .unwrap();
    assert!(update.verify(&package).is_ok());
    assert!(update.verify(&changed).is_err());

    let policy = update_trust::Policy {
        product: "kiroscribe",
        os: "windows",
        arch: "x86_64",
        kind: "nsis",
        max_size: update_trust::MAX_ARTIFACT_BYTES,
        public_keys: vec![super::super::mldsa65_key().public_key().as_ref().to_vec()],
    };
    let current = h.app.package_info().version.clone();
    let statement = policy
        .verify(manifest.get("mldsa65"), "99.0.0", &current)
        .unwrap();
    assert_eq!(statement.check_artifact(&package), Ok(()));
    assert_eq!(statement.check_artifact(&changed), Err(Refusal::Artifact));
}

/// 大きさを示さずに送り続ける配布元。URL を返す。接続が閉じられると送るのをやめる。
fn endless_package_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/package", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.read(&mut [0; 4096]);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        while stream.write_all(&[7; 1024]).is_ok() {}
    });
    url
}

/// 記述の大きさを超えて送り続ける配布元からは、記述の大きさを超える分を受け取らずに中止する。
// [UPD-033][UPD-035]
#[test]
fn a_package_download_stops_at_the_size_in_the_statement() {
    let h = Harness::with_endpoint(CHANGING);
    let mut latest = valid_manifest(&h);
    let url = endless_package_server();
    change_platforms(&mut latest, |platform| {
        platform.insert("url".into(), json!(url));
    });
    publish(&h, &latest);
    let checked = tauri::async_runtime::block_on(crate::update::fetch_latest(h.app.handle()));
    let Ok(Checked::Available(update)) = checked else {
        panic!("更新が見つかりません");
    };
    // 上限が効かないときに終わらなくならないよう、短い時間の上限を付ける
    let client = update_trust::limited_fetch::client_builder(Duration::from_secs(2), false)
        .build()
        .unwrap();
    let mut received = 0;
    let result = tauri::async_runtime::block_on(update.download(&client, |bytes, _| {
        received += bytes;
        assert!(
            received <= update_package().len(),
            "記述の大きさを超えて受け取った: {received}"
        );
    }));
    assert!(matches!(
        result,
        Err(UpdateError::Refused {
            refusal: Refusal::Artifact,
            ..
        })
    ));
}

/// 確認の取得は 30 秒、配布物の取得は 30 分で打ち切る。
// [UPD-003][UPD-009][UPD-033]
#[test]
fn the_check_and_the_download_have_their_own_time_limits() {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    let checked = tauri::async_runtime::block_on(crate::update::fetch_latest(h.app.handle()));
    let Ok(Checked::Available(update)) = checked else {
        panic!("更新が見つかりません");
    };
    tauri::async_runtime::block_on(crate::update::download(h.app.handle(), &update)).unwrap();
    let clients = h.app.state::<UpdateState>().built_clients();
    assert_eq!(clients.len(), 2, "{clients:?}");
    // reqwest の `Client` の Debug の出力にある時間の上限
    for (client, limit) in clients.iter().zip(["30s", "1800s"]) {
        assert!(
            client.contains(&format!("TotalTimeout: {limit}")),
            "{client}"
        );
    }
}

/// ダウンロードの後にファイルが変わったら、インストールの直前の照合で断る。
// [UPD-035][UPD-027]
#[test]
fn the_file_is_checked_again_just_before_installing() {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    let checked = tauri::async_runtime::block_on(crate::update::fetch_latest(h.app.handle()));
    let Ok(Checked::Available(update)) = checked else {
        panic!("更新が見つかりません");
    };
    let package = tauri::async_runtime::block_on(crate::update::download(h.app.handle(), &update));
    let mut package = Arc::try_unwrap(package.unwrap()).ok().unwrap();
    package.flip_first_byte();
    let err = update.install(&package).unwrap_err();
    assert!(
        matches!(
            err,
            UpdateError::Refused {
                refusal: Refusal::Artifact,
                ..
            }
        ),
        "{err:?}"
    );
}

/// 更新の情報が今と同じバージョンなら、追加の署名を調べて記録だけに書く。古いバージョンは調べない。
// [UPD-037][UPD-005][LOG-021]
#[test]
fn the_same_version_is_only_checked_and_logged() {
    let h = Harness::with_endpoint(CHANGING);
    let current = h.app.package_info().version.to_string();
    let publish_version = |version: &str, added: Value| {
        let mut latest = valid_manifest(&h);
        latest["version"] = json!(version);
        latest["mldsa65"] = added;
        publish(&h, &latest);
    };
    let test_key = mldsa65(super::super::mldsa65_key(), &current, &update_package());
    for (added, passed) in [(test_key, true), (mldsa65_by_another_key(&current), false)] {
        publish_version(&current, added);
        let status = h.ok("check_for_update", json!({}));
        assert_eq!(status["available"], Value::Null);
        assert!(status["checkedAt"].is_i64());
        let line = h.wait_debug_log_event("update.self_checked", |line| {
            line["fields"]["passed"] == passed
        });
        assert_eq!(line["fields"]["version"], current.as_str());
        let state = h.app.state::<UpdateState>();
        assert!(!state.check_due(now_ms() + 5 * 60 * 60 * 1000));
    }

    publish_version("0.0.9", mldsa65_by_another_key("0.0.9"));
    h.ok("check_for_update", json!({}));
    assert_eq!(h.debug_log_events("update.self_checked").len(), 2);
}

/// https でない配布元は、設定で許さない限り、接続もしない。
// [UPD-033][SEC-010]
#[test]
fn an_http_endpoint_is_refused_unless_the_setting_allows_it() {
    let h = Harness::with_endpoint("/update-signed/latest.json");
    let updater = json!({
        "pubkey": "unused",
        "endpoints": [format!("{}/update-signed/latest.json", h.fixture.server_uri)],
    });
    let index = tempfile::tempdir().unwrap();
    let (_app, window) = super::super::mock_app_with_updater_config(updater, index.path());
    let before = h.request_count();
    let err = super::super::invoke(&window, "check_for_update", json!({})).unwrap_err();
    assert!(
        err.as_str()
            .is_some_and(|err| err.starts_with("更新を確認できませんでした")),
        "{err}"
    );
    assert_eq!(h.request_count(), before);
}

/// 読めない `latest.json` と、取得できない配布物は、応答の本文を記録せずに失敗にする。
// [UPD-006][UPD-015][UPD-033][LOG-020]
#[test]
fn an_unreadable_latest_json_or_package_fails_without_logging_the_response() {
    let h = Harness::with_endpoint(CHANGING);
    publish_bytes(&h, b"<html>response-body</html>".to_vec());
    let err = h.call("check_for_update", json!({})).unwrap_err();
    assert!(err.starts_with("更新を確認できませんでした: "), "{err}");
    h.wait_debug_log_event("update.check_failed", |line| {
        line["fields"]["cause"] == "serialization"
    });

    publish_bytes(&h, vec![b' '; update_trust::MAX_MANIFEST_BYTES + 1]);
    assert_eq!(
        h.call("check_for_update", json!({})).unwrap_err(),
        "更新を確認できませんでした: 更新の情報が大きすぎます"
    );
    h.wait_debug_log_event("update.check_failed", |line| {
        line["fields"]["cause"] == "responseTooLarge"
    });

    let mut latest = valid_manifest(&h);
    let missing = format!("{}/update-changing/missing", h.fixture.server_uri);
    change_platforms(&mut latest, |platform| {
        platform.insert("url".into(), json!(missing));
    });
    publish(&h, &latest);
    h.ok("check_for_update", json!({}));
    assert_eq!(
        h.call("install_update", json!({})).unwrap_err(),
        "更新をダウンロードできませんでした。インターネット接続を確認して、もう一度お試しください"
    );
    let line = h.wait_debug_log_event("update.download_failed", |_| true);
    assert_eq!(
        (&line["fields"]["cause"], &line["fields"]["status"]),
        (&json!("httpStatus"), &json!(404))
    );
    assert!(!h.debug_log_text().contains("response-body"));
}
