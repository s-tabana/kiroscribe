use serde::{Deserialize, Serialize};
use thiserror::Error;

/// デバッグ用のログに残すエラーの分類。
/// 外部ライブラリやサービスのエラー文は入れず、この列挙型の値だけを記録する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    Database,
    CannotOpen,
    NotADatabase,
    DatabaseCorrupt,
    DatabaseBusy,
    DatabaseLocked,
    ReadOnly,
    DiskFull,
    Constraint,
    PermissionDenied,
    InvalidPath,
    InvalidJson,
    NoteNotFound,
    MissingApiKey,
    SecretStore,
    Timeout,
    Connect,
    /// 名前解決に失敗した。
    Dns,
    /// TLS のハンドシェイクに失敗した。
    Tls,
    Network,
    Api,
    Audio,
    AudioAccessDenied,
    AudioDeviceMissing,
    Io,
    Cancelled,
    Refused,
    EmptyResponse,
    AlreadyRecording,
    Finishing,
    Other,
}

/// `std::io::ErrorKind` のうち、ログに記録する分類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IoErrorKind {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    WouldBlock,
    InvalidInput,
    InvalidData,
    TimedOut,
    WriteZero,
    Interrupted,
    UnexpectedEof,
    OutOfMemory,
    StorageFull,
    Unsupported,
    Other,
}

impl IoErrorKind {
    pub fn from_std(kind: std::io::ErrorKind) -> Self {
        Self::from(kind)
    }
}

/// 録音の失敗が、どの操作で起きたか。画面の文には出さず、デバッグ用のログにだけ残す。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioOp {
    ListInputDevices,
    ReadDeviceId,
    ReadMicConfig,
    ReadOutputConfig,
    OpenMic,
    OpenLoopback,
    StartMic,
    StartLoopback,
}

impl AudioOp {
    /// 利用者に見せる文の、操作を表す固定の部分。
    pub fn context(self) -> &'static str {
        match self {
            Self::ListInputDevices => "入力デバイスの一覧を取得できません",
            Self::ReadDeviceId => "装置の識別子を取得できません",
            Self::ReadMicConfig => "マイクの設定を取得できません",
            Self::ReadOutputConfig => "出力デバイスの設定を取得できません",
            Self::OpenMic => "自分の音声を開けません",
            Self::OpenLoopback => "相手の音声を開けません",
            Self::StartMic => "自分の録音を開始できません",
            Self::StartLoopback => "相手の録音を開始できません",
        }
    }
}

/// cpal が分けたエラーの種類。デバッグ用のログに残す固定の値。
/// 装置名やエラーの文は含まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioErrorKind {
    DeviceBusy,
    DeviceChanged,
    DeviceNotAvailable,
    HostUnavailable,
    InvalidInput,
    PermissionDenied,
    RealtimeDenied,
    ResourceExhausted,
    StreamInvalidated,
    UnsupportedConfig,
    UnsupportedOperation,
    Xrun,
    BackendError,
    Other,
}

impl From<std::io::ErrorKind> for IoErrorKind {
    fn from(kind: std::io::ErrorKind) -> Self {
        use std::io::ErrorKind as K;
        match kind {
            K::NotFound => Self::NotFound,
            K::PermissionDenied => Self::PermissionDenied,
            K::AlreadyExists => Self::AlreadyExists,
            K::WouldBlock => Self::WouldBlock,
            K::InvalidInput => Self::InvalidInput,
            K::InvalidData => Self::InvalidData,
            K::TimedOut => Self::TimedOut,
            K::WriteZero => Self::WriteZero,
            K::Interrupted => Self::Interrupted,
            K::UnexpectedEof => Self::UnexpectedEof,
            K::OutOfMemory => Self::OutOfMemory,
            K::StorageFull => Self::StorageFull,
            K::Unsupported => Self::Unsupported,
            _ => Self::Other,
        }
    }
}

/// ログに記録する外部サービスの固定名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceName {
    Openai,
    Openrouter,
    Custom,
    Anthropic,
    Github,
    LogIntake,
}

