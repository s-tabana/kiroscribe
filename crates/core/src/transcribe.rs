//! 音声文字起こし API（OpenAI・OpenRouter・その他 OpenAI 互換 API の `POST /audio/transcriptions`）。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{api_error_message, CoreError, Result};
use crate::settings::{
    normalize_custom_base_url, Settings, TranscriptionProvider, MSG_MISSING_CUSTOM_MODEL,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 文字起こしエンジン。テストでは偽物に差し替える。
pub trait Transcribe: Send + Sync {
    /// 16kHz モノラル WAV を文字にする。
    /// `prompt` は、長い発話を時間で分割した続きのチャンクにだけ渡す、直前のチャンクの末尾。
    fn transcribe(&self, wav: Vec<u8>, prompt: Option<String>) -> BoxFuture<'_, Result<String>>;

    /// 設定の言語。空と `auto` のときは空文字。想定外の文字体系を捨てるかの判定に使う。
    fn language(&self) -> &str;
}

pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// 1 回の送信を打ち切るまでの時間
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

pub struct OpenAiTranscriber {
    client: crate::http::SharedClient,
    provider: TranscriptionProvider,
    base_url: String,
    api_key: String,
    model: String,
    language: Option<String>,
    timeout: Duration,
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
}

fn normalize_language(language: &str) -> Option<String> {
    Some(language.trim())
        .filter(|l| !l.is_empty() && *l != "auto")
        .map(str::to_string)
}

impl OpenAiTranscriber {
    /// OpenAI（`https://api.openai.com/v1`）向けの文字起こしクライアント。
    /// `language` が "auto" または空なら言語を指定せず自動判定させる。
    pub fn new(api_key: &str, model: &str, language: &str) -> Self {
        Self {
            client: crate::http::SharedClient::new(),
            provider: TranscriptionProvider::OpenAi,
            base_url: default_openai_base_url(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            language: normalize_language(language),
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// OpenRouter（`https://openrouter.ai/api/v1`）向けの文字起こしクライアント。
    pub fn openrouter(api_key: &str, model: &str, language: &str) -> Self {
        Self {
            client: crate::http::SharedClient::new(),
            provider: TranscriptionProvider::OpenRouter,
            base_url: default_openrouter_base_url(),
            api_key: api_key.to_string(),
            model: model.trim().to_string(),
            language: normalize_language(language),
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// その他（OpenAI 互換 API）向けの文字起こしクライアント。
    /// `base_url` は `https://` のみ受け付け、末尾の `/` と `/audio/transcriptions` を除いて使う。
    pub fn custom(base_url: &str, api_key: &str, model: &str, language: &str) -> Result<Self> {
        let normalized = normalize_custom_base_url(base_url)?;
        let model = model.trim();
        if model.is_empty() {
            return Err(CoreError::Other(MSG_MISSING_CUSTOM_MODEL.into()));
        }
        Ok(Self {
            client: crate::http::SharedClient::new(),
            provider: TranscriptionProvider::Custom,
            base_url: resolve_custom_base_url(normalized),
            api_key: api_key.to_string(),
            model: model.to_string(),
            language: normalize_language(language),
            timeout: REQUEST_TIMEOUT,
        })
    }

    /// 保存済みの設定と、その接続先用の API キーから文字起こしクライアントを作る。
    pub fn from_settings(settings: &Settings, api_key: &str) -> Result<Self> {
        match settings.transcription_provider {
            TranscriptionProvider::OpenAi => Ok(Self::new(
                api_key,
                &settings.transcription_model,
                &settings.language,
            )),
            TranscriptionProvider::OpenRouter => Ok(Self::openrouter(
                api_key,
                &settings.transcription_model,
                &settings.language,
            )),
            TranscriptionProvider::Custom => Self::custom(
                &settings.transcription_base_url,
                api_key,
                &settings.transcription_model,
                &settings.language,
            ),
        }
    }

    pub fn provider(&self) -> TranscriptionProvider {
        self.provider
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn with_base_url(mut self, base_url: &str) -> Self {
        self.base_url = base_url.trim_end_matches('/').to_string();
        self
    }

    /// 1 回の送信を打ち切るまでの時間を変える（テスト用。既定は [`REQUEST_TIMEOUT`]）。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn request(&self, wav: Vec<u8>, prompt: Option<String>) -> Result<String> {
        let file = reqwest::multipart::Part::bytes(wav)
            .file_name("audio.wav")
            .mime_str("audio/wav")?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("model", self.model.clone())
            .text("response_format", "json");
        if let Some(language) = &self.language {
            match self.provider {
                TranscriptionProvider::OpenAi => {
                    // OpenAI の gpt-transcribe は言語を `languages[]` で受け取る。自動判定のときは送らない。
                    form = form.text("languages[]", language.clone());
                }
                TranscriptionProvider::OpenRouter | TranscriptionProvider::Custom => {
                    // OpenRouter と OpenAI 互換 API には言語を `language` で 1 つだけ送る。自動判定のときは送らない。
                    form = form.text("language", language.clone());
                }
            }
        }
        if let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) {
            form = form.text("prompt", prompt);
        }

        let http = self.client.get_or_init()?;
        let response = http
            .post(format!("{}/audio/transcriptions", self.base_url))
            .bearer_auth(&self.api_key)
            .multipart(form)
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|err| {
                CoreError::http_for_service(
                    self.provider.label(),
                    self.provider.service_name(),
                    err,
                )
            })?;
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            CoreError::http_for_service(self.provider.label(), self.provider.service_name(), err)
        })?;
        if !status.is_success() {
            return Err(CoreError::Api {
                service: self.provider.label(),
                status: status.as_u16(),
                message: api_error_message(&body, &self.api_key),
            });
        }
        let parsed: TranscriptionResponse =
            serde_json::from_str(&body).map_err(|_| CoreError::InvalidResponse {
                service: self.provider.service_name(),
            })?;
        Ok(parsed.text)
    }
}

impl Transcribe for OpenAiTranscriber {
    fn transcribe(&self, wav: Vec<u8>, prompt: Option<String>) -> BoxFuture<'_, Result<String>> {
        Box::pin(self.request(wav, prompt))
    }

    fn language(&self) -> &str {
        self.language.as_deref().unwrap_or("")
    }
}

/// OpenAI の接続先。E2E テスト用のビルド（feature `e2e`）でだけ、模擬サーバーに差し替えられる。
pub(crate) fn default_openai_base_url() -> String {
    #[cfg(feature = "e2e")]
    if let Some(url) = crate::e2e::openai_base_url() {
        return url;
    }
    OPENAI_BASE_URL.to_string()
}

/// OpenRouter の接続先。E2E テスト用のビルド（feature `e2e`）でだけ、模擬サーバーに差し替えられる。
pub(crate) fn default_openrouter_base_url() -> String {
    #[cfg(feature = "e2e")]
    if let Some(url) = crate::e2e::openrouter_base_url() {
        return url;
    }
    OPENROUTER_BASE_URL.to_string()
}

/// その他（OpenAI 互換）の接続先。E2E テスト用のビルド（feature `e2e`）で作業フォルダを使っている間だけ差し替える。
pub(crate) fn resolve_custom_base_url(normalized: String) -> String {
    #[cfg(feature = "e2e")]
    if let Some(url) = crate::e2e::custom_transcription_base_url() {
        return url;
    }
    normalized
}

/// 無音や雑音に対して音声認識モデルが出しがちな定型文。これだけの結果は捨てる。
const HALLUCINATIONS: &[&str] = &[
    "ご視聴ありがとうございました",
    "ご視聴ありがとうございます",
    "チャンネル登録よろしくお願いします",
    "チャンネル登録お願いします",
    "最後までご視聴いただきありがとうございました",
    "thankyouforwatching",
    "thanksforwatching",
];

/// 続きのチャンクに渡す `prompt` の最大文字数。
pub const CONTEXT_TAIL_CHARS: usize = 200;

/// この長さ未満で、直前に保存した結果と一致する文字起こしは保存しない。
pub const SHORT_REPEAT_MS: i64 = 3_000;

/// 文字起こしを保存しない理由。ログにはこの型のシリアライズ結果だけを書く。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptDrop {
    /// 空白だけ
    Empty,
    /// 記号・句読点だけで、文字も数字もない
    Symbols,
    /// 無音に対して出やすい定型文
    Hallucination,
    /// 言語が ja のとき、想定外の文字体系だけ
    UnexpectedScript,
    /// 直前に保存した結果と一致し、区間が [`SHORT_REPEAT_MS`] 未満
    RepeatedShort,
}

