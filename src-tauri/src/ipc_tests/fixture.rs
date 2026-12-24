//! コマンド層の結合テストで使う土台: 外部の API の模擬サーバー、差し替えの設定、模擬のアプリ。
//!
//! 差し替えの設定（`kiroscribe_core::e2e`）はプロセスに 1 つしか持てないので、模擬サーバーと作業フォルダも
//! プロセスに 1 つだけ用意し（[`fixture`]）、テストは 1 件ずつ順に動かす（[`Harness`] が順番待ちをする）。
//! 外部の API は手元の模擬サーバー（wiremock）、音声は模擬の取り込み（発話に似た合成音）に差し替わる。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use aws_lc_rs::signature::{PqdsaKeyPair, ML_DSA_65_SIGNING};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kiroscribe_core::e2e as core;
use kiroscribe_core::error::{CoreError, Result as CoreResult};
use kiroscribe_core::meetings::MeetingEvent;
use kiroscribe_core::secrets::{MemorySecretStore, Provider, SecretStore};
use kiroscribe_core::settings::Settings;
use kiroscribe_core::Database;
use serde_json::{json, Value};
use tauri::test::MockRuntime;
use tauri::{Listener, Manager, WebviewWindow, WebviewWindowBuilder};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::{frontend, invoke, mldsa65_key, mock_app};
use crate::background::POPUP_LABEL;
use crate::state::AppState;

#[path = "../../../crates/core/tests/support/app_requests.rs"]
mod app_requests;

pub(super) const WAIT: Duration = Duration::from_secs(30);
pub(super) const OPENAI_KEY: &str = "sk-test-openai";
pub(super) const ANTHROPIC_KEY: &str = "sk-ant-test";
/// 文字起こしの模擬サーバーが返す文の共通部分。呼び出しごとに番号を足して、同じ文が続かないようにする。
pub(super) const TRANSCRIPT: &str = "来週の予定を確認します";

/// Claude の模擬の応答。
#[derive(Debug, Clone)]
pub(super) struct ClaudeReply {
    /// 200 ならストリーミングで `chunks` を返す。それ以外は HTTP のエラー
    pub status: u16,
    pub chunks: Vec<String>,
    /// エラー応答に返す `error.message`（`None` のときは既定の文）
    pub error_message: Option<String>,
    /// 応答を返し始めるまでの時間（作成中の状態を保つために使う）
    pub delay: Duration,
}

impl ClaudeReply {
    pub fn text(chunks: &[&str]) -> Self {
        Self {
            status: 200,
            chunks: chunks.iter().map(|chunk| chunk.to_string()).collect(),
            error_message: None,
            delay: Duration::ZERO,
        }
    }

    pub fn status(status: u16) -> Self {
        Self {
            status,
            chunks: Vec::new(),
            error_message: None,
            delay: Duration::ZERO,
        }
    }

    pub fn status_with_message(status: u16, message: &str) -> Self {
        Self {
            status,
            chunks: Vec::new(),
            error_message: Some(message.to_string()),
            delay: Duration::ZERO,
        }
    }

    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// 模擬サーバーの応答の決め方。テストの始めに既定へ戻す。
pub(super) struct Api {
    /// 文字起こし API が返す HTTP の状態（`None` なら成功）
    pub transcription_status: Mutex<Option<u16>>,
    /// 文字起こし API が先頭から順に返す HTTP の状態（空なら `transcription_status` を使う）
    pub transcription_statuses: Mutex<VecDeque<u16>>,
    /// 成功した文字起こしの通し番号。同じ文が続いて保存から落ちないように、返す文を変える。
    transcription_n: AtomicUsize,
    /// 文字起こし API が応答するまでの時間
    pub transcription_delay: Mutex<Duration>,
    pub transcription_text: Mutex<Option<String>>,
    pub claude: Mutex<ClaudeReply>,
    companion_reply: Mutex<Option<Box<CompanionReply>>>,
    /// モデルの一覧の API が返す HTTP の状態と本文（`None` なら接続先ごとの既定の一覧）
    pub models: Mutex<Option<(u16, Value)>>,
    /// モデルの一覧の API が応答するまでの時間
    pub models_delay: Mutex<Duration>,
    /// ログの回収の入口が返す HTTP の状態（`None` なら受け付ける）
    pub log_intake_status: Mutex<Option<u16>>,
    pub log_intake_delay: Mutex<Duration>,
    /// 更新の配布元 `/update-changing/` が返す `latest.json`（`None` なら 404）
    pub latest_json: Mutex<Option<Vec<u8>>>,
}

type CompanionReply = dyn Fn(&Value) -> ResponseTemplate + Send + Sync;

impl Api {
    fn new() -> Self {
        Self {
            transcription_status: Mutex::new(None),
            transcription_statuses: Mutex::new(VecDeque::new()),
            transcription_n: AtomicUsize::new(0),
            transcription_delay: Mutex::new(Duration::ZERO),
            transcription_text: Mutex::new(None),
            claude: Mutex::new(Self::default_claude()),
            companion_reply: Mutex::new(None),
            models: Mutex::new(None),
            models_delay: Mutex::new(Duration::ZERO),
            log_intake_status: Mutex::new(None),
            log_intake_delay: Mutex::new(Duration::ZERO),
            latest_json: Mutex::new(None),
        }
    }