impl ServiceName {
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "OpenAI" | "openai" => Some(Self::Openai),
            "OpenRouter" | "openrouter" => Some(Self::Openrouter),
            "OpenAI 互換 API" | "custom" => Some(Self::Custom),
            "Anthropic" | "anthropic" => Some(Self::Anthropic),
            "GitHub" | "github" => Some(Self::Github),
            "logIntake" => Some(Self::LogIntake),
            _ => None,
        }
    }
}

/// ログに記録する構造化された診断情報。元のエラー文やパスは含まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorDiagnostic {
    pub kind: ErrorKind,
    pub service: Option<ServiceName>,
    pub status: Option<u16>,
    pub sqlite_code: Option<i32>,
    pub io_kind: Option<IoErrorKind>,
    pub os_error: Option<i32>,
    /// 録音の操作。音声以外のエラーでは空。
    pub audio_op: Option<AudioOp>,
    /// cpal が分けた種類。音声以外のエラーでは空。
    pub audio_error_kind: Option<AudioErrorKind>,
}

impl ErrorDiagnostic {
    pub const fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            service: None,
            status: None,
            sqlite_code: None,
            io_kind: None,
            os_error: None,
            audio_op: None,
            audio_error_kind: None,
        }
    }

    pub const fn only(kind: ErrorKind) -> Self {
        Self::new(kind)
    }

    pub fn from_core(err: &CoreError) -> Self {
        err.diagnostic()
    }
}

/// エラー連鎖から OS のエラー番号を取り出す。エラー文は文字列化しない。
pub fn extract_os_error(err: &(dyn std::error::Error + 'static)) -> Option<i32> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(io_err) = node.downcast_ref::<std::io::Error>() {
            if let Some(code) = io_err.raw_os_error() {
                return Some(code);
            }
            if let Some(inner) = io_err.get_ref() {
                if let Some(code) = extract_os_error(inner) {
                    return Some(code);
                }
            }
        }
        current = node.source();
    }
    None
}