impl TranscriptDrop {
    /// 破棄理由の全種別。
    pub const ALL: [TranscriptDrop; 5] = [
        TranscriptDrop::Empty,
        TranscriptDrop::Symbols,
        TranscriptDrop::Hallucination,
        TranscriptDrop::UnexpectedScript,
        TranscriptDrop::RepeatedShort,
    ];

    /// 破棄理由に対応する文字列を返す。
    ///
    /// ログの書式（`transcription.result` の `dropped`）は `serde` の出力（camelCase）で決まる。
    /// このメソッドの戻り値は `serde` の出力と一致させる必要がある。
    /// 全種別での一致はテストで確認している。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Symbols => "symbols",
            Self::Hallucination => "hallucination",
            Self::UnexpectedScript => "unexpectedScript",
            Self::RepeatedShort => "repeatedShort",
        }
    }
}

/// 文字起こし結果を整え、意味のないものは `None` にする。
/// 言語による文字体系の判定と、直前の文との一致は [`decide_transcript`] が行う。
pub fn clean_transcript(text: &str) -> Option<String> {
    judge_transcript(text, "").ok()
}

/// 保存する文を返す。捨てるときは理由を返す。
///
/// 空、記号だけ、定型文、言語が ja のときの想定外の文字体系、の順に見る。
/// 残った文が、直前に保存した結果と前後の空白と句読点を除いて一致し、
/// 区間が [`SHORT_REPEAT_MS`] 未満なら、繰り返しとして捨てる。
pub fn decide_transcript(
    text: &str,
    language: &str,
    previous: &str,
    duration_ms: i64,
) -> std::result::Result<String, TranscriptDrop> {
    let text = judge_transcript(text, language)?;
    if is_repeated_short(&text, previous, duration_ms) {
        return Err(TranscriptDrop::RepeatedShort);
    }
    Ok(text)
}