    fn default_claude() -> ClaudeReply {
        ClaudeReply::text(&["# 週次定例\n\n## 決定事項\n", "- リリースは 12/5\n"])
    }

    fn reset(&self) {
        *self.transcription_status.lock().unwrap() = None;
        self.transcription_statuses.lock().unwrap().clear();
        self.transcription_n.store(0, Ordering::SeqCst);
        *self.transcription_delay.lock().unwrap() = Duration::ZERO;
        *self.transcription_text.lock().unwrap() = None;
        *self.claude.lock().unwrap() = Self::default_claude();
        *self.latest_json.lock().unwrap() = None;
        *self.companion_reply.lock().unwrap() = None;
        *self.models.lock().unwrap() = None;
        *self.models_delay.lock().unwrap() = Duration::ZERO;
        *self.log_intake_status.lock().unwrap() = None;
        *self.log_intake_delay.lock().unwrap() = Duration::ZERO;
    }

    pub fn companion_reply(
        &self,
        reply: impl Fn(&Value) -> ResponseTemplate + Send + Sync + 'static,
    ) {
        *self.companion_reply.lock().unwrap() = Some(Box::new(reply));
    }
}

pub(super) fn companion_response(value: Value) -> ResponseTemplate {
    companion_response_text(value.to_string())
}

pub(super) fn companion_response_text(text: impl AsRef<str>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "stop_reason": "end_turn",
        "content": [{ "type": "text", "text": text.as_ref() }]
    }))
}

struct Transcription(Arc<Api>);

impl Respond for Transcription {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        assert!(
            String::from_utf8_lossy(&request.body).contains("RIFF"),
            "WAV が送られていません"
        );
        let delay = *self.0.transcription_delay.lock().unwrap();
        let status = self
            .0
            .transcription_statuses
            .lock()
            .unwrap()
            .pop_front()
            .or_else(|| *self.0.transcription_status.lock().unwrap());
        let response = match status {
            Some(status @ (401 | 403)) => ResponseTemplate::new(status)
                .set_body_json(json!({ "error": { "message": "Incorrect API key provided" } })),
            Some(status) => ResponseTemplate::new(status)
                .set_body_json(json!({ "error": { "message": "模擬サーバーのエラー" } })),
            None => {
                let n = self.0.transcription_n.fetch_add(1, Ordering::SeqCst) + 1;
                let text = self.0.transcription_text.lock().unwrap();
                let text = text.as_deref().unwrap_or(TRANSCRIPT);
                ResponseTemplate::new(200).set_body_json(json!({ "text": format!("{text}{n}。") }))
            }
        };
        response.set_delay(delay)
    }
}

fn sse(events: &[Value]) -> ResponseTemplate {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap(), e))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn claude_stream(chunks: &[String]) -> ResponseTemplate {
    let mut events = vec![
        json!({"type": "message_start", "message": {"model": "claude-opus-5-5"}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ];
    for chunk in chunks {
        events.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": chunk}}));
    }
    events.push(json!({"type": "content_block_stop", "index": 0}));
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}));
    events.push(json!({"type": "message_stop"}));
    sse(&events)
}

struct Claude(Arc<Api>);