/// コア層で発生するエラー。UI へはメッセージ文字列として渡す。
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("データベースエラー: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("データの変換に失敗しました: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("ノートが見つかりません: {0}")]
    NoteNotFound(String),

    #[error("API キーが設定されていません（{0}）。設定画面から入力してください")]
    MissingApiKey(&'static str),

    #[error("資格情報ストアのエラー: {0}")]
    Secret(String),

    #[error("{0}")]
    Http(HttpFailure),

    #[error("{}", api_display(service, *status, message))]
    Api {
        service: &'static str,
        status: u16,
        message: String,
    },

    #[error("{}", invalid_response_display(*service))]
    InvalidResponse { service: ServiceName },

    #[error("音声デバイスのエラー: {0}")]
    Audio(AudioFailure),

    #[error("入出力エラー: {0}")]
    Io(#[from] std::io::Error),

    #[error("中止しました")]
    Cancelled,

    #[error("Claude がこの内容への回答を控えました。メモや文字起こしの内容を確認して、もう一度お試しください")]
    Refused,

    #[error("{0}")]
    Other(String),
}

impl CoreError {
    /// デバッグ用のログに記録する診断情報を返す。
    /// 外部ライブラリ・OS・サービスのエラー文やパスは含めない。
    pub fn diagnostic(&self) -> ErrorDiagnostic {
        match self {
            CoreError::Database(err) => match err {
                rusqlite::Error::SqliteFailure(ffi_err, _) => {
                    use rusqlite::ErrorCode;
                    let kind = match ffi_err.code {
                        ErrorCode::CannotOpen => ErrorKind::CannotOpen,
                        ErrorCode::NotADatabase => ErrorKind::NotADatabase,
                        ErrorCode::DatabaseCorrupt => ErrorKind::DatabaseCorrupt,
                        ErrorCode::DatabaseBusy => ErrorKind::DatabaseBusy,
                        ErrorCode::DatabaseLocked => ErrorKind::DatabaseLocked,
                        ErrorCode::ReadOnly => ErrorKind::ReadOnly,
                        ErrorCode::DiskFull => ErrorKind::DiskFull,
                        ErrorCode::SystemIoFailure => ErrorKind::Io,
                        ErrorCode::ConstraintViolation => ErrorKind::Constraint,
                        ErrorCode::PermissionDenied => ErrorKind::PermissionDenied,
                        _ => ErrorKind::Database,
                    };
                    ErrorDiagnostic {
                        kind,
                        sqlite_code: Some(ffi_err.extended_code.get()),
                        ..ErrorDiagnostic::new(kind)
                    }
                }
                rusqlite::Error::InvalidPath(_) => ErrorDiagnostic::new(ErrorKind::InvalidPath),
                _ => ErrorDiagnostic::new(ErrorKind::Database),
            },
            CoreError::Serde(_) => ErrorDiagnostic::new(ErrorKind::InvalidJson),
            CoreError::NoteNotFound(_) => ErrorDiagnostic::new(ErrorKind::NoteNotFound),
            CoreError::MissingApiKey(service) => ErrorDiagnostic {
                service: ServiceName::from_label(service),
                ..ErrorDiagnostic::new(ErrorKind::MissingApiKey)
            },
            CoreError::Secret(_) => ErrorDiagnostic::new(ErrorKind::SecretStore),
            CoreError::Http(failure) => ErrorDiagnostic {
                service: failure.service,
                status: failure.status,
                os_error: failure.os_error,
                ..ErrorDiagnostic::new(failure.kind)
            },
            CoreError::Api {
                service, status, ..
            } => ErrorDiagnostic {
                service: ServiceName::from_label(service),
                status: Some(*status),
                ..ErrorDiagnostic::new(ErrorKind::Api)
            },
            CoreError::InvalidResponse { service } => ErrorDiagnostic {
                service: Some(*service),
                ..ErrorDiagnostic::new(ErrorKind::InvalidJson)
            },
            CoreError::Audio(failure) => {
                let kind = if failure.message == crate::audio::capture::MSG_MIC_ACCESS_DENIED {
                    ErrorKind::AudioAccessDenied
                } else if failure.message == crate::audio::capture::MSG_MIC_MISSING {
                    ErrorKind::AudioDeviceMissing
                } else {
                    ErrorKind::Audio
                };
                ErrorDiagnostic {
                    os_error: failure.os_error,
                    audio_op: failure.op,
                    audio_error_kind: failure.audio_error_kind,
                    ..ErrorDiagnostic::new(kind)
                }
            }
            CoreError::Io(io_err) => ErrorDiagnostic {
                io_kind: Some(IoErrorKind::from(io_err.kind())),
                os_error: extract_os_error(io_err),
                ..ErrorDiagnostic::new(ErrorKind::Io)
            },
            CoreError::Cancelled => ErrorDiagnostic::new(ErrorKind::Cancelled),
            CoreError::Refused => ErrorDiagnostic::new(ErrorKind::Refused),
            CoreError::Other(_) => ErrorDiagnostic::new(ErrorKind::Other),
        }
    }

    /// 通信エラー。画面の文と、ログに残す分類・番号を分けて持つ。
    pub fn http_with(
        message: impl Into<String>,
        kind: ErrorKind,
        os_error: Option<i32>,
        status: Option<u16>,
    ) -> Self {
        CoreError::Http(HttpFailure {
            message: message.into(),
            kind,
            service: None,
            os_error,
            status,
        })
    }

    /// 特定のサービスへの通信エラー。画面の文にはサービス名を添え、ログには固定のサービス区分を残す。
    pub fn http_for_service(
        service_label: &'static str,
        service_name: ServiceName,
        err: reqwest::Error,
    ) -> Self {
        let (kind, os_error, status) = classify_reqwest(&err);
        let detail = redact_api_keys(&reqwest_detail(&err));
        let message = format!("{}（{service_label}: {detail}）", reqwest_summary(&err));
        CoreError::Http(HttpFailure {
            message,
            kind,
            service: Some(service_name),
            os_error,
            status,
        })
    }

    /// 操作も OS の番号も無い音声エラー。
    pub fn audio(message: impl Into<String>) -> Self {
        CoreError::Audio(AudioFailure {
            message: message.into(),
            op: None,
            os_error: None,
            audio_error_kind: None,
        })
    }

    /// 音声エラー。画面の文と、ログに残す操作・OS の番号・cpal の種類を分けて持つ。
    pub fn audio_with(
        message: impl Into<String>,
        op: AudioOp,
        os_error: Option<i32>,
        audio_error_kind: Option<AudioErrorKind>,
    ) -> Self {
        CoreError::Audio(AudioFailure {
            message: message.into(),
            op: Some(op),
            os_error,
            audio_error_kind,
        })
    }
}

/// 通信エラー。画面の文とは別に、ログ用の分類と番号を持つ。
#[derive(Debug)]
pub struct HttpFailure {
    message: String,
    pub kind: ErrorKind,
    pub service: Option<ServiceName>,
    pub os_error: Option<i32>,
    pub status: Option<u16>,
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 音声エラー。画面の文とは別に、ログ用の操作と OS の番号を持つ。
#[derive(Debug)]
pub struct AudioFailure {
    pub message: String,
    pub op: Option<AudioOp>,
    pub os_error: Option<i32>,
    pub audio_error_kind: Option<AudioErrorKind>,
}

impl std::fmt::Display for AudioFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `reqwest` のエラーから、ログに残す分類と番号を取る。エラー文は見ない。
pub(crate) fn classify_reqwest(err: &reqwest::Error) -> (ErrorKind, Option<i32>, Option<u16>) {
    let os_error = extract_os_error(err);
    let status = err.status().map(|code| code.as_u16());
    let kind = if err.is_timeout() {
        ErrorKind::Timeout
    } else if err.is_dns() {
        ErrorKind::Dns
    } else if chain_is_tls(err) {
        ErrorKind::Tls
    } else if err.is_connect() {
        ErrorKind::Connect
    } else {
        ErrorKind::Network
    };
    (kind, os_error, status)
}

/// 画面に出す通信エラーの要約。分類が名前解決や TLS でも、これまでの文のままにする。
pub(crate) fn reqwest_summary(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "応答がなくタイムアウトしました"
    } else if err.is_connect() {
        "接続できませんでした。インターネット接続やプロキシの設定を確認してください"
    } else {
        "通信に失敗しました"
    }
}

pub(crate) fn reqwest_detail(err: &reqwest::Error) -> String {
    std::error::Error::source(err)
        .map(|cause| cause.to_string())
        .unwrap_or_else(|| err.to_string())
}

fn chain_is_tls(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    for _ in 0..16 {
        let Some(node) = current else {
            return false;
        };
        if node.is::<native_tls::Error>() {
            return true;
        }
        current = node.source();
    }
    false
}

impl From<reqwest::Error> for CoreError {
    fn from(err: reqwest::Error) -> Self {
        let (kind, os_error, status) = classify_reqwest(&err);
        let message = format!("{}（{}）", reqwest_summary(&err), reqwest_detail(&err));
        CoreError::http_with(message, kind, os_error, status)
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;

/// API キーの断片の代わりに表示する文。
pub const REDACTED_API_KEY: &str = "（キーは表示しません）";

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '*' | '.' | '…' | '•')
}

/// 表示用の文から、API キーらしき文字列（`sk-` で始まるもの）を取り除く。
///
/// OpenAI はキーが誤っているとき、`sk-...abcd` のようにキーの先頭と末尾を含む文を返すことがある。
/// 伏せ字（`*`・`.`・`…`）を挟んだものも、ひと続きのキーとして扱う。
pub fn redact_api_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        // 単語の途中の「sk-」（task-1 など）はキーとみなさない
        let at_word_start = !text[..index]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        if at_word_start && rest.starts_with("sk-") {
            let end = rest
                .char_indices()
                .find(|(_, c)| !is_key_char(*c))
                .map_or(rest.len(), |(at, _)| at);
            // 文末のピリオドと切り詰め記号は文の一部として残す
            let key = rest[..end].trim_end_matches(['.', '…']);
            if key.len() > "sk-".len() {
                out.push_str(REDACTED_API_KEY);
                index += key.len();
                continue;
            }
        }
        let c = rest.chars().next().expect("index は文字の境界");
        out.push(c);
        index += c.len_utf8();
    }
    out
}

