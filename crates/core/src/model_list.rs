//! 接続先の API から、いま使えるモデルの一覧を取り、端末に保存する。
//!
//! 接続先ごとに違うのは、URL・認証・ページ分け・応答の読み方だけで、ほかは共通にする。
//! 保存するのは、画面の選択と要求の項目に使う値だけで、API キーと応答の全文は保存しない。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude::{ModelProfile, ANTHROPIC_VERSION};
use crate::db::Database;
use crate::error::{api_error_message, CoreError, ErrorDiagnostic, ErrorKind, Result, ServiceName};
use crate::http::SharedClient;
use crate::secrets::{self, Provider, SecretStore};
use crate::settings::{custom_base_url_origin, normalize_custom_base_url, MSG_INVALID_CUSTOM_URL};

/// 一覧の取得を打ち切るまでの時間（すべてのページを合わせた時間）。
pub const LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// 続けて取るページの数の上限。
pub const MAX_PAGES: usize = 20;
/// 1 ページの応答の大きさの上限。
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// 一覧に入れるモデルの数の上限。
pub const MAX_MODELS: usize = 2_000;
/// モデルの ID と表示名の文字数の上限。
pub const MAX_ID_CHARS: usize = 200;

/// モデルが受け付ける `output_config.effort` の段階。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffortSupport {
    pub supported: bool,
    pub low: bool,
    pub medium: bool,
    pub high: bool,
}

/// 一覧の 1 件。接続先が返さない項目は `None`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelEntry {
    pub id: String,
    pub display_name: Option<String>,
    /// 系統（`opus`・`sonnet`・`haiku` など）。ID からは推測しない。
    pub line: Option<String>,
    /// 公開日（UNIX 秒）。
    pub released_at: Option<i64>,
    /// 提供の状態（`active`・`deprecated`）。
    pub lifecycle: Option<String>,
    /// 提供の終了の予定日（`YYYY-MM-DD`）。
    pub retires_on: Option<String>,
    /// 出力の上限（トークン）。
    pub max_tokens: Option<u32>,
    pub effort: Option<EffortSupport>,
    pub structured_outputs: Option<bool>,
}

/// 保存してある一覧。どの接続先のものかを一緒に持つ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelList {
    pub provider: Provider,
    /// 「その他（OpenAI 互換）」の接続先 URL。ほかの接続先では `None`。
    pub base_url: Option<String>,
    pub models: Vec<ModelEntry>,
}

/// 一覧を取る接続先。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListTarget {
    pub provider: Provider,
    /// 要求を送る先。
    pub base_url: String,
    /// 一覧と一緒に保存する接続先 URL（「その他」だけ）。
    pub saved_url: Option<String>,
}

impl ListTarget {
    pub fn anthropic() -> Self {
        Self::fixed(Provider::Anthropic, crate::claude::default_base_url())
    }

    pub fn openai() -> Self {
        Self::fixed(
            Provider::OpenAi,
            crate::transcribe::default_openai_base_url(),
        )
    }

    pub fn openrouter() -> Self {
        Self::fixed(
            Provider::OpenRouter,
            crate::transcribe::default_openrouter_base_url(),
        )
    }

    /// 保存してある接続先 URL から作る。URL の扱いは文字起こしの要求と同じ。
    pub fn custom(saved_url: &str) -> Result<Self> {
        let normalized = normalize_custom_base_url(saved_url)?;
        Ok(Self {
            provider: Provider::Custom,
            base_url: crate::transcribe::resolve_custom_base_url(normalized.clone()),
            saved_url: Some(normalized),
        })
    }

    fn fixed(provider: Provider, base_url: String) -> Self {
        Self {
            provider,
            base_url,
            saved_url: None,
        }
    }
}

/// 一覧の要求に付ける資格情報。
#[derive(Debug, Clone, Copy)]
pub enum ListAuth<'a> {
    ApiKey(&'a str),
    /// 短い期限のアクセストークン（本物の API のテストだけで使う）。
    AccessToken(&'a str),
}

/// 接続先の一覧を、すべてのページを続けて取る。1 件も取れなければ失敗にする。
pub async fn fetch_models(
    client: &SharedClient,
    target: &ListTarget,
    auth: ListAuth<'_>,
    timeout: Duration,
) -> Result<Vec<ModelEntry>> {
    match tokio::time::timeout(timeout, fetch_pages(client, target, auth)).await {
        Ok(result) => result,
        Err(_) => Err(CoreError::http_with(
            format!(
                "応答がなくタイムアウトしました（{}）",
                target.provider.label()
            ),
            ErrorKind::Timeout,
            None,
            None,
        )),
    }
}

async fn fetch_pages(
    client: &SharedClient,
    target: &ListTarget,
    auth: ListAuth<'_>,
) -> Result<Vec<ModelEntry>> {
    let http = client.get_or_init()?;
    let label = target.provider.label();
    let service = service_name(target.provider);
    let transport =
        |err: reqwest::Error| CoreError::http_for_service(label, service, err.without_url());
    let (ListAuth::ApiKey(secret) | ListAuth::AccessToken(secret)) = auth;
    let mut models: Vec<ModelEntry> = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let request = http.get(page_url(target, cursor.as_deref())?);
        let request = match (target.provider, auth) {
            (Provider::Anthropic, ListAuth::ApiKey(key)) => request.header("x-api-key", key),
            (_, ListAuth::ApiKey(key) | ListAuth::AccessToken(key)) => request.bearer_auth(key),
        };
        let request = if target.provider == Provider::Anthropic {
            request.header("anthropic-version", ANTHROPIC_VERSION)
        } else {
            request
        };
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(transport)?;
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(CoreError::http_with(
                    format!("{label} の応答が大きすぎます"),
                    ErrorKind::Other,
                    None,
                    Some(status.as_u16()),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(CoreError::Api {
                service: label,
                status: status.as_u16(),
                message: api_error_message(&String::from_utf8_lossy(&body), secret),
            });
        }
        let invalid = || CoreError::InvalidResponse { service };
        let page: Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
        for item in page["data"].as_array().ok_or_else(invalid)? {
            if models.len() >= MAX_MODELS {
                break;
            }
            if let Some(entry) = parse_entry(target.provider, item, secret) {
                if seen.insert(entry.id.clone()) {
                    models.push(entry);
                }
            }
        }
        let next = page["last_id"].as_str().map(str::to_string);
        if page["has_more"] != true
            || models.len() >= MAX_MODELS
            || next.is_none()
            || next == cursor
        {
            break;
        }
        cursor = next;
    }
    if models.is_empty() {
        return Err(CoreError::http_with(
            format!("{label} がモデルを 1 件も返しませんでした"),
            ErrorKind::EmptyResponse,
            None,
            None,
        ));
    }
    // Anthropic の一覧は新しい順で届く。OpenAI 互換の一覧は順序の決まりがないため、公開日で並べる
    if target.provider != Provider::Anthropic {
        models.sort_by_key(|model| std::cmp::Reverse(model.released_at));
    }
    Ok(models)
}

/// ページの URL。接続先ごとに、問い合わせの指定だけが違う。
fn page_url(target: &ListTarget, cursor: Option<&str>) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("{}/models", target.base_url))
        .map_err(|_| CoreError::Other(MSG_INVALID_CUSTOM_URL.into()))?;
    let cursor_name = match target.provider {
        Provider::Anthropic => {
            url.query_pairs_mut().append_pair("limit", "1000");
            "after_id"
        }
        Provider::OpenRouter => {
            url.query_pairs_mut()
                .append_pair("output_modalities", "transcription");
            "after"
        }
        Provider::OpenAi | Provider::Custom => "after",
    };
    if let Some(cursor) = cursor {
        url.query_pairs_mut().append_pair(cursor_name, cursor);
    }
    Ok(url)
}