impl Respond for Claude {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        if body["stream"] != true {
            return self.0.companion_reply.lock().unwrap().as_ref().map_or_else(
                || companion_response(json!({ "requested": false })),
                |reply| reply(&body),
            );
        }
        let reply = self.0.claude.lock().unwrap().clone();
        let response = match reply.status {
            200 => claude_stream(&reply.chunks),
            401 => ResponseTemplate::new(401)
                .set_body_json(json!({ "type": "error", "error": { "type": "authentication_error", "message": reply.error_message.as_deref().unwrap_or("invalid x-api-key") } })),
            status => ResponseTemplate::new(status)
                .set_body_json(json!({ "type": "error", "error": { "type": "api_error", "message": reply.error_message.as_deref().unwrap_or("Internal server error") } })),
        };
        response.set_delay(reply.delay)
    }
}

/// モデルの一覧の API。
struct Models(Arc<Api>);

impl Respond for Models {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let (status, body) = self.0.models.lock().unwrap().clone().unwrap_or_else(|| {
            let data = if request.url.path().starts_with("/anthropic/") {
                json!([{
                    "id": "claude-mock-1", "display_name": "模擬の Claude", "line": "opus",
                    "created_at": "2026-12-01T00:00:00Z", "lifecycle": "active"
                }])
            } else {
                json!([{ "id": "gpt-transcribe", "name": "模擬の文字起こし", "created": 1 }])
            };
            (200, json!({ "data": data, "has_more": false }))
        });
        ResponseTemplate::new(status)
            .set_body_json(body)
            .set_delay(*self.0.models_delay.lock().unwrap())
    }
}

/// デバッグ用のログの回収の入口（共通の入口の契約どおりに振る舞う偽物）
struct LogIntake(Arc<Api>);

impl Respond for LogIntake {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let response = match *self.0.log_intake_status.lock().unwrap() {
            None => ResponseTemplate::new(201)
                .set_body_json(json!({ "id": LOG_SUBMISSION_ID, "receivedAt": "2026-11-27T12:50:30.217Z" })),
            Some(429) => ResponseTemplate::new(429).set_body_json(
                json!({ "error": "rate_limited", "message": "提出が多すぎます。1 時間ほど待ってから送ってください" }),
            ),
            Some(status @ 300..=399) => ResponseTemplate::new(status).insert_header("location", "/redirected/v1/logs/kiroscribe"),
            Some(status) => ResponseTemplate::new(status),
        };
        response.set_delay(*self.0.log_intake_delay.lock().unwrap())
    }
}

/// テストの中で内容を差し替える `latest.json`
struct LatestJson(Arc<Api>);

impl Respond for LatestJson {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        match self.0.latest_json.lock().unwrap().clone() {
            Some(body) => ResponseTemplate::new(200).set_body_bytes(body),
            None => ResponseTemplate::new(404),
        }
    }
}

/// `latest.json` の `mldsa65`: 配布物の記述を作り、`key` で署名したもの
/// （`crates/update-trust/tests/signing.rs` と同じ作り方）。
pub(super) fn mldsa65(key: &PqdsaKeyPair, version: &str, artifact: &[u8]) -> Value {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA512, artifact);
    let sha512: String = hash
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let size = artifact.len();
    let statement = format!(
        "update-statement/1\nproduct=kiroscribe\nchannel=stable\nversion={version}\nbuild=0\nos=windows\narch=x86_64\nkind=nsis\nsize={size}\nsha512={sha512}\n"
    );
    let mut signature = vec![0; ML_DSA_65_SIGNING.signature_len()];
    key.sign(statement.as_bytes(), &mut signature)
        .expect("署名できません");
    json!({ "statement": STANDARD.encode(statement), "signatures": [STANDARD.encode(signature)] })
}

/// 模擬の配布元が配る更新のファイル。
pub(super) fn update_package() -> Vec<u8> {
    vec![7u8; 4096]
}

/// [`update_package`] を、テスト用の鍵（`TEST_UPDATE_PUBKEY`）で、バージョン 99.0.0 として署名したもの
/// （`tauri signer sign --app-version 99.0.0` の出力）。
pub(super) const PACKAGE_SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVRcVFHYkZ6R3BNczZ3Y3J5Uk5jR2Ntdkk2cVVNU2hUSHRJOVRhOHhVdFFxeUFCVjJUNjk3dzdrR2dMcTlUUVVpZFJNSzJ0ZHdoaGZ1Q2dkYloxM3V5bmxQYS94dVdoakFnPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk1NDA1MTcwCWZpbGU6cGFja2FnZS5iaW4JdmVyc2lvbjo5OS4wLjAKbE1mSFMwcUJ1OStiTTg4WWRpUDA2dVBLaU9zMlRkbEs2aWNTbFlwdW5Fa3V2Q29HdTlYcXlySkpiSTdIcmZSUU5LV3RqWGdra0cxSXRVeEp3c0cwRHc9PQo=";