fn invalid_response_display(service: ServiceName) -> &'static str {
    match service {
        ServiceName::Openai => "OpenAI の応答を読み取れませんでした",
        ServiceName::Openrouter => "OpenRouter の応答を読み取れませんでした",
        ServiceName::Custom => {
            "OpenAI 互換 API の応答を読み取れませんでした。接続先 URL を確認してください"
        }
        ServiceName::Anthropic => "Anthropic の応答を読み取れませんでした",
        ServiceName::Github => "GitHub の応答を読み取れませんでした",
        ServiceName::LogIntake => "ログの送り先の応答を読み取れませんでした",
    }
}

fn api_display(service: &str, status: u16, message: &str) -> String {
    // メッセージは API が返した文のことがある。どの経路で作られたエラーでも、キーの断片は表示しない
    let message = &redact_api_keys(message);
    match status {
        401 | 403 => format!(
            "{service} の API キーが正しくないか、権限がありません（HTTP {status}: {message}）。設定画面でキーを確認してください"
        ),
        429 => format!("{service} の利用上限に達しました。しばらく待ってから試してください（HTTP 429: {message}）"),
        _ => format!("{service} がエラーを返しました（HTTP {status}）: {message}"),
    }
}

/// API キーを送った要求の、エラーの文からキーを取り除く。送ったキーと同じ文字列
/// （前後の空白を除いた値で照合する）と、`sk-` で始まる断片（[`redact_api_keys`]）が対象。
pub fn redact_sent_key(text: &str, sent_key: &str) -> String {
    let sent_key = sent_key.trim();
    if sent_key.is_empty() {
        return redact_api_keys(text);
    }
    // 送ったキーを先に置き換える。`sk-` の置き換えが先だと、キーの残りの部分が一致しなくなる
    redact_api_keys(&text.replace(sent_key, REDACTED_API_KEY))
}