fn service_name(provider: Provider) -> ServiceName {
    match provider {
        Provider::OpenAi => ServiceName::Openai,
        Provider::OpenRouter => ServiceName::Openrouter,
        Provider::Custom => ServiceName::Custom,
        Provider::Anthropic => ServiceName::Anthropic,
    }
}

/// 一覧に入れる文字列。空・長すぎる・制御文字を含む・送ったキーを含むものは使わない。
fn text(value: &Value, secret: &str) -> Option<String> {
    value
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.trim() == *s
                && s.chars().count() <= MAX_ID_CHARS
                && !s.chars().any(char::is_control)
                && (secret.is_empty() || !s.contains(secret))
        })
        .map(str::to_string)
}

/// `YYYY-MM-DD` で始まる文字列の日付の部分。
fn date(value: &Value) -> Option<String> {
    let date = value.as_str()?.get(..10)?;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()
        .map(|_| date.to_string())
}

/// 応答の 1 件を読む。知らない項目は読まず、型の違う項目は無いものとする。
fn parse_entry(provider: Provider, item: &Value, secret: &str) -> Option<ModelEntry> {
    let mut entry = ModelEntry {
        id: text(&item["id"], secret)?,
        ..ModelEntry::default()
    };
    if provider != Provider::Anthropic {
        entry.display_name = text(&item["name"], secret);
        entry.released_at = item["created"].as_i64().filter(|at| *at > 0);
        entry.retires_on = date(&item["shutdown_date"]).or_else(|| date(&item["expiration_date"]));
        return Some(entry);
    }
    entry.lifecycle = text(&item["lifecycle"], secret);
    if entry.lifecycle.as_deref() == Some("retired") {
        return None;
    }
    entry.display_name = text(&item["display_name"], secret);
    entry.line = text(&item["line"], secret);
    entry.released_at = item["created_at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.timestamp())
        .filter(|at| *at > 0);
    entry.retires_on = date(&item["retires_at"]);
    entry.max_tokens = item["max_tokens"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0);
    let capabilities = &item["capabilities"];
    let effort = &capabilities["effort"];
    let supports = |value: &Value| value["supported"] == true;
    entry.effort = effort.is_object().then(|| EffortSupport {
        supported: supports(effort),
        low: supports(&effort["low"]),
        medium: supports(&effort["medium"]),
        high: supports(&effort["high"]),
    });
    entry.structured_outputs = capabilities["structured_outputs"]["supported"].as_bool();
    Some(entry)
}

/// OpenAI の一覧の ID が、いまの `/audio/transcriptions` の呼び方で使える文字起こしのモデルか。
///
/// 一覧に用途の項目がないため、ID で見分ける。`gpt-` で始まり `transcribe` を含むもののうち、
/// 話者の区別専用（`diarize`）、リアルタイム専用（`live`・`realtime`）、言語を `language` で受け取る
/// `4o` の系統（アプリは `languages[]` を送る）を除く。
pub fn is_openai_transcription_model(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    parts.first() == Some(&"gpt")
        && parts.contains(&"transcribe")
        && !parts
            .iter()
            .any(|part| matches!(*part, "4o" | "diarize" | "live" | "realtime"))
}

/// 系統ごとの、公開日がいちばん新しいモデル。系統の分からないモデルは含めない。
pub fn newest_by_line(models: &[ModelEntry]) -> Vec<&ModelEntry> {
    let mut newest: Vec<&ModelEntry> = Vec::new();
    for model in models.iter().filter(|model| model.line.is_some()) {
        match newest.iter_mut().find(|held| held.line == model.line) {
            Some(held) if model.released_at > held.released_at => *held = model,
            Some(_) => {}
            None => newest.push(model),
        }
    }
    newest
}

/// 画面の選択に出す 1 件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChoice {
    pub id: String,
    pub display_name: Option<String>,
    pub retires_on: Option<String>,
    pub deprecated: bool,
    /// 選択に出すか（出さないモデルは、選んでいるときの知らせにだけ使う）。
    pub selectable: bool,
    /// 会議の相棒の選択に出すか。
    pub companion: bool,
}