/// 更新の配布元（latest.json）。`package` は、どの環境向けにも同じものを返す。
/// 追加の署名は、[`update_package`] をバージョン 99.0.0 として試験用の鍵で署名したもの。
pub(super) fn update_manifest(signature: &str, package_url: &str) -> Value {
    let platform = json!({ "signature": signature, "url": package_url });
    let mut platforms = serde_json::Map::new();
    for os in ["linux", "windows", "darwin"] {
        for arch in ["x86_64", "aarch64", "i686", "armv7"] {
            platforms.insert(format!("{os}-{arch}"), platform.clone());
        }
    }
    json!({
        "version": "99.0.0",
        "notes": "- 模擬サーバーの更新",
        "pub_date": "2026-12-01T00:00:00Z",
        "platforms": platforms,
        "mldsa65": mldsa65(mldsa65_key(), "99.0.0", &update_package()),
    })
}

async fn start_server(api: Arc<Api>) -> MockServer {
    let server = MockServer::start().await;
    let uri = server.uri();
    Mock::given(method("POST"))
        .and(path("/openai/v1/audio/transcriptions"))
        .respond_with(Transcription(api.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/openrouter/v1/audio/transcriptions"))
        .respond_with(Transcription(api.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/custom/v1/audio/transcriptions"))
        .respond_with(Transcription(api.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .respond_with(Claude(api.clone()))
        .mount(&server)
        .await;
    for route in [
        "/anthropic/v1/models",
        "/openai/v1/models",
        "/openrouter/v1/models",
        "/custom/v1/models",
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(Models(api.clone()))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/raw/s-tabana/kiroscribe/main/docs/guide.md"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("# Kiroscribe の使い方\n\n模擬サーバーの内容です。\n"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/repos/s-tabana/kiroscribe/releases"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "tag_name": "v99.0.0",
            "name": "Kiroscribe 99.0.0",
            "published_at": "2026-12-01T00:00:00Z",
            "body": "- 模擬サーバーのリリースノート",
            "html_url": "https://github.com/s-tabana/kiroscribe/releases/tag/v99.0.0",
            "draft": false,
            "prerelease": false
        }])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/logs/v1/logs/kiroscribe"))
        .respond_with(LogIntake(api.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/redirected/v1/logs/kiroscribe"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({ "id": "KS-REDIRECTED", "receivedAt": "" })),
        )
        .mount(&server)
        .await;
    // 更新の配布元。配るファイルは、インストーラではないただのバイト列（署名が正しくても、インストールの段階で止まる）
    //   /update/              署名が正しくない（ダウンロードのあと、署名の確認で止まる）
    //   /update-signed/       署名が正しい
    //   /update-signed-slow/  署名が正しく、ダウンロードに時間がかかる
    //   /update-none/         まだリリースがない（404）
    //   /update-changing/     latest.json をテストの中で差し替える。配布物は同じ
    for (name, signature, delay) in [
        ("update", "bm90IGEgc2lnbmF0dXJl", Duration::ZERO),
        ("update-signed", PACKAGE_SIGNATURE, Duration::ZERO),
        (
            "update-signed-slow",
            PACKAGE_SIGNATURE,
            Duration::from_millis(1500),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/{name}/latest.json")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(update_manifest(signature, &format!("{uri}/{name}/package"))),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/{name}/package")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(update_package())
                    .set_delay(delay),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/update-changing/latest.json"))
        .respond_with(LatestJson(api.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/update-changing/package"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(update_package()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/update-none/latest.json"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    server
}

/// テストの実行ファイルの隣（target の中）に作る作業フォルダ。毎回作り直す。
fn work_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("テストの実行ファイルの場所が分かりません");
    let dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("target の場所が分かりません")
        .join("ipc-contract-work");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// このテストのプロセス全体で 1 つだけ用意するもの（差し替えの設定はプロセスに 1 つしか持てないため）。
/// 偽の入口が返す提出の番号
pub(super) const LOG_SUBMISSION_ID: &str = "KS-20261127-TEST";

pub(super) struct Fixture {
    pub dir: PathBuf,
    pub server_uri: String,
    pub api: Arc<Api>,
    runtime: tokio::runtime::Runtime,
    server: MockServer,
}

impl Fixture {
    /// 模擬サーバーがこれまでに受け取ったアプリのリクエストの数。
    pub fn request_count(&self) -> usize {
        self.all_requests().len()
    }

    fn all_requests(&self) -> Vec<Request> {
        self.runtime
            .block_on(app_requests::app_requests(&self.server))
    }

    /// `skip` 件目より後に受け取ったリクエストのうち、パスが `suffix` で終わるもの。
    pub fn requests_after(&self, skip: usize, suffix: &str) -> Vec<Request> {
        self.all_requests()
            .into_iter()
            .skip(skip)
            .filter(|request| request.url.path().ends_with(suffix))
            .collect()
    }

    /// 作業フォルダの中のファイル（`meeting.txt`・`mic-error.txt` など、実行中に読まれるもの）。
    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

#[test]
fn request_count_ignores_other_clients_and_counts_all_app_routes() {
    let (fixture, _guard) = exclusive();
    let before = fixture.request_count();
    let client = kiroscribe_core::http::client().unwrap();
    let uri = &fixture.server_uri;
    fixture.runtime.block_on(async {
        client
            .get(format!("{uri}/"))
            .header("user-agent", "probe/1")
            .send()
            .await
            .unwrap();
    });
    assert_eq!(fixture.request_count(), before);
    fixture.runtime.block_on(async {
        client.get(format!("{uri}/")).send().await.unwrap();
        client.post(format!("{uri}/extra")).send().await.unwrap();
    });
    assert_eq!(fixture.request_count(), before + 2);
    let requests = fixture.requests_after(before, "");
    assert_eq!(requests[0].method.as_str(), "GET");
    assert_eq!(requests[0].url.path(), "/");
    assert_eq!(requests[1].method.as_str(), "POST");
    assert_eq!(requests[1].url.path(), "/extra");
}

pub(super) fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let api = Arc::new(Api::new());
        let server = runtime.block_on(start_server(api.clone()));
        let server_uri = server.uri();
        let dir = work_dir();
        let config = core::Config {
            openai_base_url: Some(format!("{server_uri}/openai/v1")),
            openrouter_base_url: Some(format!("{server_uri}/openrouter/v1")),
            custom_transcription_base_url: Some(format!("{server_uri}/custom/v1")),
            anthropic_base_url: Some(format!("{server_uri}/anthropic/v1")),
            github_raw_base_url: Some(format!("{server_uri}/raw")),
            github_api_base_url: Some(format!("{server_uri}/api")),
            update_endpoint: Some(format!("{server_uri}/update/latest.json")),
            log_intake_url: Some(format!("{server_uri}/logs")),
            update_pubkey: None,
            update_mldsa65_pubkey: None,
            main_visible_at_start: false,
            tray_unavailable: false,
            register_autostart: false,
            register_native_host: false,
            native_startup_dialog: false,
            real_meeting_detection: false,
            audio: core::AudioConfig {
                mic: Some("speech".into()),
                system: Some("speech".into()),
            },
            timing: core::Timing {
                meeting_poll_ms: Some(50),
                meeting_start_confirm_ms: Some(200),
                meeting_end_grace_ms: Some(400),
                update_first_check_ms: Some(50),
                retry_base_delay_ms: Some(10),
            },
        };
        assert!(
            core::install(dir.clone(), config),
            "差し替えの設定を、ほかのテストが先に読み込みました（設定を使うテストは、最初に fixture() を呼ぶ）"
        );
        Fixture {
            dir,
            server_uri,
            api,
            runtime,
            server,
        }
    })
}

/// 土台を使うテストを 1 件ずつ順に動かすための順番待ち。持っているあいだ、ほかのテストは土台を使わない。
/// 取ったときに、模擬サーバーの応答と、作業フォルダの中の実行中に読まれるファイルを既定へ戻す。
pub(super) fn exclusive() -> (&'static Fixture, MutexGuard<'static, ()>) {
    static LOCK: Mutex<()> = Mutex::new(());
    let fixture = fixture();
    // 先のテストが失敗（パニック）していても、次のテストは動かす
    let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    fixture.api.reset();
    for name in ["meeting.txt", "mic-error.txt", "opened-urls.log"] {
        let _ = std::fs::remove_file(fixture.file(name));
    }
    (fixture, guard)
}

pub(super) fn wait_until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(started.elapsed() < WAIT, "待っても起きませんでした: {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub(super) type Events = Arc<Mutex<Vec<(String, Value)>>>;

pub(super) fn events_named(events: &Events, name: &str) -> Vec<Value> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|(event, _)| event == name)
        .map(|(_, payload)| payload.clone())
        .collect()
}

/// 画面が待ち受けるすべてのイベントを記録する。
pub(super) fn record_events(app: &tauri::App<MockRuntime>) -> Events {
    let events: Events = Arc::default();
    for binding in frontend().events {
        let (name, events) = (binding.event.clone(), events.clone());
        app.listen_any(binding.event.clone(), move |event| {
            let payload = serde_json::from_str(event.payload())
                .expect("イベントの内容が JSON ではありません");
            events.lock().unwrap().push((name.clone(), payload));
        });
    }
    events
}

struct TestSecretStore {
    inner: MemorySecretStore,
    fail_custom_delete: Arc<AtomicBool>,
}

impl SecretStore for TestSecretStore {
    fn get(&self, provider: Provider) -> CoreResult<Option<String>> {
        self.inner.get(provider)
    }

    fn set(&self, provider: Provider, value: &str) -> CoreResult<()> {
        self.inner.set(provider, value)
    }

    fn delete(&self, provider: Provider) -> CoreResult<()> {
        if provider == Provider::Custom && self.fail_custom_delete.load(Ordering::SeqCst) {
            return Err(CoreError::Secret("テスト用の削除失敗".into()));
        }
        self.inner.delete(provider)
    }

    fn description(&self) -> &'static str {
        self.inner.description()
    }
}

/// テスト 1 件ぶんの模擬のアプリ: 製品と同じコマンドと状態を、模擬のランタイムの上に用意したもの。
/// データベースはメモリの上、API キーはメモリの上のストアに置く（テストごとに別）。
pub(super) struct Harness {
    pub fixture: &'static Fixture,
    pub app: tauri::App<MockRuntime>,
    pub window: WebviewWindow<MockRuntime>,
    events: Events,
    fail_custom_delete: Arc<AtomicBool>,
    first_request: usize,
    // 最後に手放す（アプリを片づけ終えるまで、次のテストを始めない）
    _serial: MutexGuard<'static, ()>,
}

impl Harness {
    /// API キーが 2 つとも保存済みのアプリ。
    pub fn new() -> Self {
        let harness = Self::without_keys();
        harness.set_key(Provider::OpenAi, OPENAI_KEY);
        harness.set_key(Provider::Anthropic, ANTHROPIC_KEY);
        harness
    }

    /// API キーをまだ保存していないアプリ。
    pub fn without_keys() -> Self {
        Self::with_endpoint("/update/latest.json")
    }

    /// 更新の配布元（模擬サーバーの中のパス）を指定して作る。
    pub fn with_endpoint(update_path: &str) -> Self {
        let (fixture, serial) = exclusive();
        let (app, window) = mock_app(&format!("{}{update_path}", fixture.server_uri));
        let fail_custom_delete = Arc::new(AtomicBool::new(false));
        app.manage(AppState::new(
            Database::open_in_memory().unwrap(),
            Box::new(TestSecretStore {
                inner: MemorySecretStore::default(),
                fail_custom_delete: fail_custom_delete.clone(),
            }),
        ));
        // ポップアップのウィンドウは先に作っておく。模擬のランタイムはモニターの情報を返せないので、
        // ウィンドウを作る経路（表示位置の計算）は通せない。ここでは内容の差し替え（イベント）だけを確かめる
        WebviewWindowBuilder::new(&app, POPUP_LABEL, Default::default())
            .build()
            .expect("模擬のポップアップを作れません");
        let events = record_events(&app);
        Harness {
            fixture,
            first_request: fixture.request_count(),
            app,
            window,
            events,
            fail_custom_delete,
            _serial: serial,
        }
    }

    pub fn set_fail_custom_delete(&self, fail: bool) {
        self.fail_custom_delete.store(fail, Ordering::SeqCst);
    }

    pub fn state(&self) -> tauri::State<'_, AppState> {
        self.app.state::<AppState>()
    }

    pub fn secrets(&self) -> &dyn SecretStore {
        // AppState はアプリが持ち続けるので、このテストのあいだ有効
        let state: &AppState = self.app.state::<AppState>().inner();
        state.secrets.as_ref()
    }

    pub fn set_key(&self, provider: Provider, value: &str) {
        kiroscribe_core::secrets::set_api_key(self.secrets(), provider, value).unwrap();
    }

    /// 画面の `invoke(command, args)` と同じ経路でコマンドを呼ぶ。失敗の理由は 1 つの文字列で返る。
    pub fn call(&self, command: &str, args: Value) -> Result<Value, String> {
        invoke(&self.window, command, args).map_err(|err| match err {
            Value::String(message) => message,
            other => panic!("{command}: 失敗の理由が文字列ではありません: {other}"),
        })
    }

    pub fn ok(&self, command: &str, args: Value) -> Value {
        self.call(command, args)
            .unwrap_or_else(|err| panic!("{command} が失敗しました: {err}"))
    }

    /// `label` のウィンドウから、画面の `invoke` と同じ経路でコマンドを呼ぶ。
    pub fn call_from(&self, label: &str, command: &str, args: Value) -> Result<Value, String> {
        let window = self
            .app
            .get_webview_window(label)
            .unwrap_or_else(|| panic!("ウィンドウ {label} がありません"));
        invoke(&window, command, args).map_err(|err| match err {
            Value::String(message) => message,
            other => panic!("{command}: 失敗の理由が文字列ではありません: {other}"),
        })
    }

    pub fn ok_from(&self, label: &str, command: &str, args: Value) -> Value {
        self.call_from(label, command, args)
            .unwrap_or_else(|err| panic!("{label} から {command} が失敗しました: {err}"))
    }

    /// 別のスレッドでコマンドを呼ぶ（終わるまで時間のかかるコマンドの途中で、ほかの操作をするため）。
    pub fn spawn(
        &self,
        command: &'static str,
        args: Value,
    ) -> std::thread::JoinHandle<Result<Value, String>> {
        let window = self.window.clone();
        std::thread::spawn(move || {
            invoke(&window, command, args).map_err(|err| match err {
                Value::String(message) => message,
                other => other.to_string(),
            })
        })
    }

    /// タイトルとメモを付けたノートを作って、ID を返す。
    pub fn note(&self, title: &str, user_notes: &str) -> String {
        let id = self.ok("create_note", json!({}))["id"]
            .as_str()
            .unwrap()
            .to_string();
        let patch = json!({ "title": title, "userNotes": user_notes });
        self.ok("update_note", json!({ "id": id, "patch": patch }));
        id
    }

    pub fn settings(&self) -> Settings {
        self.state().db().load_settings().unwrap()
    }

    /// 設定を変えて、画面の「設定を保存」と同じコマンドで保存する。
    pub fn save_settings(&self, change: impl FnOnce(&mut Settings)) -> Value {
        let mut settings = self.settings();
        change(&mut settings);
        self.ok("save_settings", json!({ "settings": settings }))
    }

    pub fn events(&self, name: &str) -> Vec<Value> {
        events_named(&self.events, name)
    }

    /// これまでに記録したイベントを捨てる（ここから先に送られたものだけを調べたいとき）。
    pub fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    pub fn recording_state(&self) -> Value {
        self.ok("get_recording_status", json!({}))["state"].clone()
    }

    pub fn popup(&self) -> Value {
        self.ok("get_popup_state", json!({}))
    }

    /// × の操作を送り、模擬のランタイムに残るウィンドウの管理情報を片づける。
    pub fn close_recording_popup(&self) {
        fn remove_destroyed_popup(app: &impl Manager<MockRuntime>) {
            let popup = app.get_webview_window(POPUP_LABEL).unwrap();
            popup.as_ref().close().unwrap();
            let mut windows = app.manager().window.windows.lock().unwrap();
            assert!(windows.remove(POPUP_LABEL).is_some());
        }

        let background = self.app.state::<crate::background::BackgroundState>();
        let before = background.popup_close_count();
        self.ok("close_popup", json!({}));
        assert_eq!(background.popup_close_count(), before + 1);
        remove_destroyed_popup(&self.app);
    }

    pub fn segments(&self, note_id: &str) -> Vec<Value> {
        self.ok("list_segments", json!({ "noteId": note_id }))
            .as_array()
            .unwrap()
            .clone()
    }

    /// このテストが始まってから、模擬サーバーが受け取ったリクエストの数（宛先を問わない）。
    pub fn request_count(&self) -> usize {
        self.fixture.request_count() - self.first_request
    }

    /// このテストが始まってから、模擬サーバーが受け取ったリクエストのうち、パスが `suffix` で終わるもの。
    pub fn requests(&self, suffix: &str) -> Vec<Request> {
        self.fixture.requests_after(self.first_request, suffix)
    }

    /// このテストが始まってから、模擬サーバーが受け取った文字起こしのリクエスト。
    pub fn transcriptions(&self) -> Vec<Request> {
        self.fixture
            .requests_after(self.first_request, "/audio/transcriptions")
    }

    /// このテストが始まってから、模擬サーバーが受け取った Claude へのリクエスト（本文の JSON）。
    pub fn claude_requests(&self) -> Vec<Value> {
        self.fixture
            .requests_after(self.first_request, "/anthropic/v1/messages")
            .iter()
            .map(|request| {
                serde_json::from_slice(&request.body)
                    .expect("Claude へのリクエストが JSON ではありません")
            })
            .collect()
    }

    /// 録音を始めて、発話が 1 つ以上文字起こしされるまで待つ。
    pub fn record_until_transcribed(&self, note_id: &str) {
        self.ok("start_recording", json!({ "noteId": note_id }));
        wait_until("最初の発話の文字起こし", || {
            (!self.segments(note_id).is_empty()).then_some(())
        });
    }

    /// 会議の検出の結果（開始・終了）を、処理キューを通らずに直接処理し、処理が終わるまで待つ。
    /// 設定の変更や確認への答えと順序をそろえるときは、`submit_meeting` を使う。
    pub fn meeting(&self, event: MeetingEvent) {
        let handle = self.app.handle().clone();
        tauri::async_runtime::block_on(async move {
            crate::meeting_watch::handle(&handle, event).await
        });
    }

    /// 時刻を指定して、会議の検出の結果を処理する（確認の 60 秒の経過をテストから進めるために使う）。
    pub fn meeting_at(&self, event: MeetingEvent, now: i64) {
        let handle = self.app.handle().clone();
        tauri::async_runtime::block_on(async move {
            crate::meeting_watch::handle_at(
                &handle,
                event,
                kiroscribe_core::time::Moment::simulated(now, now),
            )
            .await
        });
    }
}

impl Harness {
    /// settings テーブルの、設定以外の値。
    pub fn settings_value(&self, key: &str) -> Option<String> {
        self.state().db().get_value(key).unwrap()
    }

    /// これまでに書いたデバッグ用のログ（すべてのファイルをつなげたもの）。
    pub fn debug_log_text(&self) -> String {
        let log = self.app.state::<kiroscribe_core::debug_log::DebugLog>();
        log.files()
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect()
    }

    /// これまでに書いたデバッグ用のログの行のうち、出来事の名前が `event` のもの。
    pub fn debug_log_events(&self, event: &str) -> Vec<Value> {
        self.debug_log_text()
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).expect("ログの行が JSON ではありません")
            })
            .filter(|line| line["event"] == event)
            .collect()
    }

    /// 別のスレッドがデバッグ用のログに `event` の行を書き、その行が `matches` に当てはまるまで待つ。
    /// 書いている途中の行は、次の回で読む。
    pub fn wait_debug_log_event(&self, event: &str, matches: impl Fn(&Value) -> bool) -> Value {
        wait_until(&format!("デバッグ用のログの {event}"), || {
            self.debug_log_text()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|line| line["event"] == event && matches(line))
        })
    }

    /// 会議の検出の結果を、検出のスレッドと同じように、順番待ちの列へ入れる（処理が終わるのは待たない）。
    pub fn submit_meeting(&self, event: MeetingEvent) {
        crate::meeting_watch::submit(self.app.handle(), event);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // 録音が残っていたら止める（音声のスレッドと文字起こしを、次のテストに持ち越さない）
        let handle = self.app.handle().clone();
        tauri::async_runtime::block_on(async move {
            crate::recording::stop_now(&handle, crate::recording::StopReason::TestHarness).await;
        });
    }
}