fn judge_transcript(text: &str, language: &str) -> std::result::Result<String, TranscriptDrop> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(TranscriptDrop::Empty);
    }
    let normalized = normalized_alnum(trimmed);
    if normalized.is_empty() {
        return Err(TranscriptDrop::Symbols);
    }
    if HALLUCINATIONS.contains(&normalized.as_str()) {
        return Err(TranscriptDrop::Hallucination);
    }
    if unexpected_script_only(trimmed, language) {
        return Err(TranscriptDrop::UnexpectedScript);
    }
    Ok(trimmed.to_string())
}

fn normalized_alnum(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// 言語が ja のとき、文字と数字が想定外の文字体系だけなら true。
/// ひらがな・カタカナ・漢字・ラテン文字・数字が 1 文字でもあれば false。
/// 空、`auto`、ja 以外の言語では false。
fn unexpected_script_only(text: &str, language: &str) -> bool {
    if !language.trim().eq_ignore_ascii_case("ja") {
        return false;
    }
    let mut allowed = false;
    let mut other = false;
    for c in text.chars() {
        if !c.is_alphanumeric() {
            continue;
        }
        if is_allowed_alnum(c) {
            allowed = true;
        } else {
            other = true;
        }
    }
    other && !allowed
}

/// 日本語の文字起こしで残す文字。記号と句読点はここでは見ない。
fn is_allowed_alnum(c: char) -> bool {
    if c.is_ascii_alphanumeric() {
        return true;
    }
    matches!(
        c,
        '\u{3040}'..='\u{309F}' // ひらがな
        | '\u{30A0}'..='\u{30FF}' // カタカナ
        | '\u{31F0}'..='\u{31FF}' // カタカナ拡張
        | '\u{1B000}'..='\u{1B12F}' // 変体仮名など
        | '\u{FF66}'..='\u{FF9F}' // 半角カタカナ
        | '\u{FF10}'..='\u{FF19}' // 全角数字
        | '\u{FF21}'..='\u{FF3A}'
        | '\u{FF41}'..='\u{FF5A}' // 全角ラテン文字
        | '\u{4E00}'..='\u{9FFF}' // 漢字
        | '\u{3400}'..='\u{4DBF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{3005}' | '\u{3006}' | '\u{3007}' // 々〆〇
        | '\u{00C0}'..='\u{024F}' // ラテン文字（アクセント付き）
        | '\u{1E00}'..='\u{1EFF}'
        | '\u{2C60}'..='\u{2C7F}'
        | '\u{A720}'..='\u{A7FF}'
        | '\u{20000}'..='\u{2A6DF}'
        | '\u{2A700}'..='\u{2B73F}'
        | '\u{2B740}'..='\u{2B81F}'
        | '\u{2B820}'..='\u{2CEAF}'
        | '\u{2CEB0}'..='\u{2EBEF}'
        | '\u{2F800}'..='\u{2FA1F}'
        | '\u{30000}'..='\u{3134F}'
    )
}

fn is_repeated_short(text: &str, previous: &str, duration_ms: i64) -> bool {
    duration_ms < SHORT_REPEAT_MS && same_ignoring_edge_marks(text, previous)
}

/// 前後の空白と、端の句読点・記号の違いを無視して一致するか。
fn same_ignoring_edge_marks(left: &str, right: &str) -> bool {
    let left = strip_edge_marks(left);
    let right = strip_edge_marks(right);
    !left.is_empty() && left == right
}

fn strip_edge_marks(text: &str) -> &str {
    let trimmed = text.trim();
    let start = trimmed
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric())
        .map(|(index, _)| index)
        .unwrap_or(trimmed.len());
    let end = trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_alphanumeric())
        .map(|(index, c)| index + c.len_utf8())
        .unwrap_or(start);
    if end < start {
        return "";
    }
    &trimmed[start..end]
}

/// 直前の発話の末尾を、次のリクエストの文脈として渡す長さに切り詰める。
pub fn context_tail(previous: &str, max_chars: usize) -> String {
    let count = previous.chars().count();
    previous
        .chars()
        .skip(count.saturating_sub(max_chars))
        .collect()
}