/// API のエラーレスポンス本文から、利用者に見せるメッセージを取り出す。
/// OpenAI・Anthropic とも `{"error": {"message": "..."}}` の形で返す。
/// 要求で送ったキー `sent_key` と API キーの断片は取り除く（[`redact_sent_key`]）。
pub fn api_error_message(body: &str, sent_key: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    if let Some(message) = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/message"))
        .and_then(|m| m.as_str())
    {
        return redact_sent_key(message, sent_key);
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "（本文なし）".to_string();
    }
    // 先に取り除いてから切り詰める（切り詰めた位置でキーが途切れて、見分けられなくなるのを防ぐ）
    redact_sent_key(trimmed, sent_key)
        .chars()
        .take(300)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // [ERR-004]
    #[test]
    fn extracts_message_from_json_error() {
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        assert_eq!(api_error_message(body, ""), "invalid x-api-key");
        assert_eq!(api_error_message("  ", ""), "（本文なし）");
        assert_eq!(api_error_message("Bad Gateway", ""), "Bad Gateway");
    }

    // [SEC-014]
    #[test]
    fn api_key_fragments_are_removed_from_messages() {
        let cases = [
            // OpenAI がキーの誤りで返す文（先頭と末尾を残した伏せ字）
            (
                "Incorrect API key provided: sk-proj-********************************abcd. You can find your API key at https://platform.openai.com/account/api-keys.",
                "Incorrect API key provided: （キーは表示しません）. You can find your API key at https://platform.openai.com/account/api-keys.",
            ),
            ("Incorrect API key provided: sk-...abcd", "Incorrect API key provided: （キーは表示しません）"),
            ("Incorrect API key provided: sk-abc…wxyz.", "Incorrect API key provided: （キーは表示しません）."),
            // キーそのもの
            ("key=sk-ant-api03-AbC_dEf-123 is invalid", "key=（キーは表示しません） is invalid"),
            ("「sk-test1234」は使えません", "「（キーは表示しません）」は使えません"),
            ("sk-one と sk-two", "（キーは表示しません） と （キーは表示しません）"),
            // キーでないもの
            ("task-1 failed, ask-me later", "task-1 failed, ask-me later"),
            ("prefix sk- only", "prefix sk- only"),
            ("日本語の文はそのまま", "日本語の文はそのまま"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_api_keys(input), expected, "入力: {input}");
        }
    }

    // [SEC-014][LOG-009]
    #[test]
    fn redact_api_keys_handles_trailing_ellipsis_without_weakening_masking() {
        // 切り詰め記号「…」が直後に付いただけの「sk-」はキー本体が無いため置換しない。
        assert_eq!(redact_api_keys("sk-…"), "sk-…");
        assert_eq!(redact_api_keys("sk-.…"), "sk-.…");
        assert_eq!(redact_api_keys("sk-…."), "sk-….");

        // 「…」で切れた API キーの断片もマスクする。
        assert_eq!(redact_api_keys("sk-a…"), format!("{REDACTED_API_KEY}…"));
        assert_eq!(
            redact_api_keys("sk-proj-123…"),
            format!("{REDACTED_API_KEY}…")
        );
        assert_eq!(redact_api_keys("sk-a…."), format!("{REDACTED_API_KEY}…."));

        // 先頭や途中に「…」を含む伏せ字キーは従来どおり全体をマスクする。
        assert_eq!(redact_api_keys("sk-…abcd"), REDACTED_API_KEY);
        assert_eq!(
            redact_api_keys("sk-abc…wxyz."),
            format!("{REDACTED_API_KEY}.")
        );
    }

    // [SEC-014]
    #[test]
    fn api_errors_never_show_key_fragments() {
        // 応答の JSON から取り出すとき
        let body = r#"{"error":{"message":"Incorrect API key provided: sk-proj-****abcd.","type":"invalid_request_error"}}"#;
        let message = api_error_message(body, "");
        assert_eq!(
            message,
            "Incorrect API key provided: （キーは表示しません）."
        );
        // JSON でない本文をそのまま使うとき（300 文字で切る前に取り除く）
        let raw = format!("{} sk-live-{}", "x".repeat(290), "A".repeat(40));
        let message = api_error_message(&raw, "");
        assert!(!message.contains("sk-"), "{message}");
        assert!(message.chars().count() <= 300);

        // どの経路で作られたエラーでも、表示する文には出さない
        for status in [401, 403, 429, 500] {
            let shown = CoreError::Api {
                service: "OpenAI",
                status,
                message: "bad key sk-secret1234".into(),
            }
            .to_string();
            assert!(!shown.contains("sk-secret1234"), "HTTP {status}: {shown}");
            assert!(shown.contains(REDACTED_API_KEY), "HTTP {status}: {shown}");
        }
    }

    // [SEC-014]
    #[test]
    fn the_sent_key_is_removed_from_messages() {
        // 前後の空白を除いた値で照合する
        assert_eq!(
            redact_sent_key("bad key abc+def/123", " abc+def/123\n"),
            format!("bad key {REDACTED_API_KEY}")
        );
        // `sk-` で始まり、ほかの文字も含むキーは、全体を置き換える
        assert_eq!(
            redact_sent_key("bad key sk-abc+def", "sk-abc+def"),
            format!("bad key {REDACTED_API_KEY}")
        );
        // 空のキーでは、何も置き換えない
        for empty in ["", "  "] {
            assert_eq!(redact_sent_key("Bad  Gateway", empty), "Bad  Gateway");
        }
    }

    // [ERR-004]
    #[test]
    fn error_detail_is_cut_at_300_chars() {
        let long = "あ".repeat(400);
        assert_eq!(api_error_message(&long, "").chars().count(), 300);
        // JSON でも、error.message がなければ本文の先頭を使う
        assert_eq!(
            api_error_message(r#"{"detail":"not found"}"#, ""),
            r#"{"detail":"not found"}"#
        );
        // error.message は切らずに使う
        let body = serde_json::json!({ "error": { "message": "い".repeat(400) } }).to_string();
        assert_eq!(api_error_message(&body, "").chars().count(), 400);
    }

    // [REC-002][MIN-003][KEY-007]
    #[test]
    fn key_errors_have_japanese_messages() {
        assert_eq!(
            CoreError::MissingApiKey("OpenAI").to_string(),
            "API キーが設定されていません（OpenAI）。設定画面から入力してください"
        );
        assert_eq!(
            CoreError::MissingApiKey("Anthropic").to_string(),
            "API キーが設定されていません（Anthropic）。設定画面から入力してください"
        );
        assert_eq!(
            CoreError::Secret("アクセスが拒否されました".into()).to_string(),
            "資格情報ストアのエラー: アクセスが拒否されました"
        );
    }

    // [ERR-003]
    #[test]
    fn api_error_display_is_readable() {
        let err = |status| CoreError::Api {
            service: "OpenAI",
            status,
            message: "msg".into(),
        };
        assert_eq!(
            err(401).to_string(),
            "OpenAI の API キーが正しくないか、権限がありません（HTTP 401: msg）。設定画面でキーを確認してください"
        );
        assert!(err(429)
            .to_string()
            .starts_with("OpenAI の利用上限に達しました"));
        assert_eq!(
            err(500).to_string(),
            "OpenAI がエラーを返しました（HTTP 500）: msg"
        );
    }

    /// HTTP の状態コードは、画面の文を変えずに診断へ残す。
    // [LOG-007]
    #[test]
    fn http_status_stays_in_the_diagnostic() {
        let err = CoreError::http_with(
            "GitHub から取得できませんでした（HTTP 404）",
            ErrorKind::Network,
            None,
            Some(404),
        );
        assert_eq!(
            err.to_string(),
            "GitHub から取得できませんでした（HTTP 404）"
        );
        let diag = err.diagnostic();
        assert_eq!(diag.kind, ErrorKind::Network);
        assert_eq!(diag.status, Some(404));
        assert_eq!(diag.os_error, None);
    }

    /// 接続拒否は、これまでの文のまま、OS のエラー番号を残す。
    /// 127.0.0.1 を使う。127.0.0.2 は、Windows で拒否がすぐ返らず時間切れになることがある。
    // [LOG-007][ERR-005]
    #[tokio::test]
    async fn connection_refused_keeps_the_os_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(5))
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        let core = CoreError::from(err);
        let shown = core.to_string();
        assert!(
            shown.starts_with(
                "接続できませんでした。インターネット接続やプロキシの設定を確認してください（"
            ),
            "{shown}"
        );
        let diag = core.diagnostic();
        assert_eq!(diag.kind, ErrorKind::Connect, "{shown}");
        let refused = if cfg!(windows) {
            10061
        } else if cfg!(target_os = "macos") {
            61
        } else {
            111
        };
        assert_eq!(diag.os_error, Some(refused), "{shown}");
        assert!(!format!("{diag:?}").contains("127.0.0.1"), "{diag:?}");
    }

    /// 平文を HTTPS として読む失敗は TLS とし、画面の文の形は変えない。
    // [LOG-007]
    #[tokio::test]
    async fn tls_handshake_failure_is_classified_as_tls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // TLS の接続開始時には HTTP ヘッダーがない。クライアントが終了するまで接続を受ける。
        let mut connections = tokio::task::JoinSet::new();
        let server = async {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                connections.spawn(async move {
                    let mut buf = [0u8; 128];
                    if stream.read(&mut buf).await.is_ok() && buf[0] == 0x16 {
                        let _ = stream.write_all(b"not-tls").await;
                    }
                });
            }
        };
        let request = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(2))
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("https://127.0.0.1:{port}/"))
            .send();
        let err = tokio::select! {
            result = request => result.unwrap_err(),
            _ = server => unreachable!(),
        };
        let core = CoreError::from(err);
        let shown = core.to_string();
        assert!(
            shown.starts_with(
                "接続できませんでした。インターネット接続やプロキシの設定を確認してください（"
            ),
            "{shown}"
        );
        assert_eq!(core.diagnostic().kind, ErrorKind::Tls, "{shown}");
    }

    /// 名前解決の失敗は `dns` にする。画面の文は、これまでの通信の要約のままにする。名前の問い合わせはしない。
    // [LOG-007]
    #[tokio::test]
    async fn dns_failure_is_classified_as_dns() {
        struct FailDns;
        impl reqwest::dns::Resolve for FailDns {
            fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(std::future::ready(Err(Box::new(std::io::Error::other(
                    "名前解決に失敗しました",
                ))
                    as Box<dyn std::error::Error + Send + Sync>)))
            }
        }
        let err = reqwest::Client::builder()
            .dns_resolver(FailDns)
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(2))
            .no_proxy()
            .build()
            .unwrap()
            .get("https://example.invalid/")
            .send()
            .await
            .unwrap_err();
        let core = CoreError::from(err);
        let shown = core.to_string();
        assert!(
            shown.starts_with(
                "接続できませんでした。インターネット接続やプロキシの設定を確認してください（"
            ),
            "{shown}"
        );
        assert_eq!(core.diagnostic().kind, ErrorKind::Dns, "{shown}");
    }
}