/// 保存してある一覧を、画面の選択の形にする。
pub fn choices(list: &ModelList) -> Vec<ModelChoice> {
    list.models
        .iter()
        .map(|model| ModelChoice {
            id: model.id.clone(),
            display_name: model.display_name.clone(),
            retires_on: model.retires_on.clone(),
            deprecated: model.lifecycle.as_deref() == Some("deprecated"),
            selectable: match list.provider {
                Provider::OpenAi => {
                    model.retires_on.is_none() && is_openai_transcription_model(&model.id)
                }
                Provider::OpenRouter => model.retires_on.is_none(),
                Provider::Anthropic | Provider::Custom => true,
            },
            companion: model.structured_outputs != Some(false),
        })
        .collect()
}

/// 画面に渡す一覧。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelListView {
    /// 保存してある一覧。1 度も取れていないときと、キーが未登録のときは `None`。
    pub models: Option<Vec<ModelChoice>>,
    /// 直前の取得に失敗した理由。
    pub error: Option<String>,
}

/// 1 回の取り直しの結果。
#[derive(Debug, Clone)]
pub struct Refresh {
    pub view: ModelListView,
    /// 取れた件数か、失敗の分類。通信しなかったときは `None`。
    pub outcome: Option<std::result::Result<usize, ErrorDiagnostic>>,
}

/// 一覧の取得に使うキー。未登録なら `None`。「その他」のキーは、接続先 URL のオリジンに
/// 結び付いているものだけを返す（SEC-004）。
fn list_key(
    secrets: &dyn SecretStore,
    provider: Provider,
    custom_url: &str,
) -> Result<Option<String>> {
    let key = match provider {
        Provider::Custom => match custom_base_url_origin(custom_url) {
            Some(origin) => match secrets::require_custom_api_key(secrets, &origin) {
                Ok(key) => Some(key),
                Err(CoreError::MissingApiKey(_)) => None,
                Err(err) => return Err(err),
            },
            None => None,
        },
        _ => secrets.get(provider)?,
    };
    Ok(key.filter(|key| !key.trim().is_empty()))
}

/// 保存してある一覧を画面の形で返す。通信しない。`custom_url` は、いま保存してある接続先 URL。
pub fn saved_view(
    db: &Database,
    secrets: &dyn SecretStore,
    provider: Provider,
    custom_url: &str,
) -> Result<ModelListView> {
    if list_key(secrets, provider, custom_url)?.is_none() {
        return Ok(ModelListView::default());
    }
    Ok(ModelListView {
        models: db
            .load_model_list(provider, custom_url)?
            .map(|list| choices(&list)),
        error: None,
    })
}

/// 接続先の一覧を取り直して保存する。キーが未登録のときは通信しない。
/// 失敗したときは、保存してある一覧と理由を返す。
/// `target` が `None` なのは、「その他」の接続先 URL が保存されていないとき。
pub async fn refresh(
    client: &SharedClient,
    lists: &ModelListState,
    db: &Mutex<Database>,
    secrets: &dyn SecretStore,
    target: Option<ListTarget>,
    timeout: Duration,
) -> Result<Refresh> {
    let nothing = Refresh {
        view: ModelListView::default(),
        outcome: None,
    };
    let Some(target) = target else {
        return Ok(nothing);
    };
    let provider = target.provider;
    let custom_url = target.saved_url.clone().unwrap_or_default();
    // 番号は、キーを読む前に取る。読んだあとでキーが変わった取得の応答を保存しないため
    let ticket = lists.begin(provider);
    let Some(key) = list_key(secrets, provider, &custom_url)? else {
        return Ok(nothing);
    };
    let fetched = fetch_models(client, &target, ListAuth::ApiKey(&key), timeout).await;
    let db = db.lock().unwrap_or_else(|err| err.into_inner());
    let (outcome, error) = match fetched {
        Ok(models) => {
            let count = models.len();
            let list = ModelList {
                provider,
                base_url: target.saved_url,
                models,
            };
            lists.commit(ticket, &db, &list)?;
            (Ok(count), None)
        }
        Err(err) => (
            Err(err.diagnostic()),
            lists.is_current(&ticket).then(|| err.to_string()),
        ),
    };
    let mut view = saved_view(&db, secrets, provider, &custom_url)?;
    view.error = error;
    Ok(Refresh {
        view,
        outcome: Some(outcome),
    })
}

/// 取得の 1 回分の番号。
#[derive(Debug, Clone, Copy)]
pub struct FetchTicket {
    provider: Provider,
    epoch: u64,
    sequence: u64,
}

#[derive(Debug, Default)]
struct Sequence {
    /// API キーや接続先が変わるたびに進む番号。
    epoch: u64,
    issued: u64,
    committed: u64,
}

/// 取得の番号を持ち、古い取得の応答を保存しないようにする。番号はメモリーだけに持つ。
#[derive(Debug, Default)]
pub struct ModelListState {
    sequences: Mutex<HashMap<Provider, Sequence>>,
}

impl ModelListState {
    /// 取得を始める。API キーを読む前に呼ぶ。
    pub fn begin(&self, provider: Provider) -> FetchTicket {
        let mut sequences = self.lock();
        let sequence = sequences.entry(provider).or_default();
        sequence.issued += 1;
        FetchTicket {
            provider,
            epoch: sequence.epoch,
            sequence: sequence.issued,
        }
    }

    /// 取得を始めたあとで、API キーや接続先が変わっていないか。
    fn is_current(&self, ticket: &FetchTicket) -> bool {
        self.lock()
            .get(&ticket.provider)
            .is_some_and(|sequence| sequence.epoch == ticket.epoch)
    }

    /// 取得した一覧を保存する。取得を始めたあとで API キーや接続先が変わったときと、
    /// 後から始めた取得の一覧を保存したあとは、保存せずに `false` を返す。
    pub fn commit(&self, ticket: FetchTicket, db: &Database, list: &ModelList) -> Result<bool> {
        let mut sequences = self.lock();
        let sequence = sequences.entry(ticket.provider).or_default();
        if ticket.epoch != sequence.epoch || ticket.sequence <= sequence.committed {
            return Ok(false);
        }
        db.set_value(storage_key(ticket.provider), &serde_json::to_string(list)?)?;
        sequence.committed = ticket.sequence;
        Ok(true)
    }