/// 時間で分割した続きのチャンクに渡す `prompt`。続きでないときと、直前のチャンクが無いときは `None`。
pub(crate) fn continuation_prompt(
    continues_utterance: bool,
    previous_chunk: Option<&str>,
) -> Option<String> {
    if !continues_utterance {
        return None;
    }
    let tail = context_tail(previous_chunk?, CONTEXT_TAIL_CHARS);
    if tail.trim().is_empty() {
        None
    } else {
        Some(tail)
    }
}

#[cfg(test)]
mod tests {
    use crate::requests;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const ROUTE: &str = "/audio/transcriptions";
    const V1_ROUTE: &str = "/v1/audio/transcriptions";

    // パスやメソッドが異なる要求を先に送る。
    async fn server_with_probe(route: &str) -> MockServer {
        let server = MockServer::start().await;
        let client = reqwest::Client::new();
        client
            .post(format!("{}/probe", server.uri()))
            .send()
            .await
            .unwrap();
        client
            .get(format!("{}{route}", server.uri()))
            .send()
            .await
            .unwrap();
        server
    }

    async fn transcription_request(server: &MockServer) -> wiremock::Request {
        let requests = requests::expect_posts(server, ROUTE).await;
        assert_eq!(requests.len(), 1);
        requests.into_iter().next().expect("文字起こしの要求")
    }

    /// 項目名の閉じ引用符までを数える。`name="language"` は `name="languages[]"` に含まれない。
    fn form_field_count(body: &str, name: &str) -> usize {
        body.matches(&format!("name=\"{name}\"")).count()
    }

    // [SEC-014]
    #[tokio::test]
    async fn an_error_body_never_shows_the_sent_key_or_its_head() {
        const KEY: &str = "test-key-1234567890";
        for body in [
            // JSON の error.message
            serde_json::json!({ "error": { "message": format!("bad key {KEY}") } }).to_string(),
            // JSON でない本文
            format!("bad key {KEY}"),
            // 300 文字で切り詰める位置にキーがかかる本文
            format!("{}{KEY}", "x".repeat(288)),
            // error.message の無い JSON で、切り詰める位置にキーがかかる
            format!(r#"{{"detail":"{}{KEY}"}}"#, "x".repeat(277)),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(V1_ROUTE))
                .respond_with(ResponseTemplate::new(403).set_body_string(body.clone()))
                .mount(&server)
                .await;
            let t = OpenAiTranscriber::custom("https://example.test/v1", KEY, "model", "ja")
                .unwrap()
                .with_base_url(&format!("{}/v1", server.uri()));
            let message = t
                .transcribe(vec![0; 4], None)
                .await
                .unwrap_err()
                .to_string();
            assert!(!message.contains("test-"), "{body}: {message}");
            assert!(message.contains("HTTP 403"), "{message}");
        }
    }

    // [TRN-008][TRN-025][TRN-009][SEC-004]
    #[tokio::test]
    async fn sends_multipart_and_returns_text() {
        let server = server_with_probe(ROUTE).await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .and(path(ROUTE))
            .and(header("authorization", "Bearer sk-test"))
            .and(body_string_contains("gpt-transcribe"))
            .and(body_string_contains("name=\"languages[]\""))
            .and(body_string_contains("前回の続き"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "こんにちは"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let t =
            OpenAiTranscriber::new("sk-test", "gpt-transcribe", "ja").with_base_url(&server.uri());
        assert_eq!(Transcribe::language(&t), "ja");
        let text = t
            .transcribe(b"RIFFfake".to_vec(), Some("前回の続き".into()))
            .await
            .unwrap();
        assert_eq!(text, "こんにちは");

        let request = transcription_request(&server).await;
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("filename=\"audio.wav\""));
        assert!(body.contains("audio/wav"));
        assert_eq!(form_field_count(&body, "languages[]"), 1);
        assert_eq!(form_field_count(&body, "language"), 0);
    }

    // [TRN-009][TRN-010]
    #[tokio::test]
    async fn auto_language_is_not_sent() {
        let server = server_with_probe(ROUTE).await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .and(path(ROUTE))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "hi"})),
            )
            .mount(&server)
            .await;
        let t = OpenAiTranscriber::new("k", "gpt-transcribe", "auto").with_base_url(&server.uri());
        assert_eq!(Transcribe::language(&t), "");
        t.transcribe(vec![0; 4], None).await.unwrap();
        let request = transcription_request(&server).await;
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("gpt-transcribe"));
        assert_eq!(form_field_count(&body, "language"), 0);
        assert_eq!(form_field_count(&body, "languages[]"), 0);
        assert!(!body.contains("name=\"prompt\""));
    }

    /// gpt-transcribe は言語を `languages[]` で送り、応答の `text` 以外の項目は読まない。
    // [TRN-008][TRN-025][TRN-009][TRN-010]
    #[tokio::test]
    async fn gpt_transcribe_sends_languages_and_reads_text() {
        let server = server_with_probe(ROUTE).await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .and(path(ROUTE))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "こんにちは",
                "languages": [{ "code": "ja" }],
                "usage": { "type": "duration", "seconds": 1 }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let t =
            OpenAiTranscriber::new("sk-test", "gpt-transcribe", "ja").with_base_url(&server.uri());
        let text = t
            .transcribe(b"RIFFfake".to_vec(), Some("前回の続き".into()))
            .await
            .unwrap();
        assert_eq!(text, "こんにちは");

        let request = transcription_request(&server).await;
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("name=\"model\""));
        assert!(body.contains("gpt-transcribe"));
        assert_eq!(form_field_count(&body, "languages[]"), 1);
        assert!(body.contains("ja"));
        assert_eq!(form_field_count(&body, "language"), 0);
        assert!(body.contains("name=\"prompt\""));
        assert!(body.contains("前回の続き"));
        assert!(body.contains("name=\"response_format\""));
        assert!(body.contains("json"));
        assert!(body.contains("filename=\"audio.wav\""));
    }

    // [ERR-003]
    #[tokio::test]
    async fn api_errors_carry_status_and_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": {"message": "Incorrect API key provided", "type": "invalid_request_error"}
            })))
            .mount(&server)
            .await;
        let t = OpenAiTranscriber::new("bad", "gpt-transcribe", "ja").with_base_url(&server.uri());
        let err = t.transcribe(vec![0; 4], None).await.unwrap_err();
        match err {
            CoreError::Api {
                service,
                status,
                message,
            } => {
                assert_eq!(service, "OpenAI");
                assert_eq!(status, 401);
                assert_eq!(message, "Incorrect API key provided");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    // [TRN-012]
    #[test]
    fn hallucinations_and_empty_results_are_dropped() {
        assert_eq!(clean_transcript("  "), None);
        assert_eq!(clean_transcript("。、…"), None);
        assert_eq!(clean_transcript("ご視聴ありがとうございました。"), None);
        assert_eq!(clean_transcript("Thank you for watching!"), None);
        assert_eq!(
            clean_transcript(" 来週までに見積もりを出します。 ").as_deref(),
            Some("来週までに見積もりを出します。")
        );
    }

    // [TRN-012]
    #[test]
    fn every_fixed_phrase_is_dropped_only_when_it_is_the_whole_result() {
        let phrases = [
            "ご視聴ありがとうございました",
            "ご視聴ありがとうございます",
            "チャンネル登録よろしくお願いします",
            "チャンネル登録お願いします",
            "最後までご視聴いただきありがとうございました",
            "Thank you for watching",
            "Thanks for watching",
        ];
        assert_eq!(HALLUCINATIONS.len(), phrases.len());
        for phrase in phrases {
            for text in [
                phrase.to_string(),
                format!(" {phrase}。 "),
                format!("♪{}！", phrase.to_uppercase()),
            ] {
                assert_eq!(
                    decide_transcript(&text, "ja", "", 5_000),
                    Err(TranscriptDrop::Hallucination),
                    "{text}"
                );
            }
            let longer = format!("{phrase}と、田中さんが言いました");
            assert_eq!(
                decide_transcript(&longer, "ja", "", 5_000).as_deref(),
                Ok(longer.as_str())
            );
        }
    }

    // [TRN-010]
    #[test]
    fn context_tail_keeps_last_chars() {
        assert_eq!(context_tail("あいうえお", 3), "うえお");
        assert_eq!(context_tail("abc", 10), "abc");
    }

    // [TRN-028]
    #[test]
    fn short_repeat_is_dropped_but_long_or_different_text_is_kept() {
        let previous = "見積もりは来週です。";
        assert_eq!(
            decide_transcript("見積もりは来週です", "ja", previous, 2_999),
            Err(TranscriptDrop::RepeatedShort)
        );
        assert_eq!(
            decide_transcript("  見積もりは来週です！ ", "ja", previous, 1),
            Err(TranscriptDrop::RepeatedShort)
        );
        assert_eq!(
            decide_transcript(previous, "ja", previous, SHORT_REPEAT_MS).as_deref(),
            Ok(previous)
        );
        assert_eq!(
            decide_transcript("見積もりは、来週です", "ja", previous, 500).as_deref(),
            Ok("見積もりは、来週です")
        );
        assert_eq!(
            decide_transcript("別の文です。", "ja", previous, 800).as_deref(),
            Ok("別の文です。")
        );
        assert_eq!(
            decide_transcript(previous, "ja", "", 100).as_deref(),
            Ok(previous),
            "直前が無い短い文は残す"
        );
    }

    // [TRN-027]
    #[test]
    fn unexpected_script_is_dropped_only_when_language_is_japanese() {
        for (text, reason) in [
            ("مرحبا", TranscriptDrop::UnexpectedScript),
            ("Привет", TranscriptDrop::UnexpectedScript),
            ("안녕", TranscriptDrop::UnexpectedScript),
            ("สวัสดี", TranscriptDrop::UnexpectedScript),
            ("١٢٣", TranscriptDrop::UnexpectedScript),
        ] {
            assert_eq!(
                decide_transcript(text, "ja", "", 5_000),
                Err(reason),
                "{text}"
            );
            assert_eq!(
                decide_transcript(text, "auto", "", 5_000).as_deref(),
                Ok(text),
                "{text}"
            );
            assert_eq!(
                decide_transcript(text, "", "", 5_000).as_deref(),
                Ok(text),
                "{text}"
            );
            assert_eq!(
                decide_transcript(text, "en", "", 5_000).as_deref(),
                Ok(text),
                "{text}"
            );
        }
        for text in [
            "Zoom",
            "ＡＢＣ",
            "１２３",
            "ｱｲｳ",
            "会議",
            "こんにちは",
            "Zoomで話します",
            "価格は100円です",
        ] {
            assert_eq!(
                decide_transcript(text, "ja", "", 1_000).as_deref(),
                Ok(text),
                "{text}"
            );
        }
        assert_eq!(
            decide_transcript("。مرحبا。", "ja", "", 1_000),
            Err(TranscriptDrop::UnexpectedScript)
        );
        assert_eq!(
            decide_transcript("こんにちはمرحبا", "ja", "", 1_000).as_deref(),
            Ok("こんにちはمرحبا")
        );
        assert_eq!(
            decide_transcript("Thank you for watching!", "ja", "", 1_000),
            Err(TranscriptDrop::Hallucination)
        );
    }

    // [TRN-010]
    #[test]
    fn continuation_prompt_is_only_the_previous_chunk_tail() {
        assert_eq!(continuation_prompt(false, Some("直前のチャンク")), None);
        assert_eq!(continuation_prompt(true, None), None);
        assert_eq!(continuation_prompt(true, Some("")), None);
        let previous = "あ".repeat(250);
        assert_eq!(
            continuation_prompt(true, Some(&previous)).as_deref(),
            Some("あ".repeat(CONTEXT_TAIL_CHARS).as_str())
        );
        assert_eq!(
            continuation_prompt(true, Some("短い続き")).as_deref(),
            Some("短い続き")
        );
    }

    // [LOG-010]
    #[test]
    fn transcript_drop_serde_matches_as_str_for_all_variants() {
        for reason in TranscriptDrop::ALL {
            let expected = match reason {
                TranscriptDrop::Empty => "empty",
                TranscriptDrop::Symbols => "symbols",
                TranscriptDrop::Hallucination => "hallucination",
                TranscriptDrop::UnexpectedScript => "unexpectedScript",
                TranscriptDrop::RepeatedShort => "repeatedShort",
            };
            assert_eq!(reason.as_str(), expected);
            let serialized = serde_json::to_value(reason).unwrap();
            assert_eq!(serialized, serde_json::Value::String(expected.to_string()));
            let deserialized: TranscriptDrop = serde_json::from_value(serialized).unwrap();
            assert_eq!(deserialized, reason);
        }
    }

    // [TRN-008][TRN-009][ERR-003][SEC-004]
    #[tokio::test]
    async fn openrouter_and_custom_send_singular_language_and_provider_label() {
        let server = server_with_probe(V1_ROUTE).await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .and(path(V1_ROUTE))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "こんにちは"})),
            )
            .expect(4)
            .mount(&server)
            .await;

        let base = format!("{}/v1", server.uri());

        // 1. OpenRouter（言語指定あり）: language を 1 件だけ送り、languages[] は送らない
        let or_ja = OpenAiTranscriber::openrouter("sk-or-test", "openai/gpt-transcribe", "ja")
            .with_base_url(&base);
        assert_eq!(or_ja.provider(), TranscriptionProvider::OpenRouter);
        assert_eq!(
            or_ja
                .transcribe(b"RIFFfake".to_vec(), Some("文脈".into()))
                .await
                .unwrap(),
            "こんにちは"
        );

        // 2. OpenRouter（自動判定）: language も languages[] も送らない
        let or_auto =
            OpenAiTranscriber::openrouter("sk-or-test", "openai/whisper-large-v3", "auto")
                .with_base_url(&base);
        assert_eq!(
            or_auto
                .transcribe(b"RIFFfake".to_vec(), None)
                .await
                .unwrap(),
            "こんにちは"
        );

        // 3. その他（言語指定あり）: /audio/transcriptions 付き URL を正規化して language を 1 件だけ送る
        let custom_en = OpenAiTranscriber::custom(
            "https://api.example.com/v1/audio/transcriptions/",
            "sk-custom-test",
            "whisper-large-v3",
            "en",
        )
        .unwrap();
        assert_eq!(custom_en.provider(), TranscriptionProvider::Custom);
        assert_eq!(custom_en.base_url(), "https://api.example.com/v1");
        assert_eq!(
            custom_en
                .with_base_url(&base)
                .transcribe(b"RIFFfake".to_vec(), None)
                .await
                .unwrap(),
            "こんにちは"
        );

        // 4. その他（自動判定）: どちらも送らない
        let custom_auto = OpenAiTranscriber::custom(
            "https://api.example.com/v1",
            "sk-custom-test",
            "whisper-large-v3",
            "auto",
        )
        .unwrap()
        .with_base_url(&base);
        assert_eq!(
            custom_auto
                .transcribe(b"RIFFfake".to_vec(), None)
                .await
                .unwrap(),
            "こんにちは"
        );

        let requests = requests::expect_posts(&server, V1_ROUTE).await;
        assert_eq!(requests.len(), 4);

        let body0 = String::from_utf8_lossy(&requests[0].body);
        assert_eq!(
            requests[0].headers.get("authorization").unwrap(),
            "Bearer sk-or-test"
        );
        assert!(body0.contains("openai/gpt-transcribe"));
        assert_eq!(form_field_count(&body0, "language"), 1);
        assert_eq!(form_field_count(&body0, "languages[]"), 0);
        assert!(body0.contains("文脈"));

        let body1 = String::from_utf8_lossy(&requests[1].body);
        assert!(body1.contains("openai/whisper-large-v3"));
        assert_eq!(form_field_count(&body1, "language"), 0);
        assert_eq!(form_field_count(&body1, "languages[]"), 0);

        let body2 = String::from_utf8_lossy(&requests[2].body);
        assert_eq!(
            requests[2].headers.get("authorization").unwrap(),
            "Bearer sk-custom-test"
        );
        assert!(body2.contains("whisper-large-v3"));
        assert_eq!(form_field_count(&body2, "language"), 1);
        assert_eq!(form_field_count(&body2, "languages[]"), 0);

        let body3 = String::from_utf8_lossy(&requests[3].body);
        assert_eq!(form_field_count(&body3, "language"), 0);
        assert_eq!(form_field_count(&body3, "languages[]"), 0);

        // エラー文に選んだ接続先名が入る
        let err_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": { "code": 401, "message": "Invalid key" }
            })))
            .mount(&err_server)
            .await;

        let err_or = OpenAiTranscriber::openrouter("sk-or-bad", "openai/gpt-transcribe", "ja")
            .with_base_url(&err_server.uri())
            .transcribe(b"RIFFfake".to_vec(), None)
            .await
            .unwrap_err();
        assert!(
            err_or
                .to_string()
                .starts_with("OpenRouter の API キーが正しくないか、権限がありません（HTTP 401"),
            "{err_or}"
        );
        assert_eq!(
            err_or.diagnostic().service,
            Some(crate::error::ServiceName::Openrouter)
        );

        let err_custom =
            OpenAiTranscriber::custom("https://api.example.com/v1", "sk-bad", "m", "ja")
                .unwrap()
                .with_base_url(&err_server.uri())
                .transcribe(b"RIFFfake".to_vec(), None)
                .await
                .unwrap_err();
        assert!(
            err_custom.to_string().starts_with(
                "OpenAI 互換 API の API キーが正しくないか、権限がありません（HTTP 401"
            ),
            "{err_custom}"
        );
        assert_eq!(
            err_custom.diagnostic().service,
            Some(crate::error::ServiceName::Custom)
        );
    }

    // [SEC-004]
    #[tokio::test]
    async fn redirects_with_api_key_are_not_followed() {
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .and(requests::is_app)
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "漏えい"})),
            )
            .mount(&target)
            .await;

        for status in [301, 302, 307, 308] {
            let source = MockServer::start().await;
            Mock::given(method("POST"))
                .and(requests::is_app)
                .and(path("/audio/transcriptions"))
                .respond_with(
                    ResponseTemplate::new(status).insert_header(
                        "location",
                        format!("{}/audio/transcriptions", target.uri()),
                    ),
                )
                .expect(1)
                .mount(&source)
                .await;

            let t = OpenAiTranscriber::openrouter("sk-or-secret", "openai/gpt-transcribe", "ja")
                .with_base_url(&source.uri());
            let err = t.transcribe(b"RIFFfake".to_vec(), None).await.unwrap_err();
            assert_eq!(requests::expect_posts(&source, ROUTE).await.len(), 1);
            assert!(
                matches!(err, CoreError::Api { service: "OpenRouter", status: s, .. } if s == status),
                "status {status}: {err:?}"
            );
        }
        assert!(
            requests::app_requests(&target).await.is_empty(),
            "別ホストのリダイレクト先へキー付き要求を送っている"
        );
    }

    /// 応答が JSON でないときは、接続先名入りの文（「その他」は URL 確認案内付き）にし、
    /// 診断に接続先の区分を付け、URL・ホスト名・応答の本文は文にもログにも入れない。再試行もしない。
    // [ERR-013][ERR-006][TRN-026][LOG-056][LOG-061][LOG-085]
    #[tokio::test]
    async fn non_json_response_reports_provider_without_leaking_url_or_body() {
        use crate::debug_log::{DebugLog, LogEvent, SafeNoteId};
        use crate::error::{ErrorDiagnostic, ErrorKind, ServiceName};
        use crate::retry::{is_retryable, retry_async, RetryPolicy};

        let html_body =
            "<html><title>secret-gateway.internal</title><body>sk-secret-body-token</body></html>";
        let missing_text_body = r#"{"ok":true,"host":"secret-gateway.internal"}"#;

        let cases = [
            (
                TranscriptionProvider::OpenAi,
                ServiceName::Openai,
                "openai",
                "OpenAI の応答を読み取れませんでした",
            ),
            (
                TranscriptionProvider::OpenRouter,
                ServiceName::Openrouter,
                "openrouter",
                "OpenRouter の応答を読み取れませんでした",
            ),
            (
                TranscriptionProvider::Custom,
                ServiceName::Custom,
                "custom",
                "OpenAI 互換 API の応答を読み取れませんでした。接続先 URL を確認してください",
            ),
        ];

        for body in [html_body, missing_text_body] {
            for (provider, expected_service, expected_service_str, expected_message) in cases {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(requests::is_app)
                    .and(path("/audio/transcriptions"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(body))
                    .expect(1)
                    .mount(&server)
                    .await;

                let transcriber = match provider {
                    TranscriptionProvider::OpenAi => {
                        OpenAiTranscriber::new("sk-test", "gpt-transcribe", "ja")
                    }
                    TranscriptionProvider::OpenRouter => {
                        OpenAiTranscriber::openrouter("sk-or-test", "openai/gpt-transcribe", "ja")
                    }
                    TranscriptionProvider::Custom => OpenAiTranscriber::custom(
                        "https://custom-secret.example.com/v1",
                        "sk-custom-test",
                        "custom-model",
                        "ja",
                    )
                    .unwrap(),
                }
                .with_base_url(&server.uri());

                let policy = RetryPolicy {
                    max_attempts: 4,
                    base_delay: Duration::from_millis(1),
                    max_delay: Duration::from_millis(2),
                };
                let err = retry_async(
                    &policy,
                    || transcriber.transcribe(b"RIFFfake".to_vec(), None),
                    |_, _| panic!("JSON でない応答は再試行しない"),
                )
                .await
                .unwrap_err();

                assert!(!is_retryable(&err), "{provider:?}");
                assert_eq!(
                    requests::expect_posts(&server, "/audio/transcriptions")
                        .await
                        .len(),
                    1
                );

                let message = err.to_string();
                assert_eq!(message, expected_message, "{provider:?}");
                for forbidden in [
                    "custom-secret.example.com",
                    "secret-gateway.internal",
                    "sk-secret-body-token",
                    "<html>",
                    &server.uri(),
                ] {
                    assert!(
                        !message.contains(forbidden),
                        "エラー文に禁止文字列が含まれています ({provider:?}): {forbidden} in {message}"
                    );
                }

                let diag = ErrorDiagnostic::from_core(&err);
                assert_eq!(diag.kind, ErrorKind::InvalidJson, "{provider:?}");
                assert_eq!(diag.service, Some(expected_service), "{provider:?}");
                assert_eq!(diag.status, None, "{provider:?}");

                let dir = tempfile::tempdir().unwrap();
                let log = DebugLog::open(dir.path()).unwrap();
                log.record(LogEvent::TranscriptionFailed {
                    note_id: SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111"),
                    ms: 42,
                    bytes: 128,
                    attempt: 1,
                    max_attempts: 4,
                    will_retry: false,
                    diagnostic: diag,
                });
                let files = log.files();
                let log_text = std::fs::read_to_string(&files[0]).unwrap();
                let parsed: serde_json::Value =
                    serde_json::from_str(log_text.lines().next().unwrap()).unwrap();
                assert_eq!(parsed["event"], "transcription.failed");
                assert_eq!(parsed["fields"]["kind"], "invalidJson");
                assert_eq!(parsed["fields"]["service"], expected_service_str);
                assert_eq!(parsed["fields"]["willRetry"], false);
                for forbidden in [
                    "custom-secret.example.com",
                    "secret-gateway.internal",
                    "sk-secret-body-token",
                    "<html>",
                    "custom-model",
                ] {
                    assert!(
                        !log_text.contains(forbidden),
                        "ログに禁止文字列が含まれています ({provider:?}): {forbidden}"
                    );
                }
            }
        }
    }
}