    /// API キーや接続先が変わったときに呼ぶ。保存した一覧を消し、始めていた取得の応答を捨てる。
    pub fn invalidate(&self, provider: Provider, db: &Database) -> Result<()> {
        let mut sequences = self.lock();
        sequences.entry(provider).or_default().epoch += 1;
        db.delete_value(storage_key(provider))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Provider, Sequence>> {
        self.sequences.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// 設定のテーブルで、一覧を保存するキー。
fn storage_key(provider: Provider) -> &'static str {
    match provider {
        Provider::OpenAi => "model_list.openai",
        Provider::OpenRouter => "model_list.openrouter",
        Provider::Custom => "model_list.custom",
        Provider::Anthropic => "model_list.anthropic",
    }
}

impl Database {
    /// 保存してある Anthropic の一覧に合わせた、要求の項目。
    pub fn claude_profile(&self, model: &str) -> ModelProfile {
        let list = self.load_model_list(Provider::Anthropic, "").ok().flatten();
        ModelProfile::new(list.as_ref(), model)
    }

    /// 保存してある一覧。無いとき、壊れていて読めないとき、「その他」の接続先 URL が
    /// 一覧を取ったときと違うときは `None`。`custom_url` は、いま保存してある接続先 URL。
    pub fn load_model_list(
        &self,
        provider: Provider,
        custom_url: &str,
    ) -> Result<Option<ModelList>> {
        let url = (provider == Provider::Custom)
            .then(|| normalize_custom_base_url(custom_url).ok())
            .flatten();
        Ok(self
            .get_value(storage_key(provider))?
            .and_then(|json| serde_json::from_str::<ModelList>(&json).ok())
            .filter(|list| list.provider == provider && list.base_url == url))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::requests;
    use crate::secrets::MemorySecretStore;

    const KEY: &str = "test-key-1234567890";

    fn target(provider: Provider, server: &MockServer) -> ListTarget {
        ListTarget {
            provider,
            base_url: server.uri(),
            saved_url: (provider == Provider::Custom).then(|| "https://example.test/v1".into()),
        }
    }

    async fn fetch(provider: Provider, server: &MockServer) -> Result<Vec<ModelEntry>> {
        fetch_models(
            &SharedClient::new(),
            &target(provider, server),
            ListAuth::ApiKey(KEY),
            Duration::from_secs(5),
        )
        .await
    }

    async fn serve(server: &MockServer, body: Value) {
        Mock::given(method("GET"))
            .and(requests::is_app)
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn supported(value: bool) -> Value {
        json!({ "supported": value })
    }

    /// 公式の文書の応答の形に、合成の値を入れた Anthropic の 1 件。
    fn claude(id: &str, line: &str, created: &str) -> Value {
        json!({
            "type": "model",
            "id": id,
            "display_name": format!("表示名 {id}"),
            "line": line,
            "created_at": created,
            "lifecycle": "active",
            "deprecated_at": null,
            "retires_at": null,
            "max_input_tokens": 1_000_000,
            "max_tokens": 128_000,
            "capabilities": {
                "effort": {
                    "supported": true,
                    "low": supported(true), "medium": supported(true), "high": supported(true),
                    "max": supported(true), "xhigh": supported(true),
                },
                "structured_outputs": supported(true),
                "unknown_capability": supported(true),
            },
            "unknown_field": { "nested": 1 }
        })
    }

    fn page(data: Vec<Value>, has_more: bool) -> Value {
        let last = data.last().map(|m| m["id"].clone()).unwrap_or(Value::Null);
        json!({ "data": data, "has_more": has_more, "first_id": null, "last_id": last })
    }

    fn ids(models: &[ModelEntry]) -> Vec<&str> {
        models.iter().map(|m| m.id.as_str()).collect()
    }

    // [SET-060]
    #[tokio::test]
    async fn anthropic_list_follows_after_id_until_has_more_is_false() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(requests::is_app)
            .and(path("/models"))
            .and(query_param("limit", "1000"))
            .and(query_param_is_missing("after_id"))
            .and(header("x-api-key", KEY))
            .and(header(
                "anthropic-version",
                crate::claude::ANTHROPIC_VERSION,
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(
                vec![claude("claude-opus-9-9", "opus", "2026-12-01T00:00:00Z")],
                true,
            )))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(requests::is_app)
            .and(path("/models"))
            .and(query_param("after_id", "claude-opus-9-9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(
                vec![claude(
                    "claude-newline-1",
                    "newline",
                    "2026-11-01T00:00:00Z",
                )],
                false,
            )))
            .expect(1)
            .mount(&server)
            .await;

        let models = fetch(Provider::Anthropic, &server).await.unwrap();
        assert_eq!(ids(&models), ["claude-opus-9-9", "claude-newline-1"]);
        let first = &models[0];
        assert_eq!(
            first.display_name.as_deref(),
            Some("表示名 claude-opus-9-9")
        );
        assert_eq!(first.line.as_deref(), Some("opus"));
        assert_eq!(first.released_at, Some(1_796_083_200));
        assert_eq!(first.lifecycle.as_deref(), Some("active"));
        assert_eq!(first.max_tokens, Some(128_000));
        assert_eq!(
            first.effort,
            Some(EffortSupport {
                supported: true,
                low: true,
                medium: true,
                high: true
            })
        );
        assert_eq!(first.structured_outputs, Some(true));
        assert_eq!(models[1].line.as_deref(), Some("newline"));
    }

    // [SET-069][SET-070]
    #[tokio::test]
    async fn anthropic_list_keeps_null_fields_and_drops_retired_models() {
        let server = MockServer::start().await;
        let mut bare = claude("claude-bare", "opus", "1970-01-01T00:00:00Z");
        bare["line"] = Value::Null;
        bare["capabilities"] = Value::Null;
        bare["max_tokens"] = Value::Null;
        let mut deprecated = claude("claude-old", "sonnet", "2025-01-01T00:00:00Z");
        deprecated["lifecycle"] = json!("deprecated");
        deprecated["retires_at"] = json!("2026-01-05T00:00:00Z");
        let mut retired = claude("claude-gone", "sonnet", "2024-01-01T00:00:00Z");
        retired["lifecycle"] = json!("retired");
        serve(&server, page(vec![bare, deprecated, retired], false)).await;

        let models = fetch(Provider::Anthropic, &server).await.unwrap();
        assert_eq!(ids(&models), ["claude-bare", "claude-old"]);
        assert_eq!(models[0].line, None);
        assert_eq!(models[0].effort, None);
        assert_eq!(models[0].structured_outputs, None);
        assert_eq!(models[0].max_tokens, None);
        assert_eq!(models[1].lifecycle.as_deref(), Some("deprecated"));
        assert_eq!(models[1].retires_on.as_deref(), Some("2026-01-05"));
    }

    // [SET-063][SET-064]
    #[test]
    fn list_limits_have_their_product_values() {
        assert_eq!(LIST_TIMEOUT, Duration::from_secs(15));
        assert_eq!(MAX_PAGES, 20);
        assert_eq!(MAX_MODELS, 2_000);
        assert_eq!(MAX_RESPONSE_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_ID_CHARS, 200);
    }

    // [SET-063]
    #[tokio::test]
    async fn an_endless_list_stops_at_the_page_limit() {
        let server = MockServer::start().await;
        let pages = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(move |_: &wiremock::Request| {
                let n = pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(page(
                    vec![claude(
                        &format!("claude-{n}"),
                        "opus",
                        "2026-01-01T00:00:00Z",
                    )],
                    true,
                ))
            })
            .mount(&server)
            .await;

        let models = fetch(Provider::Anthropic, &server).await.unwrap();
        assert_eq!(models.len(), MAX_PAGES);
        assert_eq!(server.received_requests().await.unwrap().len(), MAX_PAGES);
    }

    // [SET-060]
    #[tokio::test]
    async fn the_list_ends_when_has_more_is_false_even_with_a_last_id() {
        let server = MockServer::start().await;
        serve(
            &server,
            page(
                vec![claude("claude-only", "opus", "2026-01-01T00:00:00Z")],
                false,
            ),
        )
        .await;

        let models = fetch(Provider::Anthropic, &server).await.unwrap();
        assert_eq!(ids(&models), ["claude-only"]);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    // [SET-060][SET-069]
    #[tokio::test]
    async fn openai_compatible_list_is_sorted_by_created_and_follows_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(requests::is_app)
            .and(path("/models"))
            .and(query_param_is_missing("after"))
            .and(header("authorization", format!("Bearer {KEY}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list", "has_more": true, "last_id": "no-date",
                "data": [
                    { "id": "old", "created": 100, "shutdown_date": "2027-02-26" },
                    { "id": "no-date" },
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(query_param("after", "no-date"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    { "id": "new", "name": "New Model", "created": 200, "expiration_date": null },
                    { "id": "old", "created": 100 },
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let models = fetch(Provider::OpenAi, &server).await.unwrap();
        assert_eq!(ids(&models), ["new", "old", "no-date"]);
        assert_eq!(models[0].display_name.as_deref(), Some("New Model"));
        assert_eq!(models[1].retires_on.as_deref(), Some("2027-02-26"));
    }

    // [SET-060]
    #[tokio::test]
    async fn openrouter_list_asks_for_transcription_models_and_reads_expiration_date() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(requests::is_app)
            .and(path("/models"))
            .and(query_param("output_modalities", "transcription"))
            .and(header("authorization", format!("Bearer {KEY}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    { "id": "a/old", "created": 1, "expiration_date": "2027-01-31" },
                    { "id": "a/new", "created": 2 },
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let models = fetch(Provider::OpenRouter, &server).await.unwrap();
        assert_eq!(ids(&models), ["a/new", "a/old"]);
        assert_eq!(models[1].retires_on.as_deref(), Some("2027-01-31"));
    }

    // [SET-063][SET-064]
    #[tokio::test]
    async fn unusable_ids_and_oversized_lists_are_cut() {
        let server = MockServer::start().await;
        let mut data = vec![
            json!({ "id": "" }),
            json!({ "id": "x".repeat(MAX_ID_CHARS + 1) }),
            json!({ "id": "line\nbreak" }),
            json!({ "id": 3 }),
            json!({ "id": format!("echo-{KEY}") }),
            json!({ "id": "named", "name": KEY }),
        ];
        data.extend((0..MAX_MODELS + 10).map(|n| json!({ "id": format!("m-{n}") })));
        serve(&server, json!({ "data": data })).await;

        let models = fetch(Provider::Custom, &server).await.unwrap();
        assert_eq!(models.len(), MAX_MODELS);
        assert_eq!(models[0].id, "named");
        assert_eq!(models[0].display_name, None);
        assert!(!serde_json::to_string(&models).unwrap().contains(KEY));
    }

    // [SET-063]
    #[tokio::test]
    async fn an_oversized_response_is_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(" ".repeat(MAX_RESPONSE_BYTES + 1)),
            )
            .mount(&server)
            .await;
        let err = fetch(Provider::Custom, &server).await.unwrap_err();
        assert!(err.to_string().contains("大きすぎ"), "{err}");
    }

    // [SET-068]
    #[tokio::test]
    async fn errors_explain_the_failure_without_the_key() {
        for (status, body, expected) in [
            (
                401,
                format!(r#"{{"error":{{"message":"bad key {KEY}"}}}}"#),
                "API キーが正しくないか",
            ),
            (404, "Not Found".to_string(), "HTTP 404"),
            (429, String::new(), "利用上限"),
            (200, "<html>".to_string(), "読み取れませんでした"),
            (200, r#"{"models":[]}"#.to_string(), "読み取れませんでした"),
            (200, r#"{"data":[]}"#.to_string(), "1 件も返しませんでした"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/models"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
            let message = fetch(Provider::Custom, &server)
                .await
                .unwrap_err()
                .to_string();
            assert!(message.contains(expected), "{status}: {message}");
            assert!(!message.contains(KEY), "{message}");
            assert!(!message.contains(&server.uri()), "{message}");
        }
    }

    // [SEC-014]
    #[tokio::test]
    async fn an_error_body_never_shows_the_sent_key_or_its_head() {
        for body in [
            // JSON の error.message
            json!({ "error": { "message": format!("bad key {KEY}") } }).to_string(),
            // JSON でない本文
            format!("bad key {KEY}"),
            // 300 文字で切り詰める位置にキーがかかる本文
            format!("{}{KEY}", "x".repeat(288)),
            // error.message の無い JSON で、切り詰める位置にキーがかかる
            format!(r#"{{"detail":"{}{KEY}"}}"#, "x".repeat(277)),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/models"))
                .respond_with(ResponseTemplate::new(403).set_body_string(body.clone()))
                .mount(&server)
                .await;
            let message = fetch(Provider::Custom, &server)
                .await
                .unwrap_err()
                .to_string();
            assert!(!message.contains("test-"), "{body}: {message}");
            assert!(message.contains("HTTP 403"), "{message}");
        }
    }

    // [SET-063]
    #[tokio::test]
    async fn a_slow_list_times_out() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let err = fetch_models(
            &SharedClient::new(),
            &target(Provider::Custom, &server),
            ListAuth::ApiKey(KEY),
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("タイムアウト"), "{err}");
    }

    // [SEC-004][SET-062]
    #[tokio::test]
    async fn a_redirect_is_not_followed_and_the_key_stays_at_the_saved_url() {
        let other = MockServer::start().await;
        serve(&other, json!({ "data": [{ "id": "leaked" }] })).await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/models", other.uri()).as_str()),
            )
            .mount(&server)
            .await;

        let err = fetch(Provider::Custom, &server).await.unwrap_err();
        assert!(err.to_string().contains("HTTP 302"), "{err}");
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    // [SET-060]
    #[test]
    fn targets_use_the_transcription_base_urls() {
        assert_eq!(
            ListTarget::anthropic().base_url,
            crate::claude::ANTHROPIC_BASE_URL
        );
        assert_eq!(
            ListTarget::openai().base_url,
            crate::transcribe::OPENAI_BASE_URL
        );
        assert_eq!(
            ListTarget::openrouter().base_url,
            crate::transcribe::OPENROUTER_BASE_URL
        );
        let custom = ListTarget::custom("https://example.test/v1/audio/transcriptions/").unwrap();
        assert_eq!(custom.base_url, "https://example.test/v1");
        assert_eq!(custom.saved_url.as_deref(), Some("https://example.test/v1"));
        assert!(ListTarget::custom("http://example.test/v1").is_err());
        assert!(ListTarget::custom("").is_err());
    }

    // [SET-071]
    #[test]
    fn openai_transcription_models_are_picked_by_id() {
        for id in [
            "gpt-transcribe",
            "gpt-transcribe-2026-12-01",
            "gpt-6-transcribe",
            "gpt-mini-transcribe",
        ] {
            assert!(is_openai_transcription_model(id), "{id}");
        }
        for id in [
            "whisper-1",
            "gpt-4o-transcribe",
            "gpt-4o-mini-transcribe",
            "gpt-4o-transcribe-diarize",
            "gpt-transcribe-diarize",
            "gpt-live-transcribe",
            "gpt-realtime-whisper",
            "gpt-realtime-transcribe",
            "gpt-6-sol",
            "ft:gpt-transcribe:acme::abc",
            "transcribe",
        ] {
            assert!(!is_openai_transcription_model(id), "{id}");
        }
    }

    /// 系統ごとの最新は公開日で決め、系統の分からないモデルは含めない。
    // [CHT-013]
    #[test]
    fn newest_by_line_picks_one_model_for_each_known_line() {
        let model = |id: &str, line: Option<&str>, released_at| ModelEntry {
            line: line.map(str::to_string),
            released_at,
            ..entry(id)
        };
        let models = [
            model("a-2", Some("a"), Some(20)),
            model("b-1", Some("b"), None),
            model("a-1", Some("a"), Some(10)),
            model("x", None, Some(99)),
            model("b-2", Some("b"), Some(5)),
        ];
        let ids: Vec<&str> = newest_by_line(&models)
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["a-2", "b-2"]);
    }

    fn entry(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            ..ModelEntry::default()
        }
    }

    fn list(provider: Provider, models: Vec<ModelEntry>) -> ModelList {
        ModelList {
            provider,
            base_url: (provider == Provider::Custom).then(|| "https://example.test/v1".into()),
            models,
        }
    }

    fn selectable(provider: Provider, models: Vec<ModelEntry>) -> Vec<String> {
        choices(&list(provider, models))
            .into_iter()
            .filter(|c| c.selectable)
            .map(|c| c.id)
            .collect()
    }

    // [SET-071][SET-072]
    #[test]
    fn choices_hide_models_that_cannot_be_used() {
        let retiring = ModelEntry {
            retires_on: Some("2027-02-26".into()),
            ..entry("gpt-transcribe-2025-01-01")
        };
        assert_eq!(
            selectable(
                Provider::OpenAi,
                vec![
                    entry("gpt-transcribe"),
                    retiring.clone(),
                    entry("gpt-6-sol"),
                    entry("gpt-live-transcribe"),
                ]
            ),
            ["gpt-transcribe"]
        );
        assert_eq!(
            selectable(Provider::OpenRouter, vec![entry("a/b"), retiring.clone()]),
            ["a/b"]
        );
        assert_eq!(
            selectable(Provider::Custom, vec![entry("chat"), retiring.clone()]).len(),
            2
        );
        assert_eq!(
            selectable(
                Provider::Anthropic,
                vec![entry("claude-x"), retiring.clone()]
            )
            .len(),
            2
        );
        let shown = choices(&list(Provider::OpenAi, vec![retiring]));
        assert_eq!(shown[0].retires_on.as_deref(), Some("2027-02-26"));
    }

    #[test]
    fn only_deprecated_models_are_marked_as_deprecated() {
        let with_lifecycle = |id: &str, lifecycle: Option<&str>| ModelEntry {
            lifecycle: lifecycle.map(str::to_string),
            ..entry(id)
        };
        let flags: Vec<bool> = choices(&list(
            Provider::Anthropic,
            vec![
                with_lifecycle("claude-old", Some("deprecated")),
                with_lifecycle("claude-current", Some("active")),
                with_lifecycle("claude-unknown", None),
            ],
        ))
        .iter()
        .map(|choice| choice.deprecated)
        .collect();
        assert_eq!(flags, [true, false, false]);
    }

    // [SET-078]
    #[test]
    fn companion_choices_need_structured_outputs() {
        let without = ModelEntry {
            structured_outputs: Some(false),
            ..entry("claude-without")
        };
        let flags: Vec<bool> = choices(&list(
            Provider::Anthropic,
            vec![entry("claude-unknown"), without],
        ))
        .into_iter()
        .map(|c| c.companion)
        .collect();
        assert_eq!(flags, [true, false]);
    }

    fn saved(db: &Database, provider: Provider) -> Option<Vec<String>> {
        db.load_model_list(provider, "https://example.test/v1")
            .unwrap()
            .map(|list| list.models.into_iter().map(|m| m.id).collect())
    }

    // [SET-067]
    #[test]
    fn a_response_for_a_previous_key_is_not_saved() {
        let db = Database::open_in_memory().unwrap();
        let state = ModelListState::default();
        let first = state.begin(Provider::Anthropic);
        assert!(state
            .commit(first, &db, &list(Provider::Anthropic, vec![entry("a")]))
            .unwrap());
        let pending = state.begin(Provider::Anthropic);
        state.invalidate(Provider::Anthropic, &db).unwrap();
        assert_eq!(saved(&db, Provider::Anthropic), None);
        assert!(!state
            .commit(pending, &db, &list(Provider::Anthropic, vec![entry("old")]))
            .unwrap());
        assert_eq!(saved(&db, Provider::Anthropic), None);
        let next = state.begin(Provider::Anthropic);
        assert!(state
            .commit(next, &db, &list(Provider::Anthropic, vec![entry("new")]))
            .unwrap());
        assert_eq!(saved(&db, Provider::Anthropic).unwrap(), ["new"]);
    }

    #[test]
    fn an_older_fetch_does_not_overwrite_a_newer_one() {
        let db = Database::open_in_memory().unwrap();
        let state = ModelListState::default();
        let older = state.begin(Provider::OpenAi);
        let newer = state.begin(Provider::OpenAi);
        let other = state.begin(Provider::Anthropic);
        assert!(state
            .commit(newer, &db, &list(Provider::OpenAi, vec![entry("newer")]))
            .unwrap());
        assert!(!state
            .commit(older, &db, &list(Provider::OpenAi, vec![entry("older")]))
            .unwrap());
        assert!(state
            .commit(other, &db, &list(Provider::Anthropic, vec![entry("c")]))
            .unwrap());
        assert_eq!(saved(&db, Provider::OpenAi).unwrap(), ["newer"]);
    }

    // [SET-062]
    #[test]
    fn a_custom_list_is_only_read_for_the_url_it_came_from() {
        let db = Database::open_in_memory().unwrap();
        let state = ModelListState::default();
        let ticket = state.begin(Provider::Custom);
        state
            .commit(ticket, &db, &list(Provider::Custom, vec![entry("a")]))
            .unwrap();
        assert_eq!(saved(&db, Provider::Custom).unwrap(), ["a"]);
        for url in ["https://other.test/v1", "https://example.test/v2", ""] {
            assert_eq!(db.load_model_list(Provider::Custom, url).unwrap(), None);
        }
    }

    #[test]
    fn a_broken_saved_list_is_treated_as_absent_and_leaves_settings_alone() {
        let db = Database::open_in_memory().unwrap();
        db.set_value("model_list.anthropic", "{broken").unwrap();
        assert_eq!(saved(&db, Provider::Anthropic), None);
        // 別の接続先の一覧が入っていても、その接続先のものとしては読まない
        db.set_value(
            "model_list.anthropic",
            &serde_json::to_string(&list(Provider::OpenAi, vec![entry("a")])).unwrap(),
        )
        .unwrap();
        assert_eq!(saved(&db, Provider::Anthropic), None);
        assert_eq!(
            db.load_settings().unwrap(),
            crate::settings::Settings::default()
        );
    }
    const CUSTOM_URL: &str = "https://example.test/v1";

    struct Fixture {
        db: std::sync::Mutex<Database>,
        secrets: MemorySecretStore,
        lists: ModelListState,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                db: std::sync::Mutex::new(Database::open_in_memory().unwrap()),
                secrets: MemorySecretStore::default(),
                lists: ModelListState::default(),
            }
        }

        async fn refresh(&self, provider: Provider, server: &MockServer) -> Refresh {
            refresh(
                &SharedClient::new(),
                &self.lists,
                &self.db,
                &self.secrets,
                Some(target(provider, server)),
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        }

        fn view(&self, provider: Provider) -> ModelListView {
            saved_view(
                &self.db.lock().unwrap(),
                &self.secrets,
                provider,
                CUSTOM_URL,
            )
            .unwrap()
        }
    }

    fn choice_ids(view: &ModelListView) -> Option<Vec<&str>> {
        view.models
            .as_ref()
            .map(|models| models.iter().map(|m| m.id.as_str()).collect())
    }

    // [SET-061]
    #[tokio::test]
    async fn refresh_without_a_key_does_not_connect() {
        let server = MockServer::start().await;
        let fixture = Fixture::new();
        for provider in Provider::ALL {
            let result = fixture.refresh(provider, &server).await;
            assert_eq!(result.view, ModelListView::default());
            assert!(result.outcome.is_none());
        }
        // 「その他」のキーは、結び付けた接続先のものだけを使う
        secrets::set_custom_api_key(&fixture.secrets, "https://other.test", KEY).unwrap();
        assert!(fixture
            .refresh(Provider::Custom, &server)
            .await
            .outcome
            .is_none());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // [SEC-004][SET-066][SET-068]
    #[tokio::test]
    async fn refresh_keeps_the_saved_list_and_reports_the_reason_on_failure() {
        let server = MockServer::start().await;
        let fixture = Fixture::new();
        secrets::set_custom_api_key(&fixture.secrets, "https://example.test", KEY).unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string(format!("no {KEY}")))
            .mount(&server)
            .await;
        let result = fixture.refresh(Provider::Custom, &server).await;
        assert_eq!(result.view.models, None);
        let reason = result.view.error.unwrap();
        assert!(reason.contains("HTTP 404"), "{reason}");
        assert!(!reason.contains(KEY), "{reason}");
        assert_eq!(result.outcome.unwrap().unwrap_err().status, Some(404));

        server.reset().await;
        serve(&server, json!({ "data": [{ "id": "a" }, { "id": "b" }] })).await;
        let result = fixture.refresh(Provider::Custom, &server).await;
        assert_eq!(choice_ids(&result.view).unwrap(), ["a", "b"]);
        assert_eq!(result.view.error, None);
        assert_eq!(result.outcome, Some(Ok(2)));

        server.reset().await;
        let result = fixture.refresh(Provider::Custom, &server).await;
        assert_eq!(choice_ids(&result.view).unwrap(), ["a", "b"]);
        assert!(result.view.error.is_some());
        let stored = fixture
            .db
            .lock()
            .unwrap()
            .get_value("model_list.custom")
            .unwrap()
            .unwrap();
        assert!(!stored.contains(KEY));
    }

    /// 端末に保存する欄は決めたものだけで、応答のほかの欄と API キーは残らない。
    // [SET-066]
    #[tokio::test]
    async fn only_the_listed_fields_are_stored() {
        let server = MockServer::start().await;
        let fixture = Fixture::new();
        fixture.secrets.set(Provider::Anthropic, KEY).unwrap();
        secrets::set_custom_api_key(&fixture.secrets, "https://example.test", KEY).unwrap();
        let mut model = claude("claude-stored", "opus", "2026-12-01T00:00:00Z");
        model["description"] = json!("保存しない説明");
        serve(&server, page(vec![model], false)).await;
        fixture.refresh(Provider::Anthropic, &server).await;
        fixture.refresh(Provider::Custom, &server).await;

        let keys = |value: &Value| -> Vec<String> {
            let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        for (key, provider, base_url) in [
            ("model_list.anthropic", "anthropic", Value::Null),
            ("model_list.custom", "custom", json!(CUSTOM_URL)),
        ] {
            let stored = fixture.db.lock().unwrap().get_value(key).unwrap().unwrap();
            assert!(!stored.contains("保存しない説明"), "{stored}");
            assert!(!stored.contains(KEY), "{stored}");
            let stored: Value = serde_json::from_str(&stored).unwrap();
            assert_eq!(keys(&stored), ["baseUrl", "models", "provider"]);
            assert_eq!(stored["provider"], provider);
            assert_eq!(stored["baseUrl"], base_url);
            assert_eq!(
                keys(&stored["models"][0]),
                [
                    "displayName",
                    "effort",
                    "id",
                    "lifecycle",
                    "line",
                    "maxTokens",
                    "releasedAt",
                    "retiresOn",
                    "structuredOutputs",
                ]
            );
        }
    }

    // [SET-067]
    #[tokio::test]
    async fn refresh_does_not_save_a_response_for_a_key_that_was_replaced() {
        let server = MockServer::start().await;
        let fixture = std::sync::Arc::new(Fixture::new());
        fixture.secrets.set(Provider::Anthropic, KEY).unwrap();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(page(
                        vec![claude("claude-old-key", "opus", "2026-01-01T00:00:00Z")],
                        false,
                    ))
                    .set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        let (result, ()) = tokio::join!(fixture.refresh(Provider::Anthropic, &server), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            fixture
                .lists
                .invalidate(Provider::Anthropic, &fixture.db.lock().unwrap())
                .unwrap();
        });
        assert_eq!(result.view, ModelListView::default());
        assert_eq!(fixture.view(Provider::Anthropic).models, None);
    }

    #[tokio::test]
    async fn a_failed_fetch_for_a_replaced_or_removed_key_reports_no_reason() {
        for replacement in [Some("new-key"), None] {
            let server = MockServer::start().await;
            let fixture = Fixture::new();
            fixture.secrets.set(Provider::Anthropic, KEY).unwrap();
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(401).set_delay(Duration::from_millis(300)))
                .mount(&server)
                .await;
            let (result, ()) = tokio::join!(fixture.refresh(Provider::Anthropic, &server), async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                match replacement {
                    Some(key) => fixture.secrets.set(Provider::Anthropic, key).unwrap(),
                    None => fixture.secrets.delete(Provider::Anthropic).unwrap(),
                }
                fixture
                    .lists
                    .invalidate(Provider::Anthropic, &fixture.db.lock().unwrap())
                    .unwrap();
            });
            assert_eq!(result.view.error, None, "{replacement:?}");
            assert_eq!(result.outcome.unwrap().unwrap_err().status, Some(401));
        }

        // キーを変えていないときは、失敗の理由を返す
        let server = MockServer::start().await;
        let fixture = Fixture::new();
        fixture.secrets.set(Provider::Anthropic, KEY).unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let result = fixture.refresh(Provider::Anthropic, &server).await;
        let reason = result.view.error.unwrap();
        assert!(reason.contains("HTTP 401"), "{reason}");
    }

    #[test]
    fn the_saved_list_is_not_shown_after_the_key_is_gone() {
        let fixture = Fixture::new();
        let db = fixture.db.lock().unwrap();
        let ticket = fixture.lists.begin(Provider::OpenRouter);
        fixture
            .lists
            .commit(ticket, &db, &list(Provider::OpenRouter, vec![entry("a/b")]))
            .unwrap();
        drop(db);
        assert_eq!(fixture.view(Provider::OpenRouter).models, None);
        fixture.secrets.set(Provider::OpenRouter, KEY).unwrap();
        assert_eq!(
            choice_ids(&fixture.view(Provider::OpenRouter)).unwrap(),
            ["a/b"]
        );
    }
}
