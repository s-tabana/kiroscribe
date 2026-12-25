//! デバッグ用のログの型付きイベント定義と、書き出し・ZIP 出力で共通の検証規則。
//!
//! 任意の文字列や任意の JSON 値を直接ログへ永続化せず、定義したイベントと欄だけを受け付ける。
//! ZIP 出力では、新形式（`v: 2`）の欄を検証し、旧形式（版なし）からは検証できた欄だけを取り出す。

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::browser_signals::{
    is_safe_extension_version, safe_browser_exe, safe_host, sanitize_browser_view, BrowserView,
};
use crate::companion::limits::AiOperation;
use crate::debug_log::{
    format_ms, sanitize_text, shrink_to_budget, Level, Line, Source, LINE_VERSION, MAX_VALUES,
};
use crate::error::{AudioErrorKind, AudioOp, ErrorDiagnostic, ErrorKind, IoErrorKind, ServiceName};
use crate::log_submit::{is_submission_id, SubmitFailureKind};
use crate::meetings::{
    safe_app_name, safe_recorded_app_name, MeetingApp, PhaseName, SafeAppName, Verdict,
};
use crate::mic_store::{
    safe_capture_name, safe_recorded_capture_name, CaptureReport, ChangedMic, LocationKind,
    MicConsent, MicStore, NameKind, UsageLog,
};
use crate::model_list::ModelList;
use crate::recorder::{RecordingErrorKind, RecordingErrorReport};
use crate::recording_check::{CheckAction, EndSign};
use crate::secrets::Provider;
use crate::settings::{
    Settings, TranscriptionProvider, DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL,
    DEFAULT_TRANSCRIPTION_MODEL,
};
use crate::slack_log::{SlackFallbackReason, SlackLineKind, SlackLogLocation, SlackMode};
use crate::transcribe::TranscriptDrop;
use crate::transcript::Speaker;

/// 画面（WebView）から呼び出せる定義済みコマンド名の一覧（IPC-001 と一致させる）。
pub const KNOWN_UI_COMMANDS: &[&str] = &[
    "list_notes",
    "search_notes",
    "create_note",
    "get_note",
    "update_note",
    "delete_note",
    "get_settings",
    "save_settings",
    "get_api_key_status",
    "set_api_key",
    "get_model_list",
    "refresh_model_list",
    "export_markdown",
    "get_search_index_status",
    "add_search_folder",
    "remove_search_folder",
    "set_search_folder_no_content",
    "rebuild_search_index",
    "get_companion_state",
    "open_companion_file",
    "open_companion_note",
    "open_companion_page",
    "get_browser_profiles",
    "append_companion_result",
    "get_companion_window_state",
    "expand_companion_window",
    "collapse_companion_window",
    "close_companion_window",
    "resize_companion_window",
    "open_companion_note_in_main",
    "open_companion_detail",
    "save_markdown",
    "list_audio_devices",
    "list_segments",
    "list_transcript_breaks",
    "get_recording_status",
    "start_recording",
    "pause_recording",
    "resume_recording",
    "stop_recording",
    "answer_recording_check",
    "get_recording_check_remaining",
    "answer_meeting_confirm",
    "enhance_note",
    "cancel_ai",
    "list_chat_messages",
    "clear_chat_messages",
    "send_chat_message",
    "get_popup_state",
    "close_popup",
    "open_note_from_popup",
    "open_settings_from_popup",
    "get_meeting_signal_status",
    "open_meeting_extension",
    "get_debug_log_status",
    "set_debug_verbose",
    "write_debug_log",
    "save_debug_bundle",
    "submit_debug_logs",
    "get_guide",
    "get_release_notes",
    "open_external",
    "get_app_version",
    "get_update_status",
    "check_for_update",
    "install_update",
    "take_update_notice",
];

/// ログ・`SafeSettings` に残す言語の分類。既知外の値は `"other"` にする。
pub fn safe_language(value: &str) -> &'static str {
    match value.trim() {
        "ja" => "ja",
        "en" => "en",
        "auto" => "auto",
        _ => "other",
    }
}

/// 一覧を 1 度も取れていないときもログに残す、公開されている Claude のモデルの名前。
const BUILTIN_CLAUDE_MODELS: [&str; 6] = [
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
];

/// ログ・`SafeSettings` に残すモデルの名前。残せない名前は `"other"`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeModelName(String);

impl SafeModelName {
    /// Claude のモデル。`list` は保存してある Anthropic の一覧。
    /// 公開されている名前（組み込みの名前か、一覧にある名前）だけを残し、手で入力した名前は残さない。
    pub fn claude(list: Option<&ModelList>, value: &str) -> Self {
        let value = value.trim();
        let public =
            BUILTIN_CLAUDE_MODELS.contains(&value) || listed(list, Provider::Anthropic, value);
        Self::public(public, logged_claude_model(value))
    }

    /// 文字起こしのモデル。`list` は、その接続先の保存してある一覧。
    pub fn transcription(
        list: Option<&ModelList>,
        provider: TranscriptionProvider,
        value: &str,
    ) -> Self {
        let value = value.trim();
        let public = match provider {
            TranscriptionProvider::OpenAi => {
                value == DEFAULT_TRANSCRIPTION_MODEL || listed(list, Provider::OpenAi, value)
            }
            TranscriptionProvider::OpenRouter => {
                value == DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL
                    || listed(list, Provider::OpenRouter, value)
            }
            TranscriptionProvider::Custom => false,
        };
        Self::public(public, logged_transcription_model(provider, value))
    }

    fn public(public: bool, name: &str) -> Self {
        Self(if public { name } else { "other" }.to_string())
    }

    /// ログの行から読み直した名前。
    fn from_log(value: &str) -> Self {
        Self(value.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl crate::db::Database {
    /// 保存してある一覧に照らした、ログに残す Claude のモデルの名前。
    pub fn claude_model_name(&self, value: &str) -> SafeModelName {
        let list = self.load_model_list(Provider::Anthropic, "").ok().flatten();
        SafeModelName::claude(list.as_ref(), value)
    }

    /// 保存してある一覧に照らした、ログに残す文字起こしのモデルの名前。
    pub fn transcription_model_name(&self, settings: &Settings) -> SafeModelName {
        let provider = settings.transcription_provider;
        let list = self
            .load_model_list(provider.secret_provider(), &settings.transcription_base_url)
            .ok()
            .flatten();
        SafeModelName::transcription(list.as_ref(), provider, &settings.transcription_model)
    }
}

impl From<&'static str> for SafeModelName {
    fn from(value: &'static str) -> Self {
        Self(value.to_string())
    }
}

fn listed(list: Option<&ModelList>, provider: Provider, value: &str) -> bool {
    list.is_some_and(|list| {
        list.provider == provider && list.models.iter().any(|model| model.id == value)
    })
}

/// 公開のモデル名に使う文字（英小文字・数字・`.`・`-` と、`extra`）だけでできているか。
fn is_model_name(value: &str, extra: &[char]) -> bool {
    value.len() <= 100
        && value.chars().all(|c| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || matches!(c, '.' | '-')
                || extra.contains(&c)
        })
}

/// ログに書く直前と、提出する ZIP に入れる直前に確かめる、Claude のモデルの名前の形。
fn logged_claude_model(value: &str) -> &str {
    if value.starts_with("claude-") && is_model_name(value, &[]) {
        value
    } else {
        "other"
    }
}

/// 文字起こしのモデルの名前の形。`ft:` で始まる名前には組織の名前が、「その他」の名前には
/// 社内のサーバーの名前が入ることがあるため残さない。
fn logged_transcription_model(provider: TranscriptionProvider, value: &str) -> &str {
    let public = match provider {
        TranscriptionProvider::OpenAi => value.starts_with("gpt-") && is_model_name(value, &[]),
        TranscriptionProvider::OpenRouter => {
            !value.starts_with("ft:")
                && value.matches('/').count() == 1
                && is_model_name(value, &['/', ':', '_'])
        }
        TranscriptionProvider::Custom => false,
    };
    if public {
        value
    } else {
        "other"
    }
}

/// ノート ID（UUID）の検証済み値。不正な文字列は `"invalid"` に置き換える。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeNoteId(String);

impl SafeNoteId {
    pub fn from_raw(raw: &str) -> Self {
        match parse_safe_note_id(raw) {
            Some(valid) => Self(valid),
            None => Self("invalid".to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// UUID 形式のノート ID なら正規化済みの小文字ハイフン表現を返す。
pub fn parse_safe_note_id(raw: &str) -> Option<String> {
    if raw == "invalid" {
        return Some("invalid".to_string());
    }
    uuid::Uuid::parse_str(raw)
        .ok()
        .map(|id| id.hyphenated().to_string())
}

/// バージョン文字列の検証（先頭が数字で `.` を含み、ASCII 英数字・`.`・`-`・`+` のみ、32 文字まで）。
pub fn is_safe_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    if !bytes[0].is_ascii_digit() || !value.contains('.') {
        return false;
    }
    if value.to_ascii_lowercase().starts_with("sk-") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

pub fn sanitize_version(raw: &str) -> String {
    if is_safe_version(raw) {
        raw.to_string()
    } else {
        "unknown".to_string()
    }
}

/// OS ビルド番号（例: `26100.2314`）の検証。
pub fn is_safe_os_build(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_digit()
        && bytes[bytes.len() - 1].is_ascii_digit()
        && bytes.iter().all(|b| b.is_ascii_digit() || *b == b'.')
}

/// CPU アーキテクチャ名の検証。
pub fn is_safe_arch(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 16
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// OS 説明文字列（`HKLM` や `/etc/os-release` 由来）の検証・整形。
/// パス記号やドライブ表記を含む値は `"other"` に置き換える。
pub fn sanitize_os_description(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return "other".to_string();
    }
    let lower = cleaned.to_ascii_lowercase();
    let suspicious = cleaned.contains('\\')
        || cleaned.contains('%')
        || cleaned.contains("://")
        || lower.contains(":/")
        || lower.contains("/users/")
        || lower.contains("/home/");
    if suspicious {
        return "other".to_string();
    }
    let masked = sanitize_text(&cleaned);
    if masked.chars().count() > 100 {
        let mut cut: String = masked.chars().take(100).collect();
        cut.push('…');
        cut
    } else {
        masked
    }
}

/// アプリ配布物アセット名（`assets/index-abc123.js` または `index-abc123.js`）の検証。
/// 許可する先頭 `assets/` 以外のパス区切り、空白、非 ASCII、クエリ、フラグメント、親参照、API キー接頭辞は受け付けない。
pub fn is_safe_bundle_asset(name: &str) -> bool {
    let base = name.strip_prefix("assets/").unwrap_or(name);
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "js" | "mjs" | "cjs") {
        return false;
    }
    if stem.is_empty() || stem.len() > 64 {
        return false;
    }
    if stem.to_ascii_lowercase().starts_with("sk-") {
        return false;
    }
    stem.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// RFC 3339 形式の時刻文字列か。
pub fn is_safe_rfc3339(text: &str) -> bool {
    !text.is_empty() && text.len() <= 64 && chrono::DateTime::parse_from_rfc3339(text).is_ok()
}

/// アプリ自身の Rust ソースファイルパス（`crates/core/src/...`・`crates/meeting-host/src/...`・`src-tauri/src/...`）
/// のみを通し、区切り文字を `/` に正規化して返す。
/// 外部クレートやローカルの絶対パス・利用者名・親参照（`..`）は `None` にする。
pub fn sanitize_app_source_file(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 128 {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let allowed_prefix = normalized.starts_with("crates/core/src/")
        || normalized.starts_with("crates/meeting-host/src/")
        || normalized.starts_with("src-tauri/src/");
    if !allowed_prefix || !normalized.ends_with(".rs") {
        return None;
    }
    if normalized.contains("..") || normalized.contains("//") {
        return None;
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
    {
        return None;
    }
    for segment in normalized.split('/') {
        if segment.is_empty() || segment.to_ascii_lowercase().starts_with("sk-") {
            return None;
        }
    }
    Some(normalized)
}

/// アプリ終了の理由（`app.exit` の `reason`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExitReason {
    TrayQuit,
    SessionEnding,
    StartupFailed,
    Update,
    Other,
}

/// Windows のセッション終了通知の段階（`app.session_ending` の `phase`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionEndPhase {
    Query,
    Ending,
    Cancelled,
}

/// Windows のセッション終了通知の種別（`app.session_ending` の `kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionEndKind {
    Shutdown,
    Logoff,
    CloseApp,
    Critical,
}

/// `WM_QUERYENDSESSION` / `WM_ENDSESSION` の `lParam` から取り出した終了通知の区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEndFlags {
    pub kind: SessionEndKind,
    pub logoff: bool,
    pub close_app: bool,
    pub critical: bool,
}

impl SessionEndFlags {
    const ENDSESSION_CLOSEAPP_BIT: u32 = 0x0000_0001;
    const ENDSESSION_CRITICAL_BIT: u32 = 0x4000_0000;
    const ENDSESSION_LOGOFF_BIT: u32 = 0x8000_0000;

    /// Win32 の `lParam` ビットマスクから分類する（`ENDSESSION_*` フラグ）。
    pub fn from_lparam(lparam: isize) -> Self {
        let bits = lparam as usize as u32;
        let logoff = (bits & Self::ENDSESSION_LOGOFF_BIT) != 0;
        let close_app = (bits & Self::ENDSESSION_CLOSEAPP_BIT) != 0;
        let critical = (bits & Self::ENDSESSION_CRITICAL_BIT) != 0;
        let kind = if logoff {
            SessionEndKind::Logoff
        } else if close_app {
            SessionEndKind::CloseApp
        } else if critical {
            SessionEndKind::Critical
        } else {
            SessionEndKind::Shutdown
        };
        Self {
            kind,
            logoff,
            close_app,
            critical,
        }
    }
}

/// パニックが起きたスレッドの区分（`app.panic` の `thread`）。任意のスレッド名は書かない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PanicThreadKind {
    Main,
    TokioWorker,
    Meetings,
    Audio,
    Indexer,
    Other,
}

impl PanicThreadKind {
    /// スレッド名とメインスレッド判定から固定の区分へ変換する。
    pub fn classify(name: Option<&str>, is_main: bool) -> Self {
        if is_main {
            return Self::Main;
        }
        match name {
            Some("main") => Self::Main,
            Some(n) if n.starts_with("tokio-runtime-worker") => Self::TokioWorker,
            Some("kiroscribe-meetings") => Self::Meetings,
            Some(n)
                if n.starts_with("kiroscribe-audio-")
                    || n == "kiroscribe-capture"
                    || n.starts_with("cpal") =>
            {
                Self::Audio
            }
            Some("search-index") => Self::Indexer,
            _ => Self::Other,
        }
    }
}

/// パニックの発生箇所の区分（`app.panic` の `origin`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PanicOrigin {
    App,
    External,
    Unknown,
}

/// 異常終了・パニックの時点で進行中だった処理の区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActiveWorkKind {
    Recording,
    RecordingFinishing,
    Enhance,
    Chat,
    UpdateInstalling,
}

/// 起動失敗の操作段階。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupOp {
    LegacyMigrate,
    DbOpen,
    SettingsLoad,
    SecretStoreOpen,
}

/// 起動失敗の対象種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupTarget {
    LegacyDatabase,
    Database,
    Settings,
    SecretStore,
}

/// ログに残してよい、アプリが定めた固定ファイル名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppFixedFile {
    #[serde(rename = "kiroscribe.db")]
    KiroscribeDb,
    #[serde(rename = "kiroku.db")]
    KirokuDb,
}

/// 更新による再起動の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RestartKind {
    Manual,
    Auto,
}

/// 更新失敗の大分類（LOG-020 の 5 区分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateFailureKind {
    Network,
    Signature,
    ReleaseNotFound,
    UnsupportedTarget,
    Other,
}

/// 更新失敗の詳細分類（プラグインのエラー型から変換し、エラー文は記録しない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateFailureCause {
    Timeout,
    Connect,
    HttpStatus,
    Network,
    Minisign,
    Base64,
    SignatureUtf8,
    SignedVersionMismatch,
    MissingSignedVersion,
    ReleaseNotFound,
    TargetNotFound,
    UnsupportedOs,
    UnsupportedArch,
    Io,
    Semver,
    Serialization,
    UrlParse,
    EmptyEndpoints,
    ExtractPath,
    TempDirMountPoint,
    PreviousAppNotRestored,
    BinaryNotFoundInArchive,
    TempDirNotFound,
    AuthenticationFailed,
    DebInstallFailed,
    PackageInstallFailed,
    InvalidUpdaterFormat,
    HttpHeader,
    FormatDate,
    InsecureTransport,
    ArchiveExtract,
    Tauri,
    Other,
    /// ここから `Artifact` までは、追加の署名（ML-DSA-65）の検証で断った理由。
    Envelope,
    Signature,
    Format,
    Product,
    Channel,
    Target,
    VersionMismatch,
    NotNewer,
    Size,
    Artifact,
    /// 更新の情報が大きさの上限を超えた。
    ResponseTooLarge,
}

/// 手動更新を見送った理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePostponeReason {
    Recording,
    AiBusy,
}

/// 自動更新の判断理由（LOG-024）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoDecisionReason {
    AutoOff,
    VersionSkipped,
    WaitingAfterFailure,
    Downloading,
    NotDownloaded,
    Recording,
    AiBusy,
    WindowUnknown,
    WindowVisible,
    PopupOpen,
    Ready,
}

impl AutoDecisionReason {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "autoOff" => Some(Self::AutoOff),
            "versionSkipped" => Some(Self::VersionSkipped),
            "waitingAfterFailure" => Some(Self::WaitingAfterFailure),
            "downloading" => Some(Self::Downloading),
            "notDownloaded" => Some(Self::NotDownloaded),
            "recording" => Some(Self::Recording),
            "aiBusy" => Some(Self::AiBusy),
            "windowUnknown" => Some(Self::WindowUnknown),
            "windowVisible" => Some(Self::WindowVisible),
            "popupOpen" => Some(Self::PopupOpen),
            "ready" => Some(Self::Ready),
            _ => None,
        }
    }
}

/// 録音開始の失敗段階。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingStartOp {
    CheckState,
    LoadNote,
    LoadSettings,
    LoadApiKey,
    AddBreak,
    StartSession,
}

/// 録音を止めた理由（LOG-006）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReasonKind {
    UserMain,
    UserTray,
    UserPopup,
    UserOther,
    MeetingEnded,
    CheckStop,
    CheckUnanswered,
    AuthError,
    DeviceLost,
    AppQuit,
    TestHarness,
}

/// ストリーム作り直しの理由（LOG-052）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamRebuildReason {
    StreamInvalidated,
    DeviceUnavailable,
    DefaultDeviceChanged,
    StreamError,
}

impl StreamRebuildReason {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "streamInvalidated" => Some(Self::StreamInvalidated),
            "deviceUnavailable" => Some(Self::DeviceUnavailable),
            "defaultDeviceChanged" => Some(Self::DefaultDeviceChanged),
            "streamError" => Some(Self::StreamError),
            _ => None,
        }
    }
}

/// 長い録音の確認のアクション。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingCheckAction {
    AskMeetingGone,
    AskSilence,
    StopMeetingGone,
    StopSilence,
    Withdraw,
}

impl From<CheckAction> for RecordingCheckAction {
    fn from(action: CheckAction) -> Self {
        match action {
            CheckAction::Ask(EndSign::MeetingGone) => Self::AskMeetingGone,
            CheckAction::Ask(EndSign::Silence) => Self::AskSilence,
            CheckAction::Stop(EndSign::MeetingGone) => Self::StopMeetingGone,
            CheckAction::Stop(EndSign::Silence) => Self::StopSilence,
            CheckAction::Withdraw => Self::Withdraw,
        }
    }
}

/// AI 処理の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AiTaskKind {
    Enhance,
    Chat,
}

/// Native Messaging ホストの操作種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostOp {
    LocateLocalDataDir,
    LocateResourceDir,
    ValidateVersion,
    LocateBundledHost,
    LocateHostDir,
    BuildManifest,
    CreateHostDir,
    ReadHostDir,
    CopyHost,
    ReadBundledHost,
    ReadHost,
    CreateManifestDir,
    WriteManifest,
    RemoveManifest,
    RemoveOldHost,
    RemoveTemp,
    ReadRegistry,
    CreateRegistryKey,
    WriteRegistry,
    RemoveRegistry,
    HostIo,
    Host,
}

impl HostOp {
    pub fn from_code(code: &str) -> Self {
        match code {
            "locateLocalDataDir" => Self::LocateLocalDataDir,
            "locateResourceDir" => Self::LocateResourceDir,
            "validateVersion" => Self::ValidateVersion,
            "locateBundledHost" => Self::LocateBundledHost,
            "locateHostDir" => Self::LocateHostDir,
            "buildManifest" => Self::BuildManifest,
            "createHostDir" => Self::CreateHostDir,
            "readHostDir" => Self::ReadHostDir,
            "copyHost" => Self::CopyHost,
            "readBundledHost" => Self::ReadBundledHost,
            "readHost" => Self::ReadHost,
            "createManifestDir" => Self::CreateManifestDir,
            "writeManifest" => Self::WriteManifest,
            "removeManifest" => Self::RemoveManifest,
            "removeOldHost" => Self::RemoveOldHost,
            "removeTemp" => Self::RemoveTemp,
            "readRegistry" => Self::ReadRegistry,
            "createRegistryKey" => Self::CreateRegistryKey,
            "writeRegistry" => Self::WriteRegistry,
            "removeRegistry" => Self::RemoveRegistry,
            "hostIo" => Self::HostIo,
            _ => Self::Host,
        }
    }
}

/// Native Messaging ホスト登録・削除の失敗分類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostFailureKind {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    InvalidInput,
    InvalidData,
    Busy,
    IoError,
    Other,
}

impl HostFailureKind {
    pub fn from_code(code: &str) -> Self {
        match code {
            "notFound" => Self::NotFound,
            "permissionDenied" => Self::PermissionDenied,
            "alreadyExists" => Self::AlreadyExists,
            "invalidInput" => Self::InvalidInput,
            "invalidData" => Self::InvalidData,
            "busy" => Self::Busy,
            "ioError" => Self::IoError,
            _ => Self::Other,
        }
    }
}

/// 削除を見送ったホストのバージョンと分類。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredHostEntry {
    pub version: String,
    pub kind: HostFailureKind,
}

/// 自動録音を見送った理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoRecordSkipReason {
    AutoRecordOff,
    AlreadyRecording,
    AppQuit,
    /// 旧版のログの読み込み互換用。現行は [`Self::NoApiKey`] を使う。
    NoOpenAiKey,
    NoApiKey,
    InvalidTranscriptionSettings,
    UserDeclined,
    ConfirmSuppressed,
    ConfirmTimedOut,
    NoteFailed,
    StartFailed,
}

/// 仕上げ中に保留した自動録音の開始判定を取り消した理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeferCancelReason {
    AutoRecordOff,
    AutoRecordEnabled,
    MeetingStarted,
    MeetingEnded,
    ManualRecordingStarted,
    AppQuit,
    AuthError,
}

/// 録音前の確認を取り下げた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfirmWithdrawReason {
    AutoRecordOff,
    AutoRecordEnabled,
    MeetingStarted,
    MeetingEnded,
    CaptureOnlyCleared,
    PopupClosed,
    WindowClosed,
    WindowDestroyed,
    ManualRecordingStarted,
    Timeout,
}

/// 録音前の確認への応答を捨てた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfirmIgnoreReason {
    StaleRequest,
    MeetingChanged,
}

/// 自動停止を見送った理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoStopSkipReason {
    NoAutoRecording,
    OtherMeeting,
}

/// 画面の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiView {
    Main,
    Popup,
    Companion,
    Other,
}

impl UiView {
    pub fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            Some("main") => Self::Main,
            Some("popup") => Self::Popup,
            Some("companion") => Self::Companion,
            _ => Self::Other,
        }
    }
}

/// 画面コマンド失敗の固定分類（`ui.command_failed` の `kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiCommandErrorKind {
    NotFound,
    MissingApiKey,
    AuthError,
    RateLimit,
    ApiError,
    Network,
    Timeout,
    Database,
    SecretStore,
    Audio,
    Busy,
    Cancelled,
    Refused,
    InvalidInput,
    Io,
    PermissionDenied,
    Signature,
    ReleaseNotFound,
    UnsupportedTarget,
    TooLarge,
    NotConfigured,
    TypeError,
    RangeError,
    SyntaxError,
    ReferenceError,
    UriError,
    DomException,
    AbortError,
    Error,
    CommandError,
    Unknown,
}

impl UiCommandErrorKind {
    pub fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            Some("notFound") => Self::NotFound,
            Some("missingApiKey") => Self::MissingApiKey,
            Some("authError") => Self::AuthError,
            Some("rateLimit") => Self::RateLimit,
            Some("apiError") => Self::ApiError,
            Some("network") => Self::Network,
            Some("timeout") => Self::Timeout,
            Some("database") => Self::Database,
            Some("secretStore") => Self::SecretStore,
            Some("audio") => Self::Audio,
            Some("busy") => Self::Busy,
            Some("cancelled") => Self::Cancelled,
            Some("refused") => Self::Refused,
            Some("invalidInput") => Self::InvalidInput,
            Some("io") => Self::Io,
            Some("permissionDenied") => Self::PermissionDenied,
            Some("signature") => Self::Signature,
            Some("releaseNotFound") => Self::ReleaseNotFound,
            Some("unsupportedTarget") => Self::UnsupportedTarget,
            Some("tooLarge") => Self::TooLarge,
            Some("notConfigured") => Self::NotConfigured,
            Some("typeError") => Self::TypeError,
            Some("rangeError") => Self::RangeError,
            Some("syntaxError") => Self::SyntaxError,
            Some("referenceError") => Self::ReferenceError,
            Some("uriError") => Self::UriError,
            Some("domException") => Self::DomException,
            Some("abortError") => Self::AbortError,
            Some("error") => Self::Error,
            Some("unknown") => Self::Unknown,
            _ => Self::CommandError,
        }
    }
}

/// 画面の捕捉されなかったエラーの固定分類（`ui.error` / `ui.unhandled_rejection` の `kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiErrorKind {
    TypeError,
    ReferenceError,
    RangeError,
    SyntaxError,
    UriError,
    DomException,
    AbortError,
    Error,
    String,
    Unknown,
}

impl UiErrorKind {
    pub fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            Some("typeError") | Some("TypeError") => Self::TypeError,
            Some("referenceError") | Some("ReferenceError") => Self::ReferenceError,
            Some("rangeError") | Some("RangeError") => Self::RangeError,
            Some("syntaxError") | Some("SyntaxError") => Self::SyntaxError,
            Some("uriError") | Some("URIError") => Self::UriError,
            Some("domException") | Some("DOMException") => Self::DomException,
            Some("abortError") | Some("AbortError") => Self::AbortError,
            Some("error") | Some("Error") => Self::Error,
            Some("string") => Self::String,
            _ => Self::Unknown,
        }
    }
}

/// `meeting.check` の Slack 欄。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlackLogFields {
    pub mode: &'static str,
    pub reason: Option<&'static str>,
    pub line_kind: Option<&'static str>,
    pub line_at: Option<String>,
    pub huddle_state: Option<String>,
    pub room: Option<&'static str>,
    pub slack_running_before_join: bool,
}

/// `meeting.check` を組み立てるための型付き入力。
pub struct MeetingCheckFields<'a> {
    pub mic_in_use: Vec<SafeAppName>,
    pub verdict: Verdict,
    pub app: Option<MeetingApp>,
    pub phase: PhaseName,
    pub phase_app: Option<MeetingApp>,
    pub confirming_ms: Option<i64>,
    pub store: Option<&'a MicStore>,
    pub now_ms: Option<i64>,
    pub changed_mics: &'a [ChangedMic],
    pub changed_total: usize,
    pub consent: Option<&'a MicConsent>,
    pub capture: Option<&'a CaptureReport>,
    pub browser: Option<&'a BrowserView>,
    pub slack: Option<SlackLogFields>,
    pub changed: bool,
}

/// 検証・値上限の適用が終わった `meeting.check` のペイロード。
/// 任意の `serde_json::Value` からは直接構築できず、[`MeetingCheckFields::prepare`] からのみ生成する。
#[derive(Debug, Clone, PartialEq)]
pub struct MeetingCheckPayload {
    fields: Map<String, Value>,
}

impl MeetingCheckPayload {
    pub fn as_value(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// `micStore.entries` を省いた形にする（一覧を書かない定期行用）。
    pub fn omit_mic_entries(&mut self) {
        if let Some(store) = self
            .fields
            .get_mut("micStore")
            .and_then(Value::as_object_mut)
        {
            store.remove("entries");
        }
    }

    /// 最上位の `changed` を更新する。
    pub fn set_changed(&mut self, changed: bool) {
        self.fields.insert("changed".into(), Value::Bool(changed));
    }
}

impl MeetingCheckFields<'_> {
    /// 構造化された `meeting.check` の値を組み立て、アプリ名の正規化と値数の上限（1,024）を適用する。
    pub fn to_raw_value(&self) -> Value {
        let mic_in_use: Vec<&str> = self.mic_in_use.iter().map(SafeAppName::as_str).collect();
        let usage = crate::mic_store::usage_fields(UsageLog {
            store: self.store,
            now_ms: self.now_ms,
            changed: self.changed_mics,
            changed_total: self.changed_total,
            consent: self.consent,
            capture: self.capture,
        });
        let browser = self.browser.map(sanitize_browser_view);
        let mut fields = json!({
            "micInUse": mic_in_use,
            "verdict": self.verdict,
            "why": self.verdict.describe(),
            "app": self.app,
            "phase": self.phase,
            "phaseApp": self.phase_app,
            "changed": self.changed,
        });
        if let Some(object) = usage.as_object() {
            for (key, value) in object {
                fields[key.as_str()] = value.clone();
            }
        }
        if let Some(ms) = self.confirming_ms {
            fields["confirmingMs"] = json!(ms);
        }
        fields["browser"] = match browser {
            Some(view) => serde_json::to_value(view).unwrap_or(Value::Null),
            None => Value::Null,
        };
        fields["slack"] = match &self.slack {
            Some(slack) => {
                let safe = SlackLogFields {
                    mode: slack.mode,
                    reason: slack.reason,
                    line_kind: slack.line_kind,
                    line_at: slack
                        .line_at
                        .as_deref()
                        .filter(|s| is_safe_slack_timestamp(s))
                        .map(str::to_string),
                    huddle_state: slack
                        .huddle_state
                        .as_deref()
                        .filter(|s| {
                            !s.is_empty()
                                && s.len() <= 64
                                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        })
                        .map(str::to_string),
                    room: slack.room,
                    slack_running_before_join: slack.slack_running_before_join,
                };
                serde_json::to_value(safe).unwrap_or(Value::Null)
            }
            None => Value::Null,
        };
        fields
    }

    /// 値数の上限（1,024）と文字列整形を適用し、[`MeetingCheckPayload`] を返す。
    pub fn prepare(&self) -> MeetingCheckPayload {
        let mut value = self.to_raw_value();
        shrink_to_budget(&mut value, MAX_VALUES);
        let fields = match value {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        MeetingCheckPayload { fields }
    }
}

/// ログに記録するすべてのイベントの型付き定義。
/// 任意の `String` や `serde_json::Value` を直接受け取らず、各イベントの定義済み欄だけを保持する。
#[derive(Debug, Clone)]
pub enum LogEvent {
    AppStarted {
        app_version: String,
        os: String,
        os_build: Option<String>,
        arch: &'static str,
        autostart: bool,
    },
    AppStartFailed {
        op: StartupOp,
        target: StartupTarget,
        file: Option<AppFixedFile>,
        diagnostic: ErrorDiagnostic,
    },
    AppRestartedAfterUpdate {
        kind: RestartKind,
    },
    AppExit {
        reason: Option<ExitReason>,
    },
    AppSessionEnding {
        phase: SessionEndPhase,
        kind: SessionEndKind,
        logoff: bool,
        close_app: bool,
        critical: bool,
    },
    AppPanic {
        thread: PanicThreadKind,
        origin: PanicOrigin,
        file: Option<String>,
        line: Option<u32>,
        col: Option<u32>,
        active_work: Vec<ActiveWorkKind>,
    },
    AppPreviousExitMissing {
        prev_started_at: Option<String>,
        last_event: Option<String>,
        last_event_at: Option<String>,
        active_work: Vec<ActiveWorkKind>,
        os_rebooted: Option<bool>,
        had_panic: bool,
        had_session_ending: bool,
        version_changed: Option<bool>,
    },
    TraySaveFailed {
        diagnostic: ErrorDiagnostic,
    },
    SettingsMigrationFailed {
        diagnostic: ErrorDiagnostic,
    },
    LogFileFull,
    LogVerboseStarted {
        until_ms: Option<i64>,
    },
    LogVerboseStopped,
    LogVerboseEnded {
        until_ms: i64,
    },
    LogBundleSaving,
    LogSubmitStart {
        bytes: usize,
    },
    LogSubmitDone {
        id: String,
        bytes: usize,
    },
    LogSubmitFailed {
        kind: SubmitFailureKind,
        status: Option<u16>,
        os_error: Option<i32>,
    },
    UpdateChecked {
        current: String,
        available: Option<String>,
    },
    /// 今と同じ版の更新の情報で、追加の署名の検証が働くかを調べた結果。
    UpdateSelfChecked {
        version: String,
        /// 合格なら `None`。
        refusal: Option<UpdateFailureCause>,
    },
    UpdateAutoDecision {
        install: bool,
        reason: AutoDecisionReason,
        auto: bool,
        downloaded: bool,
        downloading: bool,
        recording: bool,
        ai_busy: bool,
        window_known: bool,
        window_visible: Option<bool>,
        popup_open: bool,
        version_skipped: bool,
        version: Option<String>,
    },
    UpdateInstalling {
        auto: bool,
        from: String,
        to: String,
    },
    UpdateInstallPostponed {
        auto: bool,
        reason: UpdatePostponeReason,
    },
    UpdateCheckFailed {
        current: String,
        /// 追加の署名の検証で断った更新の版。ほかの失敗では書かない。
        version: Option<String>,
        kind: UpdateFailureKind,
        cause: UpdateFailureCause,
        status: Option<u16>,
        io_kind: Option<IoErrorKind>,
        os_error: Option<i32>,
    },
    UpdateDownloadFailed {
        current: String,
        /// 追加の署名の検証で断った更新の版。ほかの失敗では書かない。
        version: Option<String>,
        auto: bool,
        kind: UpdateFailureKind,
        cause: UpdateFailureCause,
        status: Option<u16>,
        io_kind: Option<IoErrorKind>,
        os_error: Option<i32>,
    },
    UpdateInstallFailed {
        current: String,
        /// 追加の署名の検証で断った更新の版。ほかの失敗では書かない。
        version: Option<String>,
        auto: bool,
        kind: UpdateFailureKind,
        cause: UpdateFailureCause,
        status: Option<u16>,
        io_kind: Option<IoErrorKind>,
        os_error: Option<i32>,
    },
    RecordingDevicesFailed {
        diagnostic: ErrorDiagnostic,
    },
    RecordingStarted {
        note_id: SafeNoteId,
        auto: Option<MeetingApp>,
        mic_selected: bool,
        system_audio: bool,
        sources: Vec<Speaker>,
        transcription_provider: TranscriptionProvider,
        transcription_model: SafeModelName,
        language: &'static str,
    },
    RecordingStartFailed {
        note_id: SafeNoteId,
        auto: Option<MeetingApp>,
        op: RecordingStartOp,
        diagnostic: ErrorDiagnostic,
    },
    RecordingPaused {
        note_id: SafeNoteId,
    },
    RecordingResumed {
        note_id: SafeNoteId,
    },
    RecordingStopping {
        note_id: SafeNoteId,
        auto: Option<MeetingApp>,
        elapsed_ms: i64,
        reason: StopReasonKind,
    },
    RecordingStopped {
        note_id: SafeNoteId,
        finish_ms: i64,
        transcribed: i64,
        transcription_failed: i64,
        transcription_retried: i64,
        transcription_total_ms: i64,
        transcription_max_ms: i64,
    },
    RecordingStreamRebuilt {
        note_id: SafeNoteId,
        speaker: Speaker,
        reason: StreamRebuildReason,
        ok: bool,
        audio_error_kind: Option<AudioErrorKind>,
        os_error: Option<i32>,
    },
    RecordingError {
        note_id: SafeNoteId,
        report: RecordingErrorReport,
    },
    RecordingCheck {
        note_id: SafeNoteId,
        auto: Option<MeetingApp>,
        action: RecordingCheckAction,
        meeting_detected: bool,
    },
    RecordingCheckAnswered {
        note_id: SafeNoteId,
        keep: bool,
    },
    TranscriptionStarted {
        note_id: SafeNoteId,
        bytes: usize,
    },
    TranscriptionFinished {
        note_id: SafeNoteId,
        ms: i64,
        chars: usize,
    },
    TranscriptionRecovered {
        note_id: SafeNoteId,
        attempt: u32,
        ms: i64,
        bytes: usize,
    },
    TranscriptionFailed {
        note_id: SafeNoteId,
        ms: i64,
        bytes: usize,
        attempt: u32,
        max_attempts: u32,
        will_retry: bool,
        diagnostic: ErrorDiagnostic,
    },
    TranscriptionResult {
        note_id: SafeNoteId,
        speaker: Speaker,
        started_at: i64,
        ended_at: i64,
        chars: usize,
        prompt_chars: usize,
        dropped: Option<TranscriptDrop>,
    },
    AiStarted {
        kind: AiTaskKind,
        note_id: SafeNoteId,
        model: SafeModelName,
    },
    AiFinished {
        kind: AiTaskKind,
        note_id: SafeNoteId,
        ms: i64,
    },
    AiCancelled {
        kind: AiTaskKind,
        note_id: SafeNoteId,
        ms: i64,
    },
    AiFailed {
        kind: AiTaskKind,
        note_id: SafeNoteId,
        ms: i64,
        diagnostic: ErrorDiagnostic,
    },
    /// モデルの一覧を取れた（接続先・件数・かかった時間だけを残す）。
    ModelsFetched {
        provider: Provider,
        ms: i64,
        count: u64,
    },
    /// モデルの一覧を取れなかった。
    ModelsFetchFailed {
        provider: Provider,
        ms: i64,
        diagnostic: ErrorDiagnostic,
    },
    CompanionStarted {
        op: AiOperation,
    },
    CompanionFinished {
        op: AiOperation,
        outcome: CompanionOutcome,
    },
    CompanionFailed {
        op: AiOperation,
        diagnostic: ErrorDiagnostic,
    },
    IndexFileWriteFailed {
        op: IndexFileOp,
        /// 過去のノートの失敗だけに付ける。
        source: Option<IndexSource>,
        diagnostic: ErrorDiagnostic,
    },
    IndexOpenFailed {
        diagnostic: ErrorDiagnostic,
    },
    BrowserReadStarted {
        profiles: usize,
    },
    BrowserReadFinished {
        history: usize,
        bookmarks: usize,
        missing: usize,
        unopenable: usize,
        writing: usize,
        copy_failed: usize,
        unsupported: usize,
    },
    CompanionSuggested,
    CompanionStopped {
        reason: CompanionStopReason,
    },
    CompanionWindowState {
        state: CompanionWindowStateKind,
        trigger: CompanionWindowTrigger,
        found_count: usize,
    },
    CompanionWindowFailed {
        kind: CompanionWindowFailureKind,
        os_error: Option<i32>,
    },
    CompanionWindowProtection {
        status: ContentProtectionStatus,
        os_error: Option<i32>,
    },
    MeetingHostRegisterFailed {
        op: HostOp,
        kind: HostFailureKind,
    },
    MeetingHostCleanupRemoved {
        versions: Vec<String>,
    },
    MeetingHostCleanupDeferred {
        versions: Vec<DeferredHostEntry>,
    },
    MeetingHostCleanupFailed {
        version: Option<String>,
        op: Option<HostOp>,
        kind: HostFailureKind,
    },
    MeetingCheck(MeetingCheckPayload),
    MeetingSlackSwitched {
        mode: SlackMode,
        reason: Option<SlackFallbackReason>,
    },
    MeetingSlackLogSwitched {
        location: SlackLogLocation,
    },
    MeetingStarted {
        app: MeetingApp,
        capture_only: bool,
    },
    MeetingCaptureOnlyCleared {
        app: MeetingApp,
    },
    MeetingEnded {
        app: MeetingApp,
    },
    MeetingAutoRecordEnabled {
        current_meeting: Option<MeetingApp>,
        capture_only: Option<bool>,
    },
    MeetingAutoRecordDeferred {
        app: MeetingApp,
    },
    MeetingAutoRecordDeferCancelled {
        app: MeetingApp,
        reason: DeferCancelReason,
    },
    MeetingAutoRecordConfirming {
        app: MeetingApp,
        request_id: u64,
    },
    MeetingAutoRecordConfirmWithdrawn {
        request_id: u64,
        reason: ConfirmWithdrawReason,
    },
    MeetingAutoRecordConfirmIgnored {
        request_id: u64,
        reason: ConfirmIgnoreReason,
    },
    MeetingAutoRecordStarted {
        app: MeetingApp,
        note_id: SafeNoteId,
    },
    MeetingAutoRecordSkipped {
        app: MeetingApp,
        reason: AutoRecordSkipReason,
        diagnostic: Option<ErrorDiagnostic>,
    },
    MeetingAutoStop {
        app: MeetingApp,
        note_id: SafeNoteId,
    },
    MeetingAutoStopSkipped {
        app: MeetingApp,
        reason: AutoStopSkipReason,
        recording: Option<MeetingApp>,
    },
    UiLoaded {
        view: UiView,
    },
    UiCommandFailed {
        command: &'static str,
        kind: UiCommandErrorKind,
    },
    UiError {
        view: UiView,
        kind: UiErrorKind,
        file: Option<String>,
        line: Option<u32>,
    },
    UiUnhandledRejection {
        view: UiView,
        kind: UiErrorKind,
    },
    UiInvalidEventName {
        level: Level,
    },
}

fn known_ui_command(raw: Option<&str>) -> &'static str {
    let Some(name) = raw else {
        return "other";
    };
    KNOWN_UI_COMMANDS
        .iter()
        .copied()
        .find(|&known| known == name)
        .unwrap_or("other")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompanionOutcome {
    Requested,
    NotRequested,
    Found,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompanionStopReason {
    Disabled,
    MissingApiKey,
    AuthError,
    Limit,
    Paused,
    RecordingStopped,
}

/// 相棒のウィンドウの状態（`companion.window.state` の `state`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompanionWindowStateKind {
    Pill,
    Expanded,
    Hidden,
    Closed,
}

/// 相棒のウィンドウの状態が変わったきっかけ（`companion.window.state` の `trigger`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompanionWindowTrigger {
    RecordingStarted,
    CompanionResumed,
    Found,
    UserExpand,
    UserCollapse,
    UserClose,
    WindowClosed,
    RecordingStopped,
    Paused,
    Disabled,
    MissingApiKey,
    AuthError,
    Limit,
    AppQuit,
}

/// 資料の索引への書き込み操作（`companion.index.write_failed` の `op`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexFileOp {
    Upsert,
    Remove,
}

/// 索引に書き込めなかった資料の種類（`companion.index.write_failed` の `source`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexSource {
    Note,
}

/// 相棒のウィンドウを作成できなかった失敗の分類（`companion.window.failed` の `kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompanionWindowFailureKind {
    AlreadyExists,
    Io,
    Runtime,
    Other,
}

/// 相棒のウィンドウの画面取り込み除外の設定結果（`companion.window.protection` の `status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContentProtectionStatus {
    Applied,
    Failed,
    Unsupported,
}

impl LogEvent {
    /// IPC（画面）から届いた入力を、許可リストで検証して [`LogEvent`] に変換する。
    /// 定義外のイベント名・欄・自由記述はここで除外する。
    pub fn from_ui_ipc(level: &str, event: &str, fields: Option<Value>) -> Self {
        let level = if level == "error" {
            Level::Error
        } else {
            Level::Info
        };
        let normalized = if event.starts_with("ui.") {
            event.to_string()
        } else {
            format!("ui.{event}")
        };
        let map = fields.as_ref().and_then(Value::as_object);
        match normalized.as_str() {
            "ui.loaded" => Self::UiLoaded {
                view: UiView::from_raw(map.and_then(|m| m.get("view")).and_then(Value::as_str)),
            },
            "ui.command_failed" => Self::UiCommandFailed {
                command: known_ui_command(
                    map.and_then(|m| m.get("command")).and_then(Value::as_str),
                ),
                kind: UiCommandErrorKind::from_raw(
                    map.and_then(|m| m.get("kind")).and_then(Value::as_str),
                ),
            },
            "ui.error" => {
                let file = map
                    .and_then(|m| m.get("file"))
                    .and_then(Value::as_str)
                    .filter(|name| is_safe_bundle_asset(name))
                    .map(str::to_string);
                let line = if file.is_some() {
                    map.and_then(|m| m.get("line"))
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n > 0)
                } else {
                    None
                };
                Self::UiError {
                    view: UiView::from_raw(map.and_then(|m| m.get("view")).and_then(Value::as_str)),
                    kind: UiErrorKind::from_raw(
                        map.and_then(|m| m.get("kind")).and_then(Value::as_str),
                    ),
                    file,
                    line,
                }
            }
            "ui.unhandled_rejection" => Self::UiUnhandledRejection {
                view: UiView::from_raw(map.and_then(|m| m.get("view")).and_then(Value::as_str)),
                kind: UiErrorKind::from_raw(
                    map.and_then(|m| m.get("kind")).and_then(Value::as_str),
                ),
            },
            _ => Self::UiInvalidEventName { level },
        }
    }

    pub fn level(&self) -> Level {
        match self {
            Self::AppStartFailed { .. }
            | Self::AppPanic { .. }
            | Self::AppPreviousExitMissing { .. }
            | Self::SettingsMigrationFailed { .. }
            | Self::TraySaveFailed { .. }
            | Self::LogSubmitFailed { .. }
            | Self::UpdateCheckFailed { .. }
            | Self::UpdateDownloadFailed { .. }
            | Self::UpdateInstallFailed { .. }
            | Self::UpdateSelfChecked {
                refusal: Some(_), ..
            }
            | Self::RecordingDevicesFailed { .. }
            | Self::RecordingStartFailed { .. }
            | Self::RecordingError { .. }
            | Self::TranscriptionFailed { .. }
            | Self::AiFailed { .. }
            | Self::ModelsFetchFailed { .. }
            | Self::CompanionFailed { .. }
            | Self::IndexFileWriteFailed { .. }
            | Self::IndexOpenFailed { .. }
            | Self::CompanionWindowFailed { .. }
            | Self::CompanionWindowProtection {
                status: ContentProtectionStatus::Failed,
                ..
            }
            | Self::MeetingHostRegisterFailed { .. }
            | Self::MeetingHostCleanupFailed { .. }
            | Self::UiCommandFailed { .. }
            | Self::UiError { .. }
            | Self::UiUnhandledRejection { .. } => Level::Error,
            Self::TranscriptionStarted { .. }
            | Self::TranscriptionFinished { .. }
            | Self::TranscriptionResult { .. } => Level::Detail,
            Self::UiInvalidEventName { level } => *level,
            _ => Level::Info,
        }
    }

    pub fn source(&self) -> Source {
        match self {
            Self::UiLoaded { .. }
            | Self::UiCommandFailed { .. }
            | Self::UiError { .. }
            | Self::UiUnhandledRejection { .. }
            | Self::UiInvalidEventName { .. } => Source::Ui,
            _ => Source::App,
        }
    }

    pub fn event_name(&self) -> &'static str {
        match self {
            Self::AppStarted { .. } => "app.started",
            Self::AppStartFailed { .. } => "app.start_failed",
            Self::AppRestartedAfterUpdate { .. } => "app.restarted_after_update",
            Self::AppExit { .. } => "app.exit",
            Self::AppSessionEnding { .. } => "app.session_ending",
            Self::AppPanic { .. } => "app.panic",
            Self::AppPreviousExitMissing { .. } => "app.previous_exit_missing",
            Self::SettingsMigrationFailed { .. } => "settings.migration_failed",
            Self::TraySaveFailed { .. } => "settings.tray_save_failed",
            Self::LogFileFull => "log.file.full",
            Self::LogVerboseStarted { .. } => "log.verbose.started",
            Self::LogVerboseStopped => "log.verbose.stopped",
            Self::LogVerboseEnded { .. } => "log.verbose.ended",
            Self::LogBundleSaving => "log.bundle.saving",
            Self::LogSubmitStart { .. } => "log.submit.start",
            Self::LogSubmitDone { .. } => "log.submit.done",
            Self::LogSubmitFailed { .. } => "log.submit.failed",
            Self::UpdateChecked { .. } => "update.checked",
            Self::UpdateSelfChecked { .. } => "update.self_checked",
            Self::UpdateAutoDecision { .. } => "update.auto_decision",
            Self::UpdateInstalling { .. } => "update.installing",
            Self::UpdateInstallPostponed { .. } => "update.install_postponed",
            Self::UpdateCheckFailed { .. } => "update.check_failed",
            Self::UpdateDownloadFailed { .. } => "update.download_failed",
            Self::UpdateInstallFailed { .. } => "update.install_failed",
            Self::RecordingDevicesFailed { .. } => "recording.devices_failed",
            Self::RecordingStarted { .. } => "recording.started",
            Self::RecordingStartFailed { .. } => "recording.start_failed",
            Self::RecordingPaused { .. } => "recording.paused",
            Self::RecordingResumed { .. } => "recording.resumed",
            Self::RecordingStopping { .. } => "recording.stopping",
            Self::RecordingStopped { .. } => "recording.stopped",
            Self::RecordingStreamRebuilt { .. } => "recording.stream_rebuilt",
            Self::RecordingError { .. } => "recording.error",
            Self::RecordingCheck { .. } => "recording.check",
            Self::RecordingCheckAnswered { .. } => "recording.check.answered",
            Self::TranscriptionStarted { .. } => "transcription.started",
            Self::TranscriptionFinished { .. } => "transcription.finished",
            Self::TranscriptionRecovered { .. } => "transcription.recovered",
            Self::TranscriptionFailed { .. } => "transcription.failed",
            Self::TranscriptionResult { .. } => "transcription.result",
            Self::AiStarted { .. } => "ai.started",
            Self::AiFinished { .. } => "ai.finished",
            Self::AiCancelled { .. } => "ai.cancelled",
            Self::AiFailed { .. } => "ai.failed",
            Self::ModelsFetched { .. } => "models.fetched",
            Self::ModelsFetchFailed { .. } => "models.failed",
            Self::CompanionStarted { .. } => "companion.started",
            Self::CompanionFinished { .. } => "companion.finished",
            Self::CompanionFailed { .. } => "companion.failed",
            Self::IndexFileWriteFailed { .. } => "companion.index.write_failed",
            Self::IndexOpenFailed { .. } => "companion.index.open_failed",
            Self::BrowserReadStarted { .. } => "companion.browser.started",
            Self::BrowserReadFinished { .. } => "companion.browser.finished",
            Self::CompanionSuggested => "companion.suggested",
            Self::CompanionStopped { .. } => "companion.stopped",
            Self::CompanionWindowState { .. } => "companion.window.state",
            Self::CompanionWindowFailed { .. } => "companion.window.failed",
            Self::CompanionWindowProtection { .. } => "companion.window.protection",
            Self::MeetingHostRegisterFailed { .. } => "meeting_host.register_failed",
            Self::MeetingHostCleanupRemoved { .. } => "meeting_host.cleanup_removed",
            Self::MeetingHostCleanupDeferred { .. } => "meeting_host.cleanup_deferred",
            Self::MeetingHostCleanupFailed { .. } => "meeting_host.cleanup_failed",
            Self::MeetingCheck(_) => "meeting.check",
            Self::MeetingSlackSwitched { .. } => "meeting.slack.switched",
            Self::MeetingSlackLogSwitched { .. } => "meeting.slack.log_switched",
            Self::MeetingStarted { .. } => "meeting.started",
            Self::MeetingCaptureOnlyCleared { .. } => "meeting.capture_only_cleared",
            Self::MeetingEnded { .. } => "meeting.ended",
            Self::MeetingAutoRecordEnabled { .. } => "meeting.auto_record.enabled",
            Self::MeetingAutoRecordDeferred { .. } => "meeting.auto_record.deferred",
            Self::MeetingAutoRecordDeferCancelled { .. } => "meeting.auto_record.defer_cancelled",
            Self::MeetingAutoRecordConfirming { .. } => "meeting.auto_record.confirming",
            Self::MeetingAutoRecordConfirmWithdrawn { .. } => {
                "meeting.auto_record.confirm_withdrawn"
            }
            Self::MeetingAutoRecordConfirmIgnored { .. } => "meeting.auto_record.confirm_ignored",
            Self::MeetingAutoRecordStarted { .. } => "meeting.auto_record.started",
            Self::MeetingAutoRecordSkipped { .. } => "meeting.auto_record.skipped",
            Self::MeetingAutoStop { .. } => "meeting.auto_stop",
            Self::MeetingAutoStopSkipped { .. } => "meeting.auto_stop.skipped",
            Self::UiLoaded { .. } => "ui.loaded",
            Self::UiCommandFailed { .. } => "ui.command_failed",
            Self::UiError { .. } => "ui.error",
            Self::UiUnhandledRejection { .. } => "ui.unhandled_rejection",
            Self::UiInvalidEventName { .. } => "ui.invalid-event-name",
        }
    }

    pub(crate) fn into_line(self, at: String) -> Line {
        let level = self.level();
        let source = self.source();
        let event = self.event_name().to_string();
        let fields = self.into_fields();
        Line {
            v: LINE_VERSION,
            at,
            level,
            source,
            event,
            fields,
        }
    }

    fn into_fields(self) -> Map<String, Value> {
        let mut fields = Map::new();
        match self {
            Self::AppStarted {
                app_version,
                os,
                os_build,
                arch,
                autostart,
            } => {
                fields.insert("appVersion".into(), json!(sanitize_version(&app_version)));
                fields.insert("os".into(), json!(sanitize_os_description(&os)));
                let build = os_build.filter(|b| is_safe_os_build(b));
                fields.insert("osBuild".into(), json!(build));
                fields.insert(
                    "arch".into(),
                    json!(if is_safe_arch(arch) { arch } else { "other" }),
                );
                fields.insert("autostart".into(), json!(autostart));
            }
            Self::AppStartFailed {
                op,
                target,
                file,
                diagnostic,
            } => {
                fields.insert("op".into(), json!(op));
                fields.insert("target".into(), json!(target));
                if let Some(file) = file {
                    fields.insert("file".into(), json!(file));
                }
                insert_diagnostic(&mut fields, "kind", diagnostic);
            }
            Self::AppRestartedAfterUpdate { kind } => {
                fields.insert("kind".into(), json!(kind));
            }
            Self::AppExit { reason } => {
                if let Some(reason) = reason {
                    fields.insert("reason".into(), json!(reason));
                }
            }
            Self::AppSessionEnding {
                phase,
                kind,
                logoff,
                close_app,
                critical,
            } => {
                fields.insert("phase".into(), json!(phase));
                fields.insert("kind".into(), json!(kind));
                fields.insert("logoff".into(), json!(logoff));
                fields.insert("closeApp".into(), json!(close_app));
                fields.insert("critical".into(), json!(critical));
            }
            Self::AppPanic {
                thread,
                origin,
                file,
                line,
                col,
                mut active_work,
            } => {
                fields.insert("thread".into(), json!(thread));
                let safe_file = if origin == PanicOrigin::App {
                    file.as_deref().and_then(sanitize_app_source_file)
                } else {
                    None
                };
                let effective_origin = if origin == PanicOrigin::App && safe_file.is_none() {
                    PanicOrigin::External
                } else {
                    origin
                };
                fields.insert("origin".into(), json!(effective_origin));
                if let Some(file) = safe_file {
                    fields.insert("file".into(), json!(file));
                    if let Some(line) = line.filter(|&n| n > 0) {
                        fields.insert("line".into(), json!(line));
                    }
                    if let Some(col) = col.filter(|&n| n > 0) {
                        fields.insert("col".into(), json!(col));
                    }
                }
                active_work.sort();
                active_work.dedup();
                fields.insert("activeWork".into(), json!(active_work));
            }
            Self::AppPreviousExitMissing {
                prev_started_at,
                last_event,
                last_event_at,
                mut active_work,
                os_rebooted,
                had_panic,
                had_session_ending,
                version_changed,
            } => {
                if let Some(at) = prev_started_at.filter(|s| is_safe_rfc3339(s)) {
                    fields.insert("prevStartedAt".into(), json!(at));
                }
                if let Some(event) = last_event.filter(|e| is_known_event(e)) {
                    fields.insert("lastEvent".into(), json!(event));
                }
                if let Some(at) = last_event_at.filter(|s| is_safe_rfc3339(s)) {
                    fields.insert("lastEventAt".into(), json!(at));
                }
                active_work.sort();
                active_work.dedup();
                fields.insert("activeWork".into(), json!(active_work));
                if let Some(os_rebooted) = os_rebooted {
                    fields.insert("osRebooted".into(), json!(os_rebooted));
                }
                fields.insert("hadPanic".into(), json!(had_panic));
                fields.insert("hadSessionEnding".into(), json!(had_session_ending));
                if let Some(version_changed) = version_changed {
                    fields.insert("versionChanged".into(), json!(version_changed));
                }
            }
            Self::SettingsMigrationFailed { diagnostic } | Self::TraySaveFailed { diagnostic } => {
                insert_diagnostic(&mut fields, "kind", diagnostic);
            }
            Self::LogFileFull | Self::LogBundleSaving => {}
            Self::LogVerboseStarted { until_ms } => {
                fields.insert("until".into(), json!(until_ms.map(format_ms)));
            }
            Self::LogVerboseStopped => {
                fields.insert("until".into(), Value::Null);
            }
            Self::LogVerboseEnded { until_ms } => {
                fields.insert("until".into(), json!(format_ms(until_ms)));
            }
            Self::LogSubmitStart { bytes } => {
                fields.insert("bytes".into(), json!(bytes));
            }
            Self::LogSubmitDone { id, bytes } => {
                let id = if is_submission_id(&id) {
                    id
                } else {
                    "invalid".to_string()
                };
                fields.insert("id".into(), json!(id));
                fields.insert("bytes".into(), json!(bytes));
            }
            Self::LogSubmitFailed {
                kind,
                status,
                os_error,
            } => {
                fields.insert("op".into(), json!("submit"));
                fields.insert("kind".into(), json!(kind));
                if let Some(status) = status {
                    fields.insert("status".into(), json!(status));
                }
                if let Some(code) = os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::UpdateChecked { current, available } => {
                fields.insert("current".into(), json!(sanitize_version(&current)));
                fields.insert(
                    "available".into(),
                    json!(available.as_deref().map(sanitize_version)),
                );
            }
            Self::UpdateAutoDecision {
                install,
                reason,
                auto,
                downloaded,
                downloading,
                recording,
                ai_busy,
                window_known,
                window_visible,
                popup_open,
                version_skipped,
                version,
            } => {
                fields.insert("install".into(), json!(install));
                fields.insert("reason".into(), json!(reason));
                fields.insert("auto".into(), json!(auto));
                fields.insert("downloaded".into(), json!(downloaded));
                fields.insert("downloading".into(), json!(downloading));
                fields.insert("recording".into(), json!(recording));
                fields.insert("aiBusy".into(), json!(ai_busy));
                fields.insert("windowKnown".into(), json!(window_known));
                fields.insert("windowVisible".into(), json!(window_visible));
                fields.insert("popupOpen".into(), json!(popup_open));
                fields.insert("versionSkipped".into(), json!(version_skipped));
                fields.insert(
                    "version".into(),
                    json!(version.as_deref().map(sanitize_version)),
                );
            }
            Self::UpdateInstalling { auto, from, to } => {
                fields.insert("auto".into(), json!(auto));
                fields.insert("from".into(), json!(sanitize_version(&from)));
                fields.insert("to".into(), json!(sanitize_version(&to)));
            }
            Self::UpdateInstallPostponed { auto, reason } => {
                fields.insert("auto".into(), json!(auto));
                fields.insert("reason".into(), json!(reason));
            }
            Self::UpdateSelfChecked { version, refusal } => {
                fields.insert("version".into(), json!(sanitize_version(&version)));
                fields.insert("passed".into(), json!(refusal.is_none()));
                if let Some(cause) = refusal {
                    fields.insert("cause".into(), json!(cause));
                }
            }
            Self::UpdateCheckFailed {
                current,
                version,
                kind,
                cause,
                status,
                io_kind,
                os_error,
            } => {
                fields.insert("current".into(), json!(sanitize_version(&current)));
                if let Some(version) = version {
                    fields.insert("version".into(), json!(sanitize_version(&version)));
                }
                fields.insert("kind".into(), json!(kind));
                fields.insert("cause".into(), json!(cause));
                if let Some(status) = status {
                    fields.insert("status".into(), json!(status));
                }
                if let Some(io_kind) = io_kind {
                    fields.insert("ioKind".into(), json!(io_kind));
                }
                if let Some(code) = os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::UpdateDownloadFailed {
                current,
                version,
                auto,
                kind,
                cause,
                status,
                io_kind,
                os_error,
            }
            | Self::UpdateInstallFailed {
                current,
                version,
                auto,
                kind,
                cause,
                status,
                io_kind,
                os_error,
            } => {
                fields.insert("current".into(), json!(sanitize_version(&current)));
                if let Some(version) = version {
                    fields.insert("version".into(), json!(sanitize_version(&version)));
                }
                fields.insert("auto".into(), json!(auto));
                fields.insert("kind".into(), json!(kind));
                fields.insert("cause".into(), json!(cause));
                if let Some(status) = status {
                    fields.insert("status".into(), json!(status));
                }
                if let Some(io_kind) = io_kind {
                    fields.insert("ioKind".into(), json!(io_kind));
                }
                if let Some(code) = os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::RecordingDevicesFailed { diagnostic } => {
                insert_diagnostic(&mut fields, "kind", diagnostic);
            }
            Self::RecordingStarted {
                note_id,
                auto,
                mic_selected,
                system_audio,
                sources,
                transcription_provider,
                transcription_model,
                language,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("auto".into(), json!(auto));
                fields.insert("micSelected".into(), json!(mic_selected));
                fields.insert("systemAudio".into(), json!(system_audio));
                fields.insert("sources".into(), json!(sources));
                fields.insert(
                    "transcriptionProvider".into(),
                    json!(transcription_provider),
                );
                fields.insert(
                    "transcriptionModel".into(),
                    json!(logged_transcription_model(
                        transcription_provider,
                        transcription_model.as_str()
                    )),
                );
                fields.insert("language".into(), json!(safe_language(language)));
            }
            Self::RecordingStartFailed {
                note_id,
                auto,
                op,
                diagnostic,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("auto".into(), json!(auto));
                fields.insert("op".into(), json!(op));
                insert_diagnostic(&mut fields, "kind", diagnostic);
            }
            Self::RecordingPaused { note_id } | Self::RecordingResumed { note_id } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
            }
            Self::RecordingStopping {
                note_id,
                auto,
                elapsed_ms,
                reason,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("auto".into(), json!(auto));
                fields.insert("elapsedMs".into(), json!(elapsed_ms));
                fields.insert("reason".into(), json!(reason));
            }
            Self::RecordingStopped {
                note_id,
                finish_ms,
                transcribed,
                transcription_failed,
                transcription_retried,
                transcription_total_ms,
                transcription_max_ms,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("finishMs".into(), json!(finish_ms));
                fields.insert("transcribed".into(), json!(transcribed));
                fields.insert("transcriptionFailed".into(), json!(transcription_failed));
                fields.insert("transcriptionRetried".into(), json!(transcription_retried));
                fields.insert("transcriptionTotalMs".into(), json!(transcription_total_ms));
                fields.insert("transcriptionMaxMs".into(), json!(transcription_max_ms));
            }
            Self::RecordingStreamRebuilt {
                note_id,
                speaker,
                reason,
                ok,
                audio_error_kind,
                os_error,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("speaker".into(), json!(speaker.as_str()));
                fields.insert("reason".into(), json!(reason));
                fields.insert("ok".into(), json!(ok));
                if let Some(kind) = audio_error_kind {
                    fields.insert("audioErrorKind".into(), json!(kind));
                }
                if let Some(code) = os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::RecordingError { note_id, report } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("kind".into(), json!(report.kind));
                if let Some(speaker) = report.speaker {
                    fields.insert("speaker".into(), json!(speaker.as_str()));
                }
                if let Some(cause) = report.cause {
                    fields.insert("cause".into(), json!(cause));
                }
                if let Some(service) = report.service {
                    fields.insert("service".into(), json!(service));
                }
                if let Some(status) = report.status {
                    fields.insert("status".into(), json!(status));
                }
                if let Some(code) = report.sqlite_code {
                    fields.insert("sqliteCode".into(), json!(code));
                }
                if let Some(io_kind) = report.io_kind {
                    fields.insert("ioKind".into(), json!(io_kind));
                }
                if let Some(code) = report.os_error {
                    fields.insert("osError".into(), json!(code));
                }
                if let Some(op) = report.audio_op {
                    fields.insert("audioOp".into(), json!(op));
                }
                if let Some(kind) = report.audio_error_kind {
                    fields.insert("audioErrorKind".into(), json!(kind));
                }
            }
            Self::RecordingCheck {
                note_id,
                auto,
                action,
                meeting_detected,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("auto".into(), json!(auto));
                fields.insert("action".into(), json!(action));
                fields.insert("meetingDetected".into(), json!(meeting_detected));
            }
            Self::RecordingCheckAnswered { note_id, keep } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("keep".into(), json!(keep));
            }
            Self::TranscriptionStarted { note_id, bytes } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("bytes".into(), json!(bytes));
            }
            Self::TranscriptionFinished { note_id, ms, chars } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("ms".into(), json!(ms));
                fields.insert("chars".into(), json!(chars));
            }
            Self::TranscriptionRecovered {
                note_id,
                attempt,
                ms,
                bytes,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("attempt".into(), json!(attempt));
                fields.insert("ms".into(), json!(ms));
                fields.insert("bytes".into(), json!(bytes));
            }
            Self::TranscriptionFailed {
                note_id,
                ms,
                bytes,
                attempt,
                max_attempts,
                will_retry,
                diagnostic,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("ms".into(), json!(ms));
                fields.insert("bytes".into(), json!(bytes));
                fields.insert("attempt".into(), json!(attempt));
                fields.insert("maxAttempts".into(), json!(max_attempts));
                fields.insert("willRetry".into(), json!(will_retry));
                insert_diagnostic(&mut fields, "kind", diagnostic);
            }
            Self::TranscriptionResult {
                note_id,
                speaker,
                started_at,
                ended_at,
                chars,
                prompt_chars,
                dropped,
            } => {
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("speaker".into(), json!(speaker.as_str()));
                fields.insert("startedAt".into(), json!(started_at));
                fields.insert("endedAt".into(), json!(ended_at));
                fields.insert("chars".into(), json!(chars));
                fields.insert("promptChars".into(), json!(prompt_chars));
                fields.insert("dropped".into(), json!(dropped));
            }
            Self::AiStarted {
                kind,
                note_id,
                model,
            } => {
                fields.insert("kind".into(), json!(kind));
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("model".into(), json!(logged_claude_model(model.as_str())));
            }
            Self::AiFinished { kind, note_id, ms } | Self::AiCancelled { kind, note_id, ms } => {
                fields.insert("kind".into(), json!(kind));
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("ms".into(), json!(ms));
            }
            Self::AiFailed {
                kind,
                note_id,
                ms,
                diagnostic,
            } => {
                fields.insert("kind".into(), json!(kind));
                fields.insert("noteId".into(), json!(note_id.as_str()));
                fields.insert("ms".into(), json!(ms));
                insert_diagnostic(&mut fields, "errorKind", diagnostic);
            }
            Self::ModelsFetched {
                provider,
                ms,
                count,
            } => {
                fields.insert("provider".into(), json!(provider));
                fields.insert("ms".into(), json!(ms));
                fields.insert("count".into(), json!(count));
            }
            Self::ModelsFetchFailed {
                provider,
                ms,
                diagnostic,
            } => {
                fields.insert("provider".into(), json!(provider));
                fields.insert("ms".into(), json!(ms));
                insert_diagnostic(&mut fields, "kind", diagnostic);
            }
            Self::CompanionStarted { op } => {
                fields.insert("op".into(), json!(op));
            }
            Self::CompanionFinished { op, outcome } => {
                fields.insert("op".into(), json!(op));
                fields.insert("outcome".into(), json!(outcome));
            }
            Self::CompanionFailed { op, diagnostic } => {
                fields.insert("op".into(), json!(op));
                fields.insert("kind".into(), json!(diagnostic.kind));
                if let Some(status) = diagnostic.status {
                    fields.insert("status".into(), json!(status));
                }
                if let Some(code) = diagnostic.sqlite_code {
                    fields.insert("sqliteCode".into(), json!(code));
                }
                if let Some(code) = diagnostic.os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::IndexFileWriteFailed {
                op,
                source,
                diagnostic,
            } => {
                fields.insert("op".into(), json!(op));
                if let Some(source) = source {
                    fields.insert("source".into(), json!(source));
                }
                fields.insert("kind".into(), json!(diagnostic.kind));
                if let Some(code) = diagnostic.sqlite_code {
                    fields.insert("sqliteCode".into(), json!(code));
                }
            }
            Self::IndexOpenFailed { diagnostic } => {
                fields.insert("kind".into(), json!(diagnostic.kind));
                if let Some(code) = diagnostic.sqlite_code {
                    fields.insert("sqliteCode".into(), json!(code));
                }
                if let Some(code) = diagnostic.os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::BrowserReadStarted { profiles } => {
                fields.insert("profiles".into(), json!(profiles));
            }
            Self::BrowserReadFinished {
                history,
                bookmarks,
                missing,
                unopenable,
                writing,
                copy_failed,
                unsupported,
            } => {
                for (key, count) in [
                    ("history", history),
                    ("bookmarks", bookmarks),
                    ("missing", missing),
                    ("unopenable", unopenable),
                    ("writing", writing),
                    ("copyFailed", copy_failed),
                    ("unsupported", unsupported),
                ] {
                    fields.insert(key.into(), json!(count));
                }
            }
            Self::CompanionSuggested => {}
            Self::CompanionStopped { reason } => {
                fields.insert("reason".into(), json!(reason));
            }
            Self::CompanionWindowState {
                state,
                trigger,
                found_count,
            } => {
                fields.insert("state".into(), json!(state));
                fields.insert("trigger".into(), json!(trigger));
                fields.insert("foundCount".into(), json!(found_count));
            }
            Self::CompanionWindowFailed { kind, os_error } => {
                fields.insert("kind".into(), json!(kind));
                if let Some(code) = os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::CompanionWindowProtection { status, os_error } => {
                fields.insert("status".into(), json!(status));
                if let Some(code) = os_error {
                    fields.insert("osError".into(), json!(code));
                }
            }
            Self::MeetingHostRegisterFailed { op, kind } => {
                fields.insert("op".into(), json!(op));
                fields.insert("kind".into(), json!(kind));
            }
            Self::MeetingHostCleanupRemoved { versions } => {
                let safe: Vec<String> = versions
                    .into_iter()
                    .filter(|v| is_safe_version(v))
                    .collect();
                fields.insert("versions".into(), json!(safe));
            }
            Self::MeetingHostCleanupDeferred { versions } => {
                let safe: Vec<DeferredHostEntry> = versions
                    .into_iter()
                    .filter(|item| is_safe_version(&item.version))
                    .collect();
                fields.insert("versions".into(), json!(safe));
            }
            Self::MeetingHostCleanupFailed { version, op, kind } => {
                if let Some(version) = version.filter(|v| is_safe_version(v)) {
                    fields.insert("version".into(), json!(version));
                }
                if let Some(op) = op {
                    fields.insert("op".into(), json!(op));
                }
                fields.insert("kind".into(), json!(kind));
            }
            Self::MeetingCheck(payload) => return payload.fields,
            Self::MeetingSlackSwitched { mode, reason } => {
                fields.insert("mode".into(), json!(mode.name()));
                if let Some(reason) = reason {
                    fields.insert("reason".into(), json!(reason.name()));
                }
            }
            Self::MeetingSlackLogSwitched { location } => {
                fields.insert("location".into(), json!(location));
            }
            Self::MeetingStarted { app, capture_only } => {
                fields.insert("app".into(), json!(app));
                fields.insert("captureOnly".into(), json!(capture_only));
            }
            Self::MeetingCaptureOnlyCleared { app } | Self::MeetingEnded { app } => {
                fields.insert("app".into(), json!(app));
            }
            Self::MeetingAutoRecordEnabled {
                current_meeting,
                capture_only,
            } => {
                fields.insert("currentMeeting".into(), json!(current_meeting));
                fields.insert("captureOnly".into(), json!(capture_only));
            }
            Self::MeetingAutoRecordDeferred { app } => {
                fields.insert("app".into(), json!(app));
            }
            Self::MeetingAutoRecordDeferCancelled { app, reason } => {
                fields.insert("app".into(), json!(app));
                fields.insert("reason".into(), json!(reason));
            }
            Self::MeetingAutoRecordConfirming { app, request_id } => {
                fields.insert("app".into(), json!(app));
                fields.insert("requestId".into(), json!(request_id));
            }
            Self::MeetingAutoRecordConfirmWithdrawn { request_id, reason } => {
                fields.insert("requestId".into(), json!(request_id));
                fields.insert("reason".into(), json!(reason));
            }
            Self::MeetingAutoRecordConfirmIgnored { request_id, reason } => {
                fields.insert("requestId".into(), json!(request_id));
                fields.insert("reason".into(), json!(reason));
            }
            Self::MeetingAutoRecordStarted { app, note_id }
            | Self::MeetingAutoStop { app, note_id } => {
                fields.insert("app".into(), json!(app));
                fields.insert("noteId".into(), json!(note_id.as_str()));
            }
            Self::MeetingAutoRecordSkipped {
                app,
                reason,
                diagnostic,
            } => {
                fields.insert("app".into(), json!(app));
                fields.insert("reason".into(), json!(reason));
                if let Some(diag) = diagnostic {
                    insert_diagnostic(&mut fields, "errorKind", diag);
                }
            }
            Self::MeetingAutoStopSkipped {
                app,
                reason,
                recording,
            } => {
                fields.insert("app".into(), json!(app));
                fields.insert("reason".into(), json!(reason));
                if let Some(recording) = recording {
                    fields.insert("recording".into(), json!(recording));
                }
            }
            Self::UiLoaded { view } => {
                fields.insert("view".into(), json!(view));
            }
            Self::UiCommandFailed { command, kind } => {
                fields.insert("command".into(), json!(command));
                fields.insert("kind".into(), json!(kind));
            }
            Self::UiError {
                view,
                kind,
                file,
                line,
            } => {
                fields.insert("view".into(), json!(view));
                fields.insert("kind".into(), json!(kind));
                if let Some(file) = file.filter(|name| is_safe_bundle_asset(name)) {
                    fields.insert("file".into(), json!(file));
                    if let Some(line) = line.filter(|&n| n > 0) {
                        fields.insert("line".into(), json!(line));
                    }
                }
            }
            Self::UiUnhandledRejection { view, kind } => {
                fields.insert("view".into(), json!(view));
                fields.insert("kind".into(), json!(kind));
            }
            Self::UiInvalidEventName { .. } => {}
        }
        fields
    }
}

fn insert_diagnostic(fields: &mut Map<String, Value>, kind_key: &str, diag: ErrorDiagnostic) {
    fields.insert(kind_key.into(), json!(diag.kind));
    if let Some(service) = diag.service {
        fields.insert("service".into(), json!(service));
    }
    if let Some(status) = diag.status {
        fields.insert("status".into(), json!(status));
    }
    if let Some(code) = diag.sqlite_code {
        fields.insert("sqliteCode".into(), json!(code));
    }
    if let Some(io_kind) = diag.io_kind {
        fields.insert("ioKind".into(), json!(io_kind));
    }
    if let Some(code) = diag.os_error {
        fields.insert("osError".into(), json!(code));
    }
    if let Some(op) = diag.audio_op {
        fields.insert("audioOp".into(), json!(op));
    }
    if let Some(kind) = diag.audio_error_kind {
        fields.insert("audioErrorKind".into(), json!(kind));
    }
}

// =============================================================================
// ZIP 出力時の検証（新形式 v:2）と旧形式（版なし）からの安全欄抽出
// =============================================================================

/// ZIP 出力時の新形式の 1 行。欄の順序（v・at・level・source・event・fields）を保つ。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BundleLineV2 {
    pub v: u8,
    pub at: String,
    pub level: Level,
    pub source: Source,
    pub event: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
}

/// ZIP 出力時の旧形式（版なし）の 1 行。確認できたメタデータと安全な欄だけを残す。
#[derive(Debug, Serialize)]
pub(crate) struct LegacyBundleLine {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<Level>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    pub event: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
}

/// 新形式（`v: 2`）の行を検証する。値の上限（1,024）は再適用しない。
/// 未知のイベント・不正な版・不正な時刻は `None` を返して除く。
pub(crate) fn validate_v2_line(line: BundleLineV2) -> Option<BundleLineV2> {
    if line.v != LINE_VERSION || !is_safe_rfc3339(&line.at) {
        return None;
    }
    if !is_known_event(&line.event) {
        return None;
    }
    let fields = validate_event_fields(&line.event, &line.fields, false);
    Some(BundleLineV2 {
        v: line.v,
        at: line.at,
        level: line.level,
        source: line.source,
        event: line.event,
        fields,
    })
}

/// 旧形式（版なし）の行から、既知イベントの確認できる欄だけを取り出す。
/// 未知イベント・読めない行・不正なメタデータ・自由記述の理由や題は除く。
pub(crate) fn extract_legacy_line(value: Value) -> Option<LegacyBundleLine> {
    let Value::Object(map) = value else {
        return None;
    };
    if map.contains_key("v") {
        return None;
    }
    let event = map.get("event")?.as_str()?;
    if !is_known_event(event) {
        return None;
    }
    let at = match map.get("at") {
        None => None,
        Some(Value::String(s)) if is_safe_rfc3339(s) => Some(s.clone()),
        Some(_) => return None,
    };
    let level = match map.get("level") {
        None => None,
        Some(v) => Some(serde_json::from_value::<Level>(v.clone()).ok()?),
    };
    let source = match map.get("source") {
        None => None,
        Some(v) => Some(serde_json::from_value::<Source>(v.clone()).ok()?),
    };
    let raw_fields = match map.get("fields") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(Value::Null) => Map::new(),
        Some(_) => return None,
    };
    let fields = validate_event_fields(event, &raw_fields, true);
    Some(LegacyBundleLine {
        at,
        level,
        source,
        event: event.to_string(),
        fields,
    })
}

pub(crate) fn is_known_event(event: &str) -> bool {
    matches!(
        event,
        "app.started"
            | "app.start_failed"
            | "app.restarted_after_update"
            | "app.exit"
            | "app.session_ending"
            | "app.panic"
            | "app.previous_exit_missing"
            | "settings.migration_failed"
            | "settings.tray_save_failed"
            | "log.file.full"
            | "log.verbose.started"
            | "log.verbose.stopped"
            | "log.verbose.ended"
            | "log.bundle.saving"
            | "log.submit.start"
            | "log.submit.done"
            | "log.submit.failed"
            | "update.checked"
            | "update.self_checked"
            | "update.auto_decision"
            | "update.installing"
            | "update.install_postponed"
            | "update.check_failed"
            | "update.download_failed"
            | "update.install_failed"
            | "recording.devices_failed"
            | "recording.started"
            | "recording.start_failed"
            | "recording.paused"
            | "recording.resumed"
            | "recording.stopping"
            | "recording.stopped"
            | "recording.stream_rebuilt"
            | "recording.error"
            | "recording.check"
            | "recording.check.answered"
            | "transcription.started"
            | "transcription.finished"
            | "transcription.recovered"
            | "transcription.failed"
            | "transcription.result"
            | "ai.started"
            | "ai.finished"
            | "ai.cancelled"
            | "ai.failed"
            | "models.fetched"
            | "models.failed"
            | "companion.started"
            | "companion.finished"
            | "companion.failed"
            | "companion.index.write_failed"
            | "companion.index.open_failed"
            | "companion.browser.started"
            | "companion.browser.finished"
            | "companion.suggested"
            | "companion.stopped"
            | "companion.window.state"
            | "companion.window.failed"
            | "companion.window.protection"
            | "meeting_host.register_failed"
            | "meeting_host.cleanup_removed"
            | "meeting_host.cleanup_deferred"
            | "meeting_host.cleanup_failed"
            | "meeting.check"
            | "meeting.slack.switched"
            | "meeting.slack.log_switched"
            | "meeting.started"
            | "meeting.capture_only_cleared"
            | "meeting.ended"
            | "meeting.auto_record.enabled"
            | "meeting.auto_record.deferred"
            | "meeting.auto_record.defer_cancelled"
            | "meeting.auto_record.confirming"
            | "meeting.auto_record.confirm_withdrawn"
            | "meeting.auto_record.confirm_ignored"
            | "meeting.auto_record.started"
            | "meeting.auto_record.skipped"
            | "meeting.auto_stop"
            | "meeting.auto_stop.skipped"
            | "ui.loaded"
            | "ui.command_failed"
            | "ui.error"
            | "ui.unhandled_rejection"
            | "ui.invalid-event-name"
    )
}

fn validate_event_fields(
    event: &str,
    raw: &Map<String, Value>,
    legacy: bool,
) -> Map<String, Value> {
    let mut out = Map::new();
    match event {
        "app.started" => {
            copy_version(raw, &mut out, "appVersion", false);
            if let Some(os) = raw.get("os").and_then(Value::as_str) {
                out.insert("os".into(), Value::String(sanitize_os_description(os)));
            }
            copy_opt_os_build(raw, &mut out, "osBuild");
            if let Some(arch) = raw.get("arch").and_then(Value::as_str) {
                if is_safe_arch(arch) {
                    out.insert("arch".into(), Value::String(arch.to_string()));
                }
            }
            copy_bool(raw, &mut out, "autostart");
        }
        "app.start_failed" => {
            copy_typed::<StartupOp>(raw, &mut out, "op");
            copy_typed::<StartupTarget>(raw, &mut out, "target");
            copy_typed::<AppFixedFile>(raw, &mut out, "file");
            copy_diagnostic(raw, &mut out, "kind");
        }
        "app.restarted_after_update" => {
            if let Some(kind) = raw.get("kind").and_then(Value::as_str) {
                let normalized = match kind {
                    "manual" | "Manual" => Some(RestartKind::Manual),
                    "auto" | "Auto" => Some(RestartKind::Auto),
                    _ => None,
                };
                if let Some(kind) = normalized {
                    out.insert("kind".into(), json!(kind));
                }
            }
        }
        "app.exit" => {
            copy_typed::<ExitReason>(raw, &mut out, "reason");
        }
        "app.session_ending" => {
            copy_typed::<SessionEndPhase>(raw, &mut out, "phase");
            copy_typed::<SessionEndKind>(raw, &mut out, "kind");
            copy_bool(raw, &mut out, "logoff");
            copy_bool(raw, &mut out, "closeApp");
            copy_bool(raw, &mut out, "critical");
        }
        "app.panic" => {
            copy_typed::<PanicThreadKind>(raw, &mut out, "thread");
            let origin = raw
                .get("origin")
                .and_then(|v| serde_json::from_value::<PanicOrigin>(v.clone()).ok());
            let safe_file = raw
                .get("file")
                .and_then(Value::as_str)
                .and_then(sanitize_app_source_file);
            if let Some(origin) = origin {
                let effective = if origin == PanicOrigin::App && safe_file.is_none() {
                    PanicOrigin::External
                } else {
                    origin
                };
                out.insert("origin".into(), json!(effective));
                if effective == PanicOrigin::App {
                    if let Some(file) = safe_file {
                        out.insert("file".into(), Value::String(file));
                        if let Some(line) = raw
                            .get("line")
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|&n| n > 0)
                        {
                            out.insert("line".into(), json!(line));
                        }
                        if let Some(col) = raw
                            .get("col")
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|&n| n > 0)
                        {
                            out.insert("col".into(), json!(col));
                        }
                    }
                }
            }
            copy_active_work(raw, &mut out, "activeWork");
        }
        "app.previous_exit_missing" => {
            if let Some(at) = raw
                .get("prevStartedAt")
                .and_then(Value::as_str)
                .filter(|s| is_safe_rfc3339(s))
            {
                out.insert("prevStartedAt".into(), Value::String(at.to_string()));
            }
            if let Some(ev) = raw
                .get("lastEvent")
                .and_then(Value::as_str)
                .filter(|e| is_known_event(e))
            {
                out.insert("lastEvent".into(), Value::String(ev.to_string()));
            }
            if let Some(at) = raw
                .get("lastEventAt")
                .and_then(Value::as_str)
                .filter(|s| is_safe_rfc3339(s))
            {
                out.insert("lastEventAt".into(), Value::String(at.to_string()));
            }
            copy_active_work(raw, &mut out, "activeWork");
            copy_bool(raw, &mut out, "osRebooted");
            copy_bool(raw, &mut out, "hadPanic");
            copy_bool(raw, &mut out, "hadSessionEnding");
            copy_bool(raw, &mut out, "versionChanged");
        }
        "settings.migration_failed" | "settings.tray_save_failed" => {
            copy_diagnostic(raw, &mut out, "kind");
        }
        "log.file.full" | "log.bundle.saving" | "ui.invalid-event-name" => {}
        "log.verbose.started" | "log.verbose.stopped" | "log.verbose.ended" => {
            copy_opt_rfc3339(raw, &mut out, "until");
        }
        "log.submit.start" => {
            copy_u64(raw, &mut out, "bytes");
        }
        "log.submit.done" => {
            if let Some(id) = raw.get("id").and_then(Value::as_str) {
                if is_submission_id(id) || id == "invalid" {
                    out.insert("id".into(), Value::String(id.to_string()));
                }
            }
            copy_u64(raw, &mut out, "bytes");
        }
        "log.submit.failed" => {
            if raw.get("op").and_then(Value::as_str) == Some("submit") {
                out.insert("op".into(), Value::String("submit".into()));
            }
            copy_typed::<SubmitFailureKind>(raw, &mut out, "kind");
            copy_u16(raw, &mut out, "status");
            copy_i32(raw, &mut out, "osError");
        }
        "update.checked" => {
            copy_version(raw, &mut out, "current", false);
            copy_version(raw, &mut out, "available", true);
        }
        "update.self_checked" => {
            copy_version(raw, &mut out, "version", false);
            copy_bool(raw, &mut out, "passed");
            copy_typed::<UpdateFailureCause>(raw, &mut out, "cause");
        }
        "update.auto_decision" => {
            copy_bool(raw, &mut out, "install");
            copy_typed::<AutoDecisionReason>(raw, &mut out, "reason");
            copy_bool(raw, &mut out, "auto");
            copy_bool(raw, &mut out, "downloaded");
            copy_bool(raw, &mut out, "downloading");
            copy_bool(raw, &mut out, "recording");
            copy_bool(raw, &mut out, "aiBusy");
            copy_bool(raw, &mut out, "windowKnown");
            copy_opt_bool(raw, &mut out, "windowVisible");
            copy_bool(raw, &mut out, "popupOpen");
            copy_bool(raw, &mut out, "versionSkipped");
            copy_version(raw, &mut out, "version", true);
        }
        "update.installing" => {
            copy_bool(raw, &mut out, "auto");
            copy_version(raw, &mut out, "from", false);
            copy_version(raw, &mut out, "to", false);
        }
        "update.install_postponed" => {
            copy_bool(raw, &mut out, "auto");
            if let Some(reason) = raw.get("reason").and_then(Value::as_str) {
                let mapped = match reason {
                    "recording" => Some(UpdatePostponeReason::Recording),
                    "aiBusy" => Some(UpdatePostponeReason::AiBusy),
                    "録音を停止してから更新してください" if legacy => {
                        Some(UpdatePostponeReason::Recording)
                    }
                    "AI が議事録や回答を作成しています。終わってから更新してください" if legacy => {
                        Some(UpdatePostponeReason::AiBusy)
                    }
                    _ => None,
                };
                if let Some(reason) = mapped {
                    out.insert("reason".into(), json!(reason));
                }
            }
        }
        "update.check_failed" | "update.download_failed" | "update.install_failed" => {
            copy_version(raw, &mut out, "current", false);
            copy_version(raw, &mut out, "version", false);
            if event != "update.check_failed" {
                copy_bool(raw, &mut out, "auto");
            }
            copy_typed::<UpdateFailureKind>(raw, &mut out, "kind");
            copy_typed::<UpdateFailureCause>(raw, &mut out, "cause");
            copy_u16(raw, &mut out, "status");
            copy_typed::<IoErrorKind>(raw, &mut out, "ioKind");
            copy_i32(raw, &mut out, "osError");
        }
        "recording.devices_failed" => {
            copy_diagnostic(raw, &mut out, "kind");
        }
        "recording.started" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_opt_typed::<MeetingApp>(raw, &mut out, "auto");
            copy_bool(raw, &mut out, "micSelected");
            copy_bool(raw, &mut out, "systemAudio");
            if let Some(items) = raw.get("sources").and_then(Value::as_array) {
                let sources: Vec<Value> = items
                    .iter()
                    .filter_map(|v| serde_json::from_value::<Speaker>(v.clone()).ok())
                    .map(|s| json!(s))
                    .collect();
                out.insert("sources".into(), Value::Array(sources));
            }
            copy_typed::<TranscriptionProvider>(raw, &mut out, "transcriptionProvider");
            let provider = out
                .get("transcriptionProvider")
                .and_then(|v| serde_json::from_value::<TranscriptionProvider>(v.clone()).ok())
                .unwrap_or(TranscriptionProvider::OpenAi);
            if let Some(model) = raw.get("transcriptionModel").and_then(Value::as_str) {
                let name = if legacy {
                    SafeModelName::transcription(None, provider, model)
                } else {
                    SafeModelName::from_log(logged_transcription_model(provider, model))
                };
                out.insert("transcriptionModel".into(), json!(name.as_str()));
            }
            if let Some(lang) = raw.get("language").and_then(Value::as_str) {
                out.insert("language".into(), Value::String(safe_language(lang).into()));
            }
        }
        "recording.start_failed" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_opt_typed::<MeetingApp>(raw, &mut out, "auto");
            copy_typed::<RecordingStartOp>(raw, &mut out, "op");
            copy_diagnostic(raw, &mut out, "kind");
        }
        "recording.paused" | "recording.resumed" => {
            copy_note_id(raw, &mut out, "noteId");
        }
        "recording.stopping" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_opt_typed::<MeetingApp>(raw, &mut out, "auto");
            copy_i64(raw, &mut out, "elapsedMs");
            copy_typed::<StopReasonKind>(raw, &mut out, "reason");
        }
        "recording.stopped" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_i64(raw, &mut out, "finishMs");
            copy_i64(raw, &mut out, "transcribed");
            copy_i64(raw, &mut out, "transcriptionFailed");
            copy_i64(raw, &mut out, "transcriptionRetried");
            copy_i64(raw, &mut out, "transcriptionTotalMs");
            copy_i64(raw, &mut out, "transcriptionMaxMs");
        }
        "recording.stream_rebuilt" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_speaker_str(raw, &mut out, "speaker");
            copy_typed::<StreamRebuildReason>(raw, &mut out, "reason");
            copy_bool(raw, &mut out, "ok");
            copy_typed::<AudioErrorKind>(raw, &mut out, "audioErrorKind");
            copy_i32(raw, &mut out, "osError");
        }
        "recording.error" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_typed::<RecordingErrorKind>(raw, &mut out, "kind");
            copy_speaker_str(raw, &mut out, "speaker");
            copy_typed::<ErrorKind>(raw, &mut out, "cause");
            copy_typed::<ServiceName>(raw, &mut out, "service");
            copy_u16(raw, &mut out, "status");
            copy_i32(raw, &mut out, "sqliteCode");
            copy_typed::<IoErrorKind>(raw, &mut out, "ioKind");
            copy_i32(raw, &mut out, "osError");
            copy_typed::<AudioOp>(raw, &mut out, "audioOp");
            copy_typed::<AudioErrorKind>(raw, &mut out, "audioErrorKind");
        }
        "recording.check" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_opt_typed::<MeetingApp>(raw, &mut out, "auto");
            if let Some(action) = raw.get("action").and_then(Value::as_str) {
                let mapped = match action {
                    "askMeetingGone" | "Ask(MeetingGone)" => {
                        Some(RecordingCheckAction::AskMeetingGone)
                    }
                    "askSilence" | "Ask(Silence)" => Some(RecordingCheckAction::AskSilence),
                    "stopMeetingGone" | "Stop(MeetingGone)" => {
                        Some(RecordingCheckAction::StopMeetingGone)
                    }
                    "stopSilence" | "Stop(Silence)" => Some(RecordingCheckAction::StopSilence),
                    "withdraw" | "Withdraw" => Some(RecordingCheckAction::Withdraw),
                    _ => None,
                };
                if let Some(action) = mapped {
                    out.insert("action".into(), json!(action));
                }
            }
            copy_bool(raw, &mut out, "meetingDetected");
        }
        "recording.check.answered" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_bool(raw, &mut out, "keep");
        }
        "transcription.started" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_u64(raw, &mut out, "bytes");
        }
        "transcription.finished" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_i64(raw, &mut out, "ms");
            copy_u64(raw, &mut out, "chars");
        }
        "transcription.recovered" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_u32(raw, &mut out, "attempt");
            copy_i64(raw, &mut out, "ms");
            copy_u64(raw, &mut out, "bytes");
        }
        "transcription.failed" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_i64(raw, &mut out, "ms");
            copy_u64(raw, &mut out, "bytes");
            copy_u32(raw, &mut out, "attempt");
            copy_u32(raw, &mut out, "maxAttempts");
            copy_bool(raw, &mut out, "willRetry");
            copy_diagnostic(raw, &mut out, "kind");
        }
        "transcription.result" => {
            copy_note_id(raw, &mut out, "noteId");
            copy_speaker_str(raw, &mut out, "speaker");
            copy_i64(raw, &mut out, "startedAt");
            copy_i64(raw, &mut out, "endedAt");
            copy_u64(raw, &mut out, "chars");
            copy_u64(raw, &mut out, "promptChars");
            copy_opt_typed::<TranscriptDrop>(raw, &mut out, "dropped");
        }
        "ai.started" => {
            copy_typed::<AiTaskKind>(raw, &mut out, "kind");
            copy_note_id(raw, &mut out, "noteId");
            if let Some(model) = raw.get("model").and_then(Value::as_str) {
                let name = if legacy {
                    SafeModelName::claude(None, model)
                } else {
                    SafeModelName::from_log(logged_claude_model(model))
                };
                out.insert("model".into(), json!(name.as_str()));
            }
        }
        "ai.finished" | "ai.cancelled" => {
            copy_typed::<AiTaskKind>(raw, &mut out, "kind");
            copy_note_id(raw, &mut out, "noteId");
            copy_i64(raw, &mut out, "ms");
        }
        "ai.failed" => {
            copy_typed::<AiTaskKind>(raw, &mut out, "kind");
            copy_note_id(raw, &mut out, "noteId");
            copy_i64(raw, &mut out, "ms");
            copy_diagnostic(raw, &mut out, "errorKind");
        }
        "models.fetched" => {
            copy_typed::<Provider>(raw, &mut out, "provider");
            copy_i64(raw, &mut out, "ms");
            copy_u64(raw, &mut out, "count");
        }
        "models.failed" => {
            copy_typed::<Provider>(raw, &mut out, "provider");
            copy_i64(raw, &mut out, "ms");
            copy_diagnostic(raw, &mut out, "kind");
        }
        "companion.started" | "companion.finished" | "companion.failed" => {
            copy_typed::<AiOperation>(raw, &mut out, "op");
            if event == "companion.finished" {
                copy_typed::<CompanionOutcome>(raw, &mut out, "outcome");
            }
            if event == "companion.failed" {
                copy_typed::<ErrorKind>(raw, &mut out, "kind");
                copy_u16(raw, &mut out, "status");
                copy_i32(raw, &mut out, "sqliteCode");
                copy_i32(raw, &mut out, "osError");
            }
        }
        "companion.browser.started" => {
            copy_u64(raw, &mut out, "profiles");
        }
        "companion.browser.finished" => {
            for key in [
                "history",
                "bookmarks",
                "missing",
                "unopenable",
                "writing",
                "copyFailed",
                "unsupported",
            ] {
                copy_u64(raw, &mut out, key);
            }
        }
        "companion.index.write_failed" => {
            copy_typed::<IndexFileOp>(raw, &mut out, "op");
            copy_typed::<IndexSource>(raw, &mut out, "source");
            copy_typed::<ErrorKind>(raw, &mut out, "kind");
            copy_i32(raw, &mut out, "sqliteCode");
        }
        "companion.index.open_failed" => {
            copy_typed::<ErrorKind>(raw, &mut out, "kind");
            copy_i32(raw, &mut out, "sqliteCode");
            copy_i32(raw, &mut out, "osError");
        }
        "companion.stopped" => {
            copy_typed::<CompanionStopReason>(raw, &mut out, "reason");
        }
        "companion.window.state" => {
            copy_typed::<CompanionWindowStateKind>(raw, &mut out, "state");
            copy_typed::<CompanionWindowTrigger>(raw, &mut out, "trigger");
            copy_u64(raw, &mut out, "foundCount");
        }
        "companion.window.failed" => {
            copy_typed::<CompanionWindowFailureKind>(raw, &mut out, "kind");
            copy_i32(raw, &mut out, "osError");
        }
        "companion.window.protection" => {
            copy_typed::<ContentProtectionStatus>(raw, &mut out, "status");
            copy_i32(raw, &mut out, "osError");
        }
        "meeting_host.register_failed" => {
            copy_typed::<HostOp>(raw, &mut out, "op");
            copy_typed::<HostFailureKind>(raw, &mut out, "kind");
        }
        "meeting_host.cleanup_removed" => {
            if let Some(items) = raw.get("versions").and_then(Value::as_array) {
                let versions: Vec<Value> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|v| is_safe_version(v))
                    .map(|v| Value::String(v.to_string()))
                    .collect();
                out.insert("versions".into(), Value::Array(versions));
            }
        }
        "meeting_host.cleanup_deferred" => {
            if let Some(items) = raw.get("versions").and_then(Value::as_array) {
                let versions: Vec<Value> = items
                    .iter()
                    .filter_map(|item| {
                        let obj = item.as_object()?;
                        let version = obj.get("version")?.as_str()?;
                        if !is_safe_version(version) {
                            return None;
                        }
                        let kind =
                            serde_json::from_value::<HostFailureKind>(obj.get("kind")?.clone())
                                .ok()?;
                        Some(json!({ "version": version, "kind": kind }))
                    })
                    .collect();
                out.insert("versions".into(), Value::Array(versions));
            }
        }
        "meeting_host.cleanup_failed" => {
            copy_version(raw, &mut out, "version", false);
            copy_typed::<HostOp>(raw, &mut out, "op");
            copy_typed::<HostFailureKind>(raw, &mut out, "kind");
        }
        "meeting.check" => {
            validate_meeting_check_fields(raw, &mut out, legacy);
        }
        "meeting.slack.switched" => {
            if let Some(mode) = raw
                .get("mode")
                .and_then(Value::as_str)
                .and_then(SlackMode::parse)
            {
                out.insert("mode".into(), Value::String(mode.name().into()));
            }
            if let Some(reason) = raw
                .get("reason")
                .and_then(Value::as_str)
                .and_then(SlackFallbackReason::parse)
            {
                out.insert("reason".into(), Value::String(reason.name().into()));
            }
        }
        "meeting.slack.log_switched" => {
            copy_typed::<SlackLogLocation>(raw, &mut out, "location");
        }
        "meeting.started" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
            copy_bool(raw, &mut out, "captureOnly");
        }
        "meeting.capture_only_cleared" | "meeting.ended" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
        }
        "meeting.auto_record.enabled" => {
            copy_opt_typed::<MeetingApp>(raw, &mut out, "currentMeeting");
            copy_opt_bool(raw, &mut out, "captureOnly");
        }
        "meeting.auto_record.deferred" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
        }
        "meeting.auto_record.defer_cancelled" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
            copy_typed::<DeferCancelReason>(raw, &mut out, "reason");
        }
        "meeting.auto_record.confirming" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
            copy_u64(raw, &mut out, "requestId");
        }
        "meeting.auto_record.confirm_withdrawn" => {
            copy_u64(raw, &mut out, "requestId");
            copy_typed::<ConfirmWithdrawReason>(raw, &mut out, "reason");
        }
        "meeting.auto_record.confirm_ignored" => {
            copy_u64(raw, &mut out, "requestId");
            copy_typed::<ConfirmIgnoreReason>(raw, &mut out, "reason");
        }
        "meeting.auto_record.started" | "meeting.auto_stop" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
            copy_note_id(raw, &mut out, "noteId");
        }
        "meeting.auto_record.skipped" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
            copy_typed::<AutoRecordSkipReason>(raw, &mut out, "reason");
            copy_diagnostic(raw, &mut out, "errorKind");
        }
        "meeting.auto_stop.skipped" => {
            copy_typed::<MeetingApp>(raw, &mut out, "app");
            copy_typed::<AutoStopSkipReason>(raw, &mut out, "reason");
            copy_typed::<MeetingApp>(raw, &mut out, "recording");
        }
        "ui.loaded" => {
            copy_typed::<UiView>(raw, &mut out, "view");
        }
        "ui.command_failed" => {
            if let Some(cmd) = raw.get("command").and_then(Value::as_str) {
                if KNOWN_UI_COMMANDS.contains(&cmd) || cmd == "other" {
                    out.insert("command".into(), Value::String(cmd.to_string()));
                }
            }
            copy_typed::<UiCommandErrorKind>(raw, &mut out, "kind");
        }
        "ui.error" => {
            copy_typed::<UiView>(raw, &mut out, "view");
            copy_typed::<UiErrorKind>(raw, &mut out, "kind");
            if let Some(file) = raw
                .get("file")
                .and_then(Value::as_str)
                .filter(|name| is_safe_bundle_asset(name))
            {
                out.insert("file".into(), Value::String(file.to_string()));
                if let Some(line) = raw
                    .get("line")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
                {
                    out.insert("line".into(), json!(line));
                }
            }
        }
        "ui.unhandled_rejection" => {
            copy_typed::<UiView>(raw, &mut out, "view");
            copy_typed::<UiErrorKind>(raw, &mut out, "kind");
        }
        _ => {}
    }
    out
}

fn validate_meeting_check_fields(
    raw: &Map<String, Value>,
    out: &mut Map<String, Value>,
    legacy: bool,
) {
    if let Some(items) = raw.get("micInUse").and_then(Value::as_array) {
        let safe: Vec<Value> = items
            .iter()
            .filter_map(Value::as_str)
            .map(|name| {
                let normalized = if legacy {
                    safe_app_name(name)
                } else {
                    safe_recorded_app_name(name)
                };
                Value::String(normalized)
            })
            .collect();
        out.insert("micInUse".into(), Value::Array(safe));
    }
    if let Some(verdict) = raw.get("verdict").and_then(Value::as_str) {
        if let Some(parsed) = parse_verdict(verdict) {
            out.insert("verdict".into(), json!(parsed));
            if let Some(why) = raw.get("why").and_then(Value::as_str) {
                if why == parsed.describe() {
                    out.insert("why".into(), Value::String(why.to_string()));
                }
            }
        }
    }
    copy_opt_typed::<MeetingApp>(raw, out, "app");
    copy_typed::<PhaseName>(raw, out, "phase");
    copy_opt_typed::<MeetingApp>(raw, out, "phaseApp");
    copy_i64(raw, out, "confirmingMs");
    copy_bool(raw, out, "changed");
    match raw.get("micStore") {
        Some(Value::Null) => {
            out.insert("micStore".into(), Value::Null);
        }
        Some(Value::Object(store)) => {
            out.insert(
                "micStore".into(),
                Value::Object(validate_mic_store(store, legacy)),
            );
        }
        _ => {}
    }
    match raw.get("micConsent") {
        Some(Value::Null) => {
            out.insert("micConsent".into(), Value::Null);
        }
        Some(Value::Object(consent)) => {
            let mut safe = Map::new();
            for key in ["hkcu", "hkcuNonPackaged", "hklm", "hklmNonPackaged"] {
                copy_typed::<crate::mic_store::ConsentToken>(consent, &mut safe, key);
            }
            out.insert("micConsent".into(), Value::Object(safe));
        }
        _ => {}
    }
    match raw.get("captureSessions") {
        Some(Value::Null) => {
            out.insert("captureSessions".into(), Value::Null);
        }
        Some(Value::Object(capture)) => {
            out.insert(
                "captureSessions".into(),
                Value::Object(validate_capture_sessions(capture, legacy)),
            );
        }
        _ => {}
    }
    match raw.get("browser") {
        Some(Value::Null) => {
            out.insert("browser".into(), Value::Null);
        }
        Some(Value::Object(browser)) => {
            out.insert(
                "browser".into(),
                Value::Object(validate_browser_object(browser)),
            );
        }
        _ => {}
    }
    match raw.get("slack") {
        Some(Value::Null) => {
            out.insert("slack".into(), Value::Null);
        }
        Some(Value::Object(slack)) => {
            out.insert("slack".into(), Value::Object(validate_slack_object(slack)));
        }
        _ => {}
    }
}

fn validate_mic_store(raw: &Map<String, Value>, legacy: bool) -> Map<String, Value> {
    let mut out = Map::new();
    copy_bool(raw, &mut out, "opened");
    copy_u64(raw, &mut out, "total");
    copy_u64(raw, &mut out, "entryCount");
    if let Some(entries) = raw.get("entries").and_then(Value::as_array) {
        let safe: Vec<Value> = entries
            .iter()
            .filter_map(Value::as_object)
            .map(|row| Value::Object(validate_mic_entry(row, legacy)))
            .collect();
        out.insert("entries".into(), Value::Array(safe));
    }
    copy_u64(raw, &mut out, "changedTotal");
    if let Some(changed) = raw.get("changed").and_then(Value::as_array) {
        let safe: Vec<Value> = changed
            .iter()
            .filter_map(Value::as_object)
            .map(|row| Value::Object(validate_changed_mic(row, legacy)))
            .collect();
        out.insert("changed".into(), Value::Array(safe));
    }
    out
}

/// `location` を持つ `micStore` の記録行で、アプリ名を検証する。
/// 新形式（`v: 2`）では、インストール先（Program Files・Program Files (x86)・WindowsApps）の行だけ
/// ASCII 制約の単体名を許可し、それ以外の置き場所と旧形式は [`safe_app_name`] で絞る。
fn validate_located_app_name(name: &str, location: Option<&str>, legacy: bool) -> String {
    if !legacy
        && matches!(
            location,
            Some("ProgramFiles" | "ProgramFilesX86" | "WindowsApps")
        )
    {
        safe_recorded_app_name(name)
    } else {
        safe_app_name(name)
    }
}

fn validate_mic_entry(raw: &Map<String, Value>, legacy: bool) -> Map<String, Value> {
    let mut out = Map::new();
    let location = raw.get("location").and_then(Value::as_str);
    if let Some(name) = raw.get("name").and_then(Value::as_str) {
        out.insert(
            "name".into(),
            Value::String(validate_located_app_name(name, location, legacy)),
        );
    }
    copy_typed::<NameKind>(raw, &mut out, "nameKind");
    copy_typed::<LocationKind>(raw, &mut out, "location");
    copy_opt_typed::<MeetingApp>(raw, &mut out, "app");
    copy_bool(raw, &mut out, "browser");
    copy_bool(raw, &mut out, "inUse");
    copy_digits_str(raw, &mut out, "start", false);
    copy_digits_str(raw, &mut out, "stop", true);
    copy_i64(raw, &mut out, "sinceStartSec");
    copy_i64(raw, &mut out, "sinceStopSec");
    out
}

fn validate_changed_mic(raw: &Map<String, Value>, legacy: bool) -> Map<String, Value> {
    let mut out = Map::new();
    let location = raw.get("location").and_then(Value::as_str);
    if let Some(name) = raw.get("name").and_then(Value::as_str) {
        out.insert(
            "name".into(),
            Value::String(validate_located_app_name(name, location, legacy)),
        );
    }
    copy_typed::<LocationKind>(raw, &mut out, "location");
    copy_digits_str(raw, &mut out, "start", false);
    copy_digits_str(raw, &mut out, "stop", true);
    out
}

fn validate_capture_sessions(raw: &Map<String, Value>, legacy: bool) -> Map<String, Value> {
    let mut out = Map::new();
    copy_bool(raw, &mut out, "opened");
    if let Some(err) = raw.get("error").and_then(Value::as_str) {
        if matches!(err, "com" | "endpoints" | "other") {
            out.insert("error".into(), Value::String(err.to_string()));
        }
    }
    copy_u64(raw, &mut out, "total");
    copy_bool(raw, &mut out, "truncated");
    copy_bool(raw, &mut out, "incomplete");
    if let Some(sessions) = raw.get("sessions").and_then(Value::as_array) {
        let safe: Vec<Value> = sessions
            .iter()
            .filter_map(Value::as_object)
            .map(|row| {
                let mut entry = Map::new();
                if let Some(name) = row.get("name").and_then(Value::as_str) {
                    let normalized = if legacy {
                        safe_capture_name(name)
                    } else {
                        safe_recorded_capture_name(name)
                    };
                    entry.insert("name".into(), Value::String(normalized));
                }
                if let Some(state) = row.get("state").and_then(Value::as_str) {
                    if matches!(state, "active" | "inactive" | "expired" | "other") {
                        entry.insert("state".into(), Value::String(state.to_string()));
                    }
                }
                copy_u64(row, &mut entry, "count");
                Value::Object(entry)
            })
            .collect();
        out.insert("sessions".into(), Value::Array(safe));
    }
    out
}

fn validate_browser_object(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(processes) = raw.get("processes").and_then(Value::as_array) {
        let safe: Vec<Value> = processes
            .iter()
            .filter_map(Value::as_object)
            .map(|proc_map| {
                let mut proc_out = Map::new();
                if let Some(exe) = proc_map.get("exe").and_then(Value::as_str) {
                    proc_out.insert("exe".into(), Value::String(safe_browser_exe(exe).into()));
                }
                copy_u64(proc_map, &mut proc_out, "pid");
                if let Some(started) = proc_map.get("startedAt").and_then(Value::as_str) {
                    if is_safe_rfc3339(started) {
                        proc_out.insert("startedAt".into(), Value::String(started.to_string()));
                    }
                }
                copy_bool(proc_map, &mut proc_out, "ended");
                if let Some(version) = proc_map
                    .get("helloVersion")
                    .and_then(Value::as_str)
                    .filter(|v| is_safe_extension_version(v))
                {
                    proc_out.insert("helloVersion".into(), Value::String(version.to_string()));
                }
                if let Some(tabs) = proc_map.get("tabs").and_then(Value::as_array) {
                    let safe_tabs: Vec<Value> = tabs
                        .iter()
                        .filter_map(Value::as_object)
                        .map(|tab_map| {
                            let mut tab_out = Map::new();
                            copy_u64(tab_map, &mut tab_out, "tabId");
                            if let Some(frames) = tab_map.get("frames").and_then(Value::as_array) {
                                let safe_frames: Vec<Value> = frames
                                    .iter()
                                    .filter_map(Value::as_object)
                                    .map(|frame_map| {
                                        let mut frame_out = Map::new();
                                        copy_u64(frame_map, &mut frame_out, "frameId");
                                        if let Some(host) =
                                            frame_map.get("host").and_then(Value::as_str)
                                        {
                                            frame_out.insert(
                                                "host".into(),
                                                Value::String(safe_host(host).into()),
                                            );
                                        }
                                        copy_u64(frame_map, &mut frame_out, "micCount");
                                        copy_u64(frame_map, &mut frame_out, "connectionCount");
                                        copy_i64(frame_map, &mut frame_out, "notifiedAtMs");
                                        Value::Object(frame_out)
                                    })
                                    .collect();
                                tab_out.insert("frames".into(), Value::Array(safe_frames));
                            }
                            Value::Object(tab_out)
                        })
                        .collect();
                    proc_out.insert("tabs".into(), Value::Array(safe_tabs));
                }
                Value::Object(proc_out)
            })
            .collect();
        out.insert("processes".into(), Value::Array(safe));
    }
    out
}

fn validate_slack_object(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(mode) = raw
        .get("mode")
        .and_then(Value::as_str)
        .and_then(SlackMode::parse)
    {
        out.insert("mode".into(), Value::String(mode.name().into()));
    }
    match raw.get("reason") {
        Some(Value::Null) => {
            out.insert("reason".into(), Value::Null);
        }
        Some(Value::String(s)) => {
            if let Some(reason) = SlackFallbackReason::parse(s) {
                out.insert("reason".into(), Value::String(reason.name().into()));
            }
        }
        _ => {}
    }
    for key in ["lineKind", "room"] {
        match raw.get(key) {
            Some(Value::Null) => {
                out.insert(key.into(), Value::Null);
            }
            Some(Value::String(s)) => {
                if let Some(kind) = SlackLineKind::parse(s) {
                    out.insert(key.into(), Value::String(kind.name().into()));
                }
            }
            _ => {}
        }
    }
    match raw.get("lineAt") {
        Some(Value::Null) => {
            out.insert("lineAt".into(), Value::Null);
        }
        Some(Value::String(s)) if is_safe_slack_timestamp(s) => {
            out.insert("lineAt".into(), Value::String(s.clone()));
        }
        _ => {}
    }
    match raw.get("huddleState") {
        Some(Value::Null) => {
            out.insert("huddleState".into(), Value::Null);
        }
        Some(Value::String(s))
            if !s.is_empty()
                && s.len() <= 64
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
        {
            out.insert("huddleState".into(), Value::String(s.clone()));
        }
        _ => {}
    }
    copy_bool(raw, &mut out, "slackRunningBeforeJoin");
    out
}

fn is_safe_slack_timestamp(text: &str) -> bool {
    let bracket = text.len() == 24
        && text.starts_with('[')
        && text.ends_with(']')
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'[' | b']' | b'/' | b',' | b' ' | b':'));
    bracket || is_safe_rfc3339(text)
}

fn parse_verdict(raw: &str) -> Option<Verdict> {
    serde_json::from_value::<Verdict>(Value::String(raw.to_string())).ok()
}

fn copy_diagnostic(raw: &Map<String, Value>, out: &mut Map<String, Value>, kind_key: &str) {
    copy_typed::<ErrorKind>(raw, out, kind_key);
    copy_typed::<ServiceName>(raw, out, "service");
    copy_u16(raw, out, "status");
    copy_i32(raw, out, "sqliteCode");
    copy_typed::<IoErrorKind>(raw, out, "ioKind");
    copy_i32(raw, out, "osError");
    copy_typed::<AudioOp>(raw, out, "audioOp");
    copy_typed::<AudioErrorKind>(raw, out, "audioErrorKind");
}

fn copy_typed<T: for<'de> Deserialize<'de> + Serialize>(
    raw: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
) {
    if let Some(val) = raw.get(key) {
        if let Ok(parsed) = serde_json::from_value::<T>(val.clone()) {
            out.insert(key.into(), json!(parsed));
        }
    }
}

fn copy_opt_typed<T: for<'de> Deserialize<'de> + Serialize>(
    raw: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
) {
    match raw.get(key) {
        Some(Value::Null) => {
            out.insert(key.into(), Value::Null);
        }
        Some(val) => {
            if let Ok(parsed) = serde_json::from_value::<T>(val.clone()) {
                out.insert(key.into(), json!(parsed));
            }
        }
        None => {}
    }
}

fn copy_bool(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw.get(key).and_then(Value::as_bool) {
        out.insert(key.into(), Value::Bool(val));
    }
}

fn copy_opt_bool(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    match raw.get(key) {
        Some(Value::Null) => {
            out.insert(key.into(), Value::Null);
        }
        Some(Value::Bool(val)) => {
            out.insert(key.into(), Value::Bool(*val));
        }
        _ => {}
    }
}

fn copy_i64(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw.get(key).and_then(Value::as_i64) {
        out.insert(key.into(), json!(val));
    }
}

fn copy_u64(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw.get(key).and_then(Value::as_u64) {
        out.insert(key.into(), json!(val));
    }
}

fn copy_u16(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok())
    {
        out.insert(key.into(), json!(val));
    }
}

fn copy_u32(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        out.insert(key.into(), json!(val));
    }
}

fn copy_i32(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw
        .get(key)
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
    {
        out.insert(key.into(), json!(val));
    }
}

fn copy_version(
    raw: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
    allow_null: bool,
) {
    match raw.get(key) {
        Some(Value::Null) if allow_null => {
            out.insert(key.into(), Value::Null);
        }
        Some(Value::String(s)) if is_safe_version(s) || s == "unknown" => {
            out.insert(key.into(), Value::String(s.clone()));
        }
        _ => {}
    }
}

fn copy_opt_os_build(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    match raw.get(key) {
        Some(Value::Null) => {
            out.insert(key.into(), Value::Null);
        }
        Some(Value::String(s)) if is_safe_os_build(s) => {
            out.insert(key.into(), Value::String(s.clone()));
        }
        _ => {}
    }
}

fn copy_opt_rfc3339(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    match raw.get(key) {
        Some(Value::Null) => {
            out.insert(key.into(), Value::Null);
        }
        Some(Value::String(s)) if is_safe_rfc3339(s) => {
            out.insert(key.into(), Value::String(s.clone()));
        }
        _ => {}
    }
}

fn copy_note_id(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(val) = raw.get(key).and_then(Value::as_str) {
        if let Some(valid) = parse_safe_note_id(val) {
            out.insert(key.into(), Value::String(valid));
        }
    }
}

fn copy_speaker_str(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    copy_typed::<Speaker>(raw, out, key);
}

fn copy_active_work(raw: &Map<String, Value>, out: &mut Map<String, Value>, key: &str) {
    if let Some(items) = raw.get(key).and_then(Value::as_array) {
        let mut parsed: Vec<ActiveWorkKind> = items
            .iter()
            .filter_map(|v| serde_json::from_value::<ActiveWorkKind>(v.clone()).ok())
            .collect();
        parsed.sort();
        parsed.dedup();
        out.insert(
            key.into(),
            Value::Array(parsed.into_iter().map(|item| json!(item)).collect()),
        );
    }
}

fn copy_digits_str(
    raw: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
    allow_null: bool,
) {
    match raw.get(key) {
        Some(Value::Null) if allow_null => {
            out.insert(key.into(), Value::Null);
        }
        Some(Value::String(s))
            if !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()) =>
        {
            out.insert(key.into(), Value::String(s.clone()));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [LOG-048]
    #[test]
    fn slack_check_accepts_only_known_reasons() {
        for reason in [
            "notFound",
            "startUnavailable",
            "badTimestamp",
            "micWhileIdle",
            "unknown",
        ] {
            let input = json!({"reason": reason});
            let fields = validate_slack_object(input.as_object().unwrap());
            if reason == "unknown" {
                assert!(!fields.contains_key("reason"));
            } else {
                assert_eq!(fields["reason"], reason);
            }
        }
    }

    /// 古い版のホストの後始末は、版の番号と理由の種類だけをログに書く。版の形でない名前（パスなど）は書かない。
    // [MTG-189]
    #[test]
    fn host_cleanup_logs_only_versions_and_reasons() {
        let path = r"C:\Users\sample-user\browser-host\0.5.0";
        for (event, expected) in [
            (
                LogEvent::MeetingHostCleanupRemoved {
                    versions: vec!["0.5.0".into(), path.into()],
                },
                json!({"versions": ["0.5.0"]}),
            ),
            (
                LogEvent::MeetingHostCleanupDeferred {
                    versions: ["0.5.0", path]
                        .map(|version| DeferredHostEntry {
                            version: version.into(),
                            kind: HostFailureKind::Busy,
                        })
                        .into(),
                },
                json!({"versions": [{"version": "0.5.0", "kind": "busy"}]}),
            ),
            (
                LogEvent::MeetingHostCleanupFailed {
                    version: Some("0.5.0".into()),
                    op: None,
                    kind: HostFailureKind::IoError,
                },
                json!({"version": "0.5.0", "kind": "ioError"}),
            ),
            (
                LogEvent::MeetingHostCleanupFailed {
                    version: Some(path.into()),
                    op: None,
                    kind: HostFailureKind::IoError,
                },
                json!({"kind": "ioError"}),
            ),
        ] {
            assert_eq!(Value::Object(event.into_fields()), expected);
        }
    }

    // [LOG-012][LOG-079]
    #[test]
    fn companion_zip_fields_accept_only_fixed_values_and_numbers() {
        let raw = json!({
            "op": "select", "kind": "api", "status": 403,
            "title": "資料名", "location": "/home/example/資料.md", "utterance": "発言の本文",
            "sqliteCode": "応答の本文",
        });
        let fields = validate_event_fields("companion.failed", raw.as_object().unwrap(), false);
        assert_eq!(
            Value::Object(fields),
            json!({ "op": "select", "kind": "api", "status": 403 })
        );

        let raw = json!({ "op": "任意の値", "outcome": "found", "target": "探すもの" });
        let fields = validate_event_fields("companion.finished", raw.as_object().unwrap(), false);
        assert_eq!(Value::Object(fields), json!({ "outcome": "found" }));
    }

    // [LOG-081]
    #[test]
    fn sanitize_app_source_file_accepts_only_app_rust_sources() {
        assert_eq!(
            sanitize_app_source_file("src-tauri/src/ai.rs"),
            Some("src-tauri/src/ai.rs".into())
        );
        assert_eq!(
            sanitize_app_source_file(r"crates\core\src\debug_log.rs"),
            Some("crates/core/src/debug_log.rs".into())
        );
        assert_eq!(
            sanitize_app_source_file("crates/meeting-host/src/main.rs"),
            Some("crates/meeting-host/src/main.rs".into())
        );
        for rejected in [
            "",
            r"C:\Users\alice\.cargo\registry\src\tao\src\lib.rs",
            "/home/alice/.cargo/registry/src/tokio/src/lib.rs",
            "src-tauri/src/../Cargo.toml",
            "src-tauri/src//ai.rs",
            "src-tauri/src/ai.txt",
            "src-tauri/src/sk-secret.rs",
            "src-tauri/src/日本語.rs",
        ] {
            assert_eq!(sanitize_app_source_file(rejected), None, "{rejected}");
        }
    }

    // [LOG-081]
    #[test]
    fn panic_thread_kind_classifies_known_threads_only() {
        assert_eq!(PanicThreadKind::classify(None, true), PanicThreadKind::Main);
        assert_eq!(
            PanicThreadKind::classify(Some("main"), false),
            PanicThreadKind::Main
        );
        assert_eq!(
            PanicThreadKind::classify(Some("tokio-runtime-worker"), false),
            PanicThreadKind::TokioWorker
        );
        assert_eq!(
            PanicThreadKind::classify(Some("kiroscribe-meetings"), false),
            PanicThreadKind::Meetings
        );
        assert_eq!(
            PanicThreadKind::classify(Some("kiroscribe-audio-mic"), false),
            PanicThreadKind::Audio
        );
        assert_eq!(
            PanicThreadKind::classify(Some("kiroscribe-capture"), false),
            PanicThreadKind::Audio
        );
        assert_eq!(
            PanicThreadKind::classify(Some("cpal_wasapi_in"), false),
            PanicThreadKind::Audio
        );
        assert_eq!(
            PanicThreadKind::classify(Some("search-index"), false),
            PanicThreadKind::Indexer
        );
        assert_eq!(
            PanicThreadKind::classify(Some("user-secret-thread"), false),
            PanicThreadKind::Other
        );
        assert_eq!(
            PanicThreadKind::classify(None, false),
            PanicThreadKind::Other
        );
    }

    // [LOG-003][LOG-073][LOG-080][LOG-081][LOG-083]
    #[test]
    fn lifecycle_events_validate_strictly_for_zip_bundle() {
        let exit_ok = validate_event_fields(
            "app.exit",
            json!({ "reason": "trayQuit", "extra": "drop" })
                .as_object()
                .unwrap(),
            false,
        );
        assert_eq!(Value::Object(exit_ok), json!({ "reason": "trayQuit" }));

        let exit_unknown = validate_event_fields(
            "app.exit",
            json!({ "reason": "C:\\Users\\alice" }).as_object().unwrap(),
            false,
        );
        assert!(exit_unknown.is_empty());

        let session = validate_event_fields(
            "app.session_ending",
            json!({
                "phase": "ending",
                "kind": "logoff",
                "logoff": true,
                "closeApp": false,
                "critical": false,
                "reason": "drop-free-text"
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(session),
            json!({
                "phase": "ending",
                "kind": "logoff",
                "logoff": true,
                "closeApp": false,
                "critical": false
            })
        );

        let panic_tampered = validate_event_fields(
            "app.panic",
            json!({
                "origin": "app",
                "file": r"C:\Users\alice\.cargo\foo.rs",
                "line": 42,
                "col": 5,
                "thread": "tokioWorker",
                "activeWork": ["enhance", "unknownWork", "recording", "enhance"],
                "message": "secret panic payload"
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(panic_tampered),
            json!({
                "origin": "external",
                "thread": "tokioWorker",
                "activeWork": ["recording", "enhance"]
            })
        );

        let panic_app = validate_event_fields(
            "app.panic",
            json!({
                "origin": "app",
                "file": r"src-tauri\src\ai.rs",
                "line": 204,
                "col": 9,
                "thread": "tokioWorker",
                "activeWork": ["enhance"]
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(panic_app),
            json!({
                "origin": "app",
                "file": "src-tauri/src/ai.rs",
                "line": 204,
                "col": 9,
                "thread": "tokioWorker",
                "activeWork": ["enhance"]
            })
        );

        let missing = validate_event_fields(
            "app.previous_exit_missing",
            json!({
                "prevStartedAt": "2026-12-10T07:43:00.000+09:00",
                "lastEvent": "ai.started",
                "lastEventAt": "not-a-timestamp",
                "activeWork": ["enhance", "bad"],
                "osRebooted": true,
                "hadPanic": false,
                "hadSessionEnding": false,
                "versionChanged": true,
                "secret": "drop"
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(missing),
            json!({
                "prevStartedAt": "2026-12-10T07:43:00.000+09:00",
                "lastEvent": "ai.started",
                "activeWork": ["enhance"],
                "osRebooted": true,
                "hadPanic": false,
                "hadSessionEnding": false,
                "versionChanged": true
            })
        );

        let same_version = validate_event_fields(
            "app.previous_exit_missing",
            json!({ "versionChanged": false }).as_object().unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(same_version),
            json!({ "versionChanged": false })
        );

        let version_not_bool = validate_event_fields(
            "app.previous_exit_missing",
            json!({ "versionChanged": "true" }).as_object().unwrap(),
            false,
        );
        assert_eq!(Value::Object(version_not_bool), json!({}));

        let missing_unknown_event = validate_event_fields(
            "app.previous_exit_missing",
            json!({ "lastEvent": "custom.unknown", "hadPanic": false })
                .as_object()
                .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(missing_unknown_event),
            json!({ "hadPanic": false })
        );
    }

    // [LOG-077][IDX-128]
    #[test]
    fn note_index_write_failure_adds_only_a_known_source() {
        let event = LogEvent::IndexFileWriteFailed {
            op: IndexFileOp::Upsert,
            source: Some(IndexSource::Note),
            diagnostic: ErrorDiagnostic {
                sqlite_code: Some(13),
                ..ErrorDiagnostic::new(ErrorKind::DiskFull)
            },
        };
        let key = event.event_name();
        let expected =
            json!({ "op": "upsert", "source": "note", "kind": "diskFull", "sqliteCode": 13 });
        let mut fields = event.into_fields();
        assert_eq!(fields, *expected.as_object().unwrap());
        assert_eq!(
            Value::Object(validate_event_fields(key, &fields, false)),
            expected
        );
        fields.insert("source".into(), json!("sample/file.txt"));
        assert_eq!(
            Value::Object(validate_event_fields(key, &fields, false)),
            json!({ "op": "upsert", "kind": "diskFull", "sqliteCode": 13 })
        );
    }

    // [LOG-086][IDX-130]
    #[test]
    fn index_open_failure_only_keeps_kind_and_numbers() {
        let event = LogEvent::IndexOpenFailed {
            diagnostic: ErrorDiagnostic {
                sqlite_code: Some(14),
                os_error: Some(5),
                ..ErrorDiagnostic::new(ErrorKind::CannotOpen)
            },
        };
        let key = event.event_name();
        assert_eq!(key, "companion.index.open_failed");
        assert!(is_known_event(key));
        assert_eq!(event.level(), Level::Error);
        let expected = json!({ "kind": "cannotOpen", "sqliteCode": 14, "osError": 5 });
        let mut fields = event.into_fields();
        assert_eq!(fields, *expected.as_object().unwrap());
        fields.insert("path".into(), json!("sample/search-index.db"));
        fields.insert("op".into(), json!("upsert"));
        fields.insert("source".into(), json!("note"));
        assert_eq!(
            Value::Object(validate_event_fields(key, &fields, false)),
            expected
        );
    }

    // [LOG-077][IDX-115]
    #[test]
    fn index_write_failure_only_keeps_operation_kind_and_sqlite_code() {
        for (op, name) in [
            (IndexFileOp::Upsert, "upsert"),
            (IndexFileOp::Remove, "remove"),
        ] {
            let event = LogEvent::IndexFileWriteFailed {
                op,
                source: None,
                diagnostic: ErrorDiagnostic {
                    sqlite_code: Some(13),
                    os_error: Some(5),
                    ..ErrorDiagnostic::new(ErrorKind::DiskFull)
                },
            };
            let key = event.event_name();
            assert_eq!(key, "companion.index.write_failed");
            assert!(is_known_event(key));
            let expected = json!({ "op": name, "kind": "diskFull", "sqliteCode": 13 });
            let mut fields = event.into_fields();
            assert_eq!(fields, *expected.as_object().unwrap());
            fields.insert("path".into(), json!("sample/file.txt"));
            fields.insert("body".into(), json!("資料の本文"));
            fields.insert("osError".into(), json!(5));
            fields.insert("status".into(), json!(500));
            assert_eq!(
                Value::Object(validate_event_fields(key, &fields, false)),
                expected
            );
        }
    }

    /// 相棒のウィンドウのログは状態・きっかけ・件数・失敗分類・保護結果だけを通し、
    /// 資料名・パス・発言・探した言葉を含めない。
    // [LOG-008][LOG-075][LOG-076][LOG-079][CMP-053]
    #[test]
    fn companion_window_log_events_validate_strictly_and_drop_content() {
        assert_eq!(UiView::from_raw(Some("companion")), UiView::Companion);
        assert!(is_known_event("companion.window.state"));
        assert!(is_known_event("companion.window.failed"));
        assert!(is_known_event("companion.window.protection"));

        let state_event = LogEvent::CompanionWindowState {
            state: CompanionWindowStateKind::Expanded,
            trigger: CompanionWindowTrigger::Found,
            found_count: 2,
        };
        assert_eq!(state_event.level(), Level::Info);
        assert_eq!(state_event.event_name(), "companion.window.state");
        let state_fields = state_event.into_fields();
        let validated_state = validate_event_fields("companion.window.state", &state_fields, false);
        assert_eq!(
            Value::Object(validated_state),
            json!({ "state": "expanded", "trigger": "found", "foundCount": 2 })
        );

        // 資料名・パス・発言・探した言葉・未知の列挙値を混ぜても記録・ZIP 出力に通らない
        let polluted = validate_event_fields(
            "companion.window.state",
            json!({
                "state": "pill",
                "trigger": "found",
                "foundCount": 1,
                "title": "経費精算マニュアル_2026.docx",
                "location": "D:\\共有資料\\経理\\経費精算マニュアル_2026.docx",
                "utterance": "経費精算の手順を教えてください",
                "target": "経費精算の手順"
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(polluted),
            json!({ "state": "pill", "trigger": "found", "foundCount": 1 })
        );

        let invalid_enum = validate_event_fields(
            "companion.window.state",
            json!({ "state": "unknown", "trigger": "secret", "foundCount": -1 })
                .as_object()
                .unwrap(),
            false,
        );
        assert_eq!(Value::Object(invalid_enum), json!({}));

        let failed_event = LogEvent::CompanionWindowFailed {
            kind: CompanionWindowFailureKind::Io,
            os_error: Some(5),
        };
        assert_eq!(failed_event.level(), Level::Error);
        let validated_failed = validate_event_fields(
            "companion.window.failed",
            &failed_event.into_fields(),
            false,
        );
        assert_eq!(
            Value::Object(validated_failed),
            json!({ "kind": "io", "osError": 5 })
        );

        let prot_applied = LogEvent::CompanionWindowProtection {
            status: ContentProtectionStatus::Applied,
            os_error: None,
        };
        assert_eq!(prot_applied.level(), Level::Info);
        let prot_failed = LogEvent::CompanionWindowProtection {
            status: ContentProtectionStatus::Failed,
            os_error: Some(87),
        };
        assert_eq!(prot_failed.level(), Level::Error);
        let validated_prot = validate_event_fields(
            "companion.window.protection",
            &prot_failed.into_fields(),
            false,
        );
        assert_eq!(
            Value::Object(validated_prot),
            json!({ "status": "failed", "osError": 87 })
        );
    }

    /// 文字起こしの再試行・回復・停止時統計のログは定義済み欄だけを検証して通し、
    /// 本文・エラー文・API キー断片を含めない。
    // [LOG-007][LOG-009][LOG-056]
    #[test]
    fn transcription_retry_and_recovery_log_events_validate_strictly() {
        let note_id = SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111");
        assert!(is_known_event("transcription.failed"));
        assert!(is_known_event("transcription.recovered"));
        assert!(is_known_event("recording.stopped"));

        let failed = LogEvent::TranscriptionFailed {
            note_id: note_id.clone(),
            ms: 120,
            bytes: 8000,
            attempt: 1,
            max_attempts: 4,
            will_retry: true,
            diagnostic: ErrorDiagnostic {
                service: Some(ServiceName::Openai),
                status: Some(503),
                ..ErrorDiagnostic::new(ErrorKind::Api)
            },
        };
        assert_eq!(failed.level(), Level::Error);
        assert_eq!(failed.event_name(), "transcription.failed");
        let failed_fields = failed.into_fields();
        let validated_failed = validate_event_fields("transcription.failed", &failed_fields, false);
        assert_eq!(
            Value::Object(validated_failed),
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "ms": 120,
                "bytes": 8000,
                "attempt": 1,
                "maxAttempts": 4,
                "willRetry": true,
                "kind": "api",
                "service": "openai",
                "status": 503
            })
        );

        let recovered = LogEvent::TranscriptionRecovered {
            note_id: note_id.clone(),
            attempt: 2,
            ms: 200,
            bytes: 8000,
        };
        assert_eq!(recovered.level(), Level::Info);
        assert_eq!(recovered.event_name(), "transcription.recovered");
        let recovered_fields = recovered.into_fields();
        let validated_recovered =
            validate_event_fields("transcription.recovered", &recovered_fields, false);
        assert_eq!(
            Value::Object(validated_recovered),
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "attempt": 2,
                "ms": 200,
                "bytes": 8000
            })
        );

        let stopped = LogEvent::RecordingStopped {
            note_id,
            finish_ms: 150,
            transcribed: 10,
            transcription_failed: 0,
            transcription_retried: 1,
            transcription_total_ms: 2400,
            transcription_max_ms: 500,
        };
        assert_eq!(stopped.level(), Level::Info);
        let validated_stopped =
            validate_event_fields("recording.stopped", &stopped.into_fields(), false);
        assert_eq!(
            Value::Object(validated_stopped),
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "finishMs": 150,
                "transcribed": 10,
                "transcriptionFailed": 0,
                "transcriptionRetried": 1,
                "transcriptionTotalMs": 2400,
                "transcriptionMaxMs": 500
            })
        );

        // 許可外の欄や不正な型の値は取り除かれる
        let polluted_failed = validate_event_fields(
            "transcription.failed",
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "ms": 120,
                "bytes": 8000,
                "attempt": -1,
                "maxAttempts": "four",
                "willRetry": "yes",
                "kind": "api",
                "reason": "sk-secret-key C:\\Users\\taro\\audio.wav",
                "text": "会議の本文"
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(polluted_failed),
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "ms": 120,
                "bytes": 8000,
                "kind": "api"
            })
        );

        let polluted_recovered = validate_event_fields(
            "transcription.recovered",
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "attempt": 2,
                "ms": 300,
                "bytes": 8000,
                "text": "会議の本文",
                "prompt": "前回の続き"
            })
            .as_object()
            .unwrap(),
            false,
        );
        assert_eq!(
            Value::Object(polluted_recovered),
            json!({
                "noteId": "11111111-1111-4111-8111-111111111111",
                "attempt": 2,
                "ms": 300,
                "bytes": 8000
            })
        );
    }

    /// 置き場所を検証していない単体名を MeetingCheckFields に渡しても other になる。
    // [LOG-025]
    #[test]
    fn unverified_bare_app_name_becomes_other_in_meeting_check() {
        let fields = MeetingCheckFields {
            mic_in_use: vec![
                SafeAppName::from_raw("secret-tool.exe"),
                SafeAppName::from_raw("discord.exe"),
                SafeAppName::from_raw(r"C:\Program Files\SampleVendor\SampleApp.exe"),
                SafeAppName::from_raw(r"C:\Users\sample\Apps\private.exe"),
            ],
            verdict: Verdict::NoMeetingApp,
            app: None,
            phase: PhaseName::Idle,
            phase_app: None,
            confirming_ms: None,
            store: None,
            now_ms: None,
            changed_mics: &[],
            changed_total: 0,
            consent: None,
            capture: None,
            browser: None,
            slack: None,
            changed: true,
        };
        let raw = fields.to_raw_value();
        assert_eq!(
            raw["micInUse"],
            json!(["other", "discord.exe", "sampleapp.exe", "other"])
        );
    }

    /// すべての `LogEvent` 種別の代表値と主要な列挙値が ZIP に残ることを確かめる。
    /// 新しい `LogEvent` 種別を追加したとき、網羅 match でコンパイルエラーになり追加漏れを防げる。
    // [LOG-059][LOG-073]
    #[test]
    fn every_log_event_variant_round_trips_through_v2_validation() {
        use std::io::{BufRead, BufReader, Cursor};

        use crate::browser_signals::{
            BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView,
        };
        use crate::debug_bundle::{build_bundle, BundleInput, Environment, LOG_DIR};
        use crate::error::{
            AudioErrorKind, AudioOp, ErrorDiagnostic, ErrorKind, IoErrorKind, ServiceName,
        };
        use crate::meeting_record::MeetingRecorder;
        use crate::meetings::Phase;
        use crate::mic_store::{
            capture_report, capture_unavailable, CaptureSample, ChangedMic, ConsentToken,
            LocationKind, MicChanges, MicConsent, MicEntry, MicStore,
        };
        use crate::slack_log::{SlackFallbackReason, SlackMode};
        use crate::transcribe::TranscriptDrop;

        let note_id = SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111");
        let diag = ErrorDiagnostic {
            kind: ErrorKind::Audio,
            service: Some(ServiceName::Openai),
            status: Some(503),
            sqlite_code: Some(5),
            io_kind: Some(IoErrorKind::PermissionDenied),
            os_error: Some(5),
            audio_op: Some(AudioOp::OpenMic),
            audio_error_kind: Some(AudioErrorKind::DeviceNotAvailable),
        };
        let store = MicStore {
            opened: true,
            entries: vec![
                MicEntry {
                    id: r"C:\Program Files\Sample\SampleApp.exe".into(),
                    last_start: 100,
                    last_stop: Some(200),
                },
                MicEntry {
                    id: "Vendor.Meet_8wekyb3d8bbwe".into(),
                    last_start: 100,
                    last_stop: None,
                },
            ],
        };
        let changed_mics = vec![ChangedMic {
            name: "sampleapp.exe".into(),
            location: LocationKind::ProgramFiles,
            start: "100".into(),
            stop: Some("200".into()),
        }];
        let consent = MicConsent {
            hkcu: ConsentToken::Allow,
            hkcu_non_packaged: ConsentToken::Deny,
            hklm: ConsentToken::Absent,
            hklm_non_packaged: ConsentToken::Unreadable,
        };
        let capture = capture_report(
            &[
                CaptureSample {
                    process: r"C:\Users\sample\AppData\Local\Discord\Discord.exe".into(),
                    pid: Some(10),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Program Files\Sample\SampleApp.exe".into(),
                    pid: Some(11),
                    state: 0,
                },
                CaptureSample {
                    process: "".into(),
                    pid: Some(0),
                    state: 2,
                },
                CaptureSample {
                    process: "".into(),
                    pid: None,
                    state: 99,
                },
            ],
            true,
            true,
        );
        let browser = BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: "zen.exe".into(),
                pid: 42,
                started_at: "2026-12-16T09:00:00.000Z".into(),
                ended: false,
                hello_version: Some("0.5.1".into()),
                tabs: vec![BrowserTabSnap {
                    tab_id: 1,
                    frames: vec![BrowserFrameSnap {
                        frame_id: 0,
                        host: "meet.google.com".into(),
                        mic_count: 1,
                        connection_count: 1,
                        notified_at_ms: 1_700_000_000_000,
                    }],
                }],
            }],
        };
        let mut meeting_check = MeetingCheckFields {
            mic_in_use: vec![SafeAppName::from_raw("discord.exe")],
            verdict: Verdict::CaptureSession,
            app: Some(MeetingApp::Discord),
            phase: PhaseName::Active,
            phase_app: Some(MeetingApp::Discord),
            confirming_ms: Some(2_000),
            store: Some(&store),
            now_ms: Some(1_700_000_000_000),
            changed_mics: &changed_mics,
            changed_total: 1,
            consent: Some(&consent),
            capture: Some(&capture),
            browser: Some(&browser),
            slack: Some(SlackLogFields {
                mode: "log",
                reason: Some("notFound"),
                line_kind: Some("join"),
                line_at: Some("2026-12-16T09:00:00.000+09:00".into()),
                huddle_state: Some("STARTED".into()),
                room: Some("join"),
                slack_running_before_join: true,
            }),
            changed: true,
        };
        let recording_started =
            |transcription_provider, transcription_model| LogEvent::RecordingStarted {
                note_id: note_id.clone(),
                auto: Some(MeetingApp::GoogleMeet),
                mic_selected: true,
                system_audio: true,
                sources: vec![Speaker::Me, Speaker::Them],
                transcription_provider,
                transcription_model: SafeModelName::from_log(transcription_model),
                language: "ja",
            };

        let mut samples: Vec<LogEvent> = vec![
            LogEvent::AppStarted {
                app_version: "0.5.11".into(),
                os: "Windows 11".into(),
                os_build: Some("26100".into()),
                arch: "x86_64",
                autostart: false,
            },
            LogEvent::AppStartFailed {
                op: StartupOp::DbOpen,
                target: StartupTarget::Database,
                file: Some(AppFixedFile::KiroscribeDb),
                diagnostic: diag,
            },
            LogEvent::AppRestartedAfterUpdate {
                kind: RestartKind::Manual,
            },
            LogEvent::AppExit {
                reason: Some(ExitReason::TrayQuit),
            },
            LogEvent::AppSessionEnding {
                phase: SessionEndPhase::Ending,
                kind: SessionEndKind::Shutdown,
                logoff: false,
                close_app: false,
                critical: false,
            },
            LogEvent::AppPanic {
                thread: PanicThreadKind::Main,
                origin: PanicOrigin::App,
                file: Some("crates/core/src/debug_log.rs".into()),
                line: Some(10),
                col: Some(2),
                active_work: vec![ActiveWorkKind::Recording],
            },
            LogEvent::AppPreviousExitMissing {
                prev_started_at: Some("2026-12-16T09:00:00.000+09:00".into()),
                last_event: Some("ai.started".into()),
                last_event_at: Some("2026-12-16T09:10:00.000+09:00".into()),
                active_work: vec![ActiveWorkKind::Enhance],
                os_rebooted: Some(false),
                had_panic: true,
                had_session_ending: false,
                version_changed: Some(true),
            },
            LogEvent::SettingsMigrationFailed { diagnostic: diag },
            LogEvent::TraySaveFailed { diagnostic: diag },
            LogEvent::LogFileFull,
            LogEvent::LogVerboseStarted {
                until_ms: Some(1_700_000_000_000),
            },
            LogEvent::LogVerboseStopped,
            LogEvent::LogVerboseEnded {
                until_ms: 1_700_000_000_000,
            },
            LogEvent::LogBundleSaving,
            LogEvent::LogSubmitStart { bytes: 1024 },
            LogEvent::LogSubmitDone {
                id: "KS-20261216-ABCD".into(),
                bytes: 1024,
            },
            LogEvent::LogSubmitFailed {
                kind: SubmitFailureKind::Timeout,
                status: Some(504),
                os_error: Some(10060),
            },
            LogEvent::UpdateChecked {
                current: "0.5.11".into(),
                available: Some("0.5.12".into()),
            },
            LogEvent::UpdateAutoDecision {
                install: false,
                reason: AutoDecisionReason::Recording,
                auto: true,
                downloaded: true,
                downloading: false,
                recording: true,
                ai_busy: false,
                window_known: true,
                window_visible: Some(false),
                popup_open: false,
                version_skipped: false,
                version: Some("0.5.12".into()),
            },
            LogEvent::UpdateSelfChecked {
                version: "0.5.11".into(),
                refusal: Some(UpdateFailureCause::Envelope),
            },
            LogEvent::UpdateInstalling {
                auto: false,
                from: "0.5.11".into(),
                to: "0.5.12".into(),
            },
            LogEvent::UpdateInstallPostponed {
                auto: false,
                reason: UpdatePostponeReason::Recording,
            },
            LogEvent::UpdateCheckFailed {
                current: "0.5.11".into(),
                version: Some("0.5.12".into()),
                kind: UpdateFailureKind::Network,
                cause: UpdateFailureCause::Network,
                status: Some(503),
                io_kind: Some(IoErrorKind::TimedOut),
                os_error: Some(10060),
            },
            LogEvent::UpdateDownloadFailed {
                current: "0.5.11".into(),
                version: Some("0.5.12".into()),
                auto: false,
                kind: UpdateFailureKind::Signature,
                cause: UpdateFailureCause::Minisign,
                status: Some(404),
                io_kind: None,
                os_error: None,
            },
            LogEvent::UpdateInstallFailed {
                current: "0.5.11".into(),
                version: None,
                auto: true,
                kind: UpdateFailureKind::Other,
                cause: UpdateFailureCause::Io,
                status: None,
                io_kind: Some(IoErrorKind::PermissionDenied),
                os_error: Some(5),
            },
            LogEvent::RecordingDevicesFailed { diagnostic: diag },
            recording_started(TranscriptionProvider::OpenAi, DEFAULT_TRANSCRIPTION_MODEL),
            LogEvent::RecordingStartFailed {
                note_id: note_id.clone(),
                auto: Some(MeetingApp::Zoom),
                op: RecordingStartOp::StartSession,
                diagnostic: diag,
            },
            LogEvent::RecordingPaused {
                note_id: note_id.clone(),
            },
            LogEvent::RecordingResumed {
                note_id: note_id.clone(),
            },
            LogEvent::RecordingStopping {
                note_id: note_id.clone(),
                auto: Some(MeetingApp::Discord),
                elapsed_ms: 60_000,
                reason: StopReasonKind::UserMain,
            },
            LogEvent::RecordingStopped {
                note_id: note_id.clone(),
                finish_ms: 200,
                transcribed: 5,
                transcription_failed: 1,
                transcription_retried: 2,
                transcription_total_ms: 1_500,
                transcription_max_ms: 400,
            },
            LogEvent::RecordingStreamRebuilt {
                note_id: note_id.clone(),
                speaker: Speaker::Them,
                reason: StreamRebuildReason::StreamInvalidated,
                ok: true,
                audio_error_kind: Some(AudioErrorKind::StreamInvalidated),
                os_error: Some(5),
            },
            LogEvent::RecordingError {
                note_id: note_id.clone(),
                report: RecordingErrorReport::from_diagnostic(
                    RecordingErrorKind::TranscriptionFailed,
                    Some(Speaker::Me),
                    diag,
                ),
            },
            LogEvent::RecordingCheck {
                note_id: note_id.clone(),
                auto: Some(MeetingApp::SlackHuddle),
                action: RecordingCheckAction::AskSilence,
                meeting_detected: false,
            },
            LogEvent::RecordingCheckAnswered {
                note_id: note_id.clone(),
                keep: true,
            },
            LogEvent::TranscriptionStarted {
                note_id: note_id.clone(),
                bytes: 4096,
            },
            LogEvent::TranscriptionFinished {
                note_id: note_id.clone(),
                ms: 350,
                chars: 24,
            },
            LogEvent::TranscriptionRecovered {
                note_id: note_id.clone(),
                attempt: 2,
                ms: 420,
                bytes: 8000,
            },
            LogEvent::TranscriptionFailed {
                note_id: note_id.clone(),
                ms: 500,
                bytes: 8000,
                attempt: 1,
                max_attempts: 4,
                will_retry: true,
                diagnostic: diag,
            },
            LogEvent::TranscriptionResult {
                note_id: note_id.clone(),
                speaker: Speaker::Me,
                started_at: 1_000,
                ended_at: 3_000,
                chars: 12,
                prompt_chars: 30,
                dropped: Some(TranscriptDrop::RepeatedShort),
            },
            LogEvent::AiStarted {
                kind: AiTaskKind::Enhance,
                note_id: note_id.clone(),
                model: "claude-opus-5-5".into(),
            },
            LogEvent::AiFinished {
                kind: AiTaskKind::Chat,
                note_id: note_id.clone(),
                ms: 1_200,
            },
            LogEvent::AiCancelled {
                kind: AiTaskKind::Enhance,
                note_id: note_id.clone(),
                ms: 300,
            },
            LogEvent::AiFailed {
                kind: AiTaskKind::Chat,
                note_id: note_id.clone(),
                ms: 450,
                diagnostic: diag,
            },
            LogEvent::ModelsFetched {
                provider: Provider::Anthropic,
                ms: 900,
                count: 12,
            },
            LogEvent::ModelsFetchFailed {
                provider: Provider::Custom,
                ms: 15_000,
                diagnostic: diag,
            },
            LogEvent::CompanionStarted {
                op: AiOperation::Judge,
            },
            LogEvent::CompanionFinished {
                op: AiOperation::Select,
                outcome: CompanionOutcome::Found,
            },
            LogEvent::CompanionFailed {
                op: AiOperation::Judge,
                diagnostic: diag,
            },
            LogEvent::IndexFileWriteFailed {
                op: IndexFileOp::Upsert,
                source: None,
                diagnostic: ErrorDiagnostic {
                    sqlite_code: Some(5),
                    ..ErrorDiagnostic::new(ErrorKind::DatabaseBusy)
                },
            },
            LogEvent::IndexOpenFailed {
                diagnostic: ErrorDiagnostic {
                    sqlite_code: Some(5),
                    ..ErrorDiagnostic::new(ErrorKind::DatabaseBusy)
                },
            },
            LogEvent::BrowserReadStarted { profiles: 2 },
            LogEvent::BrowserReadFinished {
                history: 3,
                bookmarks: 1,
                missing: 1,
                unopenable: 0,
                writing: 0,
                copy_failed: 0,
                unsupported: 0,
            },
            LogEvent::CompanionSuggested,
            LogEvent::CompanionStopped {
                reason: CompanionStopReason::Limit,
            },
            LogEvent::CompanionWindowState {
                state: CompanionWindowStateKind::Expanded,
                trigger: CompanionWindowTrigger::Found,
                found_count: 2,
            },
            LogEvent::CompanionWindowFailed {
                kind: CompanionWindowFailureKind::Io,
                os_error: Some(5),
            },
            LogEvent::CompanionWindowProtection {
                status: ContentProtectionStatus::Applied,
                os_error: None,
            },
            LogEvent::MeetingHostRegisterFailed {
                op: HostOp::BuildManifest,
                kind: HostFailureKind::InvalidData,
            },
            LogEvent::MeetingHostCleanupRemoved {
                versions: vec!["0.5.10".into()],
            },
            LogEvent::MeetingHostCleanupDeferred {
                versions: vec![DeferredHostEntry {
                    version: "0.5.10".into(),
                    kind: HostFailureKind::Busy,
                }],
            },
            LogEvent::MeetingHostCleanupFailed {
                version: Some("0.5.9".into()),
                op: Some(HostOp::RemoveOldHost),
                kind: HostFailureKind::IoError,
            },
            LogEvent::MeetingCheck(meeting_check.prepare()),
            LogEvent::MeetingSlackSwitched {
                mode: SlackMode::Microphone,
                reason: Some(SlackFallbackReason::NotFound),
            },
            LogEvent::MeetingSlackLogSwitched {
                location: SlackLogLocation::Store,
            },
            LogEvent::MeetingStarted {
                app: MeetingApp::Discord,
                capture_only: true,
            },
            LogEvent::MeetingCaptureOnlyCleared {
                app: MeetingApp::Discord,
            },
            LogEvent::MeetingEnded {
                app: MeetingApp::Discord,
            },
            LogEvent::MeetingAutoRecordEnabled {
                current_meeting: Some(MeetingApp::Teams),
                capture_only: Some(false),
            },
            LogEvent::MeetingAutoRecordDeferred {
                app: MeetingApp::Zoom,
            },
            LogEvent::MeetingAutoRecordDeferCancelled {
                app: MeetingApp::Zoom,
                reason: DeferCancelReason::MeetingEnded,
            },
            LogEvent::MeetingAutoRecordConfirming {
                app: MeetingApp::Discord,
                request_id: 7,
            },
            LogEvent::MeetingAutoRecordConfirmWithdrawn {
                request_id: 7,
                reason: ConfirmWithdrawReason::Timeout,
            },
            LogEvent::MeetingAutoRecordConfirmIgnored {
                request_id: 7,
                reason: ConfirmIgnoreReason::StaleRequest,
            },
            LogEvent::MeetingAutoRecordStarted {
                app: MeetingApp::GoogleMeet,
                note_id: note_id.clone(),
            },
            LogEvent::MeetingAutoRecordSkipped {
                app: MeetingApp::Discord,
                reason: AutoRecordSkipReason::ConfirmSuppressed,
                diagnostic: Some(diag),
            },
            LogEvent::MeetingAutoStop {
                app: MeetingApp::GoogleMeet,
                note_id: note_id.clone(),
            },
            LogEvent::MeetingAutoStopSkipped {
                app: MeetingApp::Zoom,
                reason: AutoStopSkipReason::OtherMeeting,
                recording: Some(MeetingApp::GoogleMeet),
            },
            LogEvent::UiLoaded { view: UiView::Main },
            LogEvent::UiCommandFailed {
                command: "save_settings",
                kind: UiCommandErrorKind::Database,
            },
            LogEvent::UiError {
                view: UiView::Popup,
                kind: UiErrorKind::TypeError,
                file: Some("assets/index-abc123.js".into()),
                line: Some(42),
            },
            LogEvent::UiUnhandledRejection {
                view: UiView::Companion,
                kind: UiErrorKind::DomException,
            },
            LogEvent::UiInvalidEventName {
                level: Level::Error,
            },
        ];

        // 網羅性チェック: 新しい LogEvent 種別を足したときにここがコンパイルエラーになる
        let mut seen = std::collections::HashSet::new();
        for event in &samples {
            let tag: &'static str = match event {
                LogEvent::AppStarted { .. } => "AppStarted",
                LogEvent::AppStartFailed { .. } => "AppStartFailed",
                LogEvent::AppRestartedAfterUpdate { .. } => "AppRestartedAfterUpdate",
                LogEvent::AppExit { .. } => "AppExit",
                LogEvent::AppSessionEnding { .. } => "AppSessionEnding",
                LogEvent::AppPanic { .. } => "AppPanic",
                LogEvent::AppPreviousExitMissing { .. } => "AppPreviousExitMissing",
                LogEvent::SettingsMigrationFailed { .. } => "SettingsMigrationFailed",
                LogEvent::TraySaveFailed { .. } => "TraySaveFailed",
                LogEvent::LogFileFull => "LogFileFull",
                LogEvent::LogVerboseStarted { .. } => "LogVerboseStarted",
                LogEvent::LogVerboseStopped => "LogVerboseStopped",
                LogEvent::LogVerboseEnded { .. } => "LogVerboseEnded",
                LogEvent::LogBundleSaving => "LogBundleSaving",
                LogEvent::LogSubmitStart { .. } => "LogSubmitStart",
                LogEvent::LogSubmitDone { .. } => "LogSubmitDone",
                LogEvent::LogSubmitFailed { .. } => "LogSubmitFailed",
                LogEvent::UpdateChecked { .. } => "UpdateChecked",
                LogEvent::UpdateSelfChecked { .. } => "UpdateSelfChecked",
                LogEvent::UpdateAutoDecision { .. } => "UpdateAutoDecision",
                LogEvent::UpdateInstalling { .. } => "UpdateInstalling",
                LogEvent::UpdateInstallPostponed { .. } => "UpdateInstallPostponed",
                LogEvent::UpdateCheckFailed { .. } => "UpdateCheckFailed",
                LogEvent::UpdateDownloadFailed { .. } => "UpdateDownloadFailed",
                LogEvent::UpdateInstallFailed { .. } => "UpdateInstallFailed",
                LogEvent::RecordingDevicesFailed { .. } => "RecordingDevicesFailed",
                LogEvent::RecordingStarted { .. } => "RecordingStarted",
                LogEvent::RecordingStartFailed { .. } => "RecordingStartFailed",
                LogEvent::RecordingPaused { .. } => "RecordingPaused",
                LogEvent::RecordingResumed { .. } => "RecordingResumed",
                LogEvent::RecordingStopping { .. } => "RecordingStopping",
                LogEvent::RecordingStopped { .. } => "RecordingStopped",
                LogEvent::RecordingStreamRebuilt { .. } => "RecordingStreamRebuilt",
                LogEvent::RecordingError { .. } => "RecordingError",
                LogEvent::RecordingCheck { .. } => "RecordingCheck",
                LogEvent::RecordingCheckAnswered { .. } => "RecordingCheckAnswered",
                LogEvent::TranscriptionStarted { .. } => "TranscriptionStarted",
                LogEvent::TranscriptionFinished { .. } => "TranscriptionFinished",
                LogEvent::TranscriptionRecovered { .. } => "TranscriptionRecovered",
                LogEvent::TranscriptionFailed { .. } => "TranscriptionFailed",
                LogEvent::TranscriptionResult { .. } => "TranscriptionResult",
                LogEvent::AiStarted { .. } => "AiStarted",
                LogEvent::AiFinished { .. } => "AiFinished",
                LogEvent::AiCancelled { .. } => "AiCancelled",
                LogEvent::AiFailed { .. } => "AiFailed",
                LogEvent::ModelsFetched { .. } => "ModelsFetched",
                LogEvent::ModelsFetchFailed { .. } => "ModelsFetchFailed",
                LogEvent::CompanionStarted { .. } => "CompanionStarted",
                LogEvent::CompanionFinished { .. } => "CompanionFinished",
                LogEvent::CompanionFailed { .. } => "CompanionFailed",
                LogEvent::IndexFileWriteFailed { .. } => "IndexFileWriteFailed",
                LogEvent::IndexOpenFailed { .. } => "IndexOpenFailed",
                LogEvent::BrowserReadStarted { .. } => "BrowserReadStarted",
                LogEvent::BrowserReadFinished { .. } => "BrowserReadFinished",
                LogEvent::CompanionSuggested => "CompanionSuggested",
                LogEvent::CompanionStopped { .. } => "CompanionStopped",
                LogEvent::CompanionWindowState { .. } => "CompanionWindowState",
                LogEvent::CompanionWindowFailed { .. } => "CompanionWindowFailed",
                LogEvent::CompanionWindowProtection { .. } => "CompanionWindowProtection",
                LogEvent::MeetingHostRegisterFailed { .. } => "MeetingHostRegisterFailed",
                LogEvent::MeetingHostCleanupRemoved { .. } => "MeetingHostCleanupRemoved",
                LogEvent::MeetingHostCleanupDeferred { .. } => "MeetingHostCleanupDeferred",
                LogEvent::MeetingHostCleanupFailed { .. } => "MeetingHostCleanupFailed",
                LogEvent::MeetingCheck(_) => "MeetingCheck",
                LogEvent::MeetingSlackSwitched { .. } => "MeetingSlackSwitched",
                LogEvent::MeetingSlackLogSwitched { .. } => "MeetingSlackLogSwitched",
                LogEvent::MeetingStarted { .. } => "MeetingStarted",
                LogEvent::MeetingCaptureOnlyCleared { .. } => "MeetingCaptureOnlyCleared",
                LogEvent::MeetingEnded { .. } => "MeetingEnded",
                LogEvent::MeetingAutoRecordEnabled { .. } => "MeetingAutoRecordEnabled",
                LogEvent::MeetingAutoRecordDeferred { .. } => "MeetingAutoRecordDeferred",
                LogEvent::MeetingAutoRecordDeferCancelled { .. } => {
                    "MeetingAutoRecordDeferCancelled"
                }
                LogEvent::MeetingAutoRecordConfirming { .. } => "MeetingAutoRecordConfirming",
                LogEvent::MeetingAutoRecordConfirmWithdrawn { .. } => {
                    "MeetingAutoRecordConfirmWithdrawn"
                }
                LogEvent::MeetingAutoRecordConfirmIgnored { .. } => {
                    "MeetingAutoRecordConfirmIgnored"
                }
                LogEvent::MeetingAutoRecordStarted { .. } => "MeetingAutoRecordStarted",
                LogEvent::MeetingAutoRecordSkipped { .. } => "MeetingAutoRecordSkipped",
                LogEvent::MeetingAutoStop { .. } => "MeetingAutoStop",
                LogEvent::MeetingAutoStopSkipped { .. } => "MeetingAutoStopSkipped",
                LogEvent::UiLoaded { .. } => "UiLoaded",
                LogEvent::UiCommandFailed { .. } => "UiCommandFailed",
                LogEvent::UiError { .. } => "UiError",
                LogEvent::UiUnhandledRejection { .. } => "UiUnhandledRejection",
                LogEvent::UiInvalidEventName { .. } => "UiInvalidEventName",
            };
            assert!(seen.insert(tag), "重複した種別: {tag}");
        }

        // `Phase` に値を足すと、この `match` が網羅でなくなり、テストのコンパイルが失敗する。
        let next_phase = |phase: &Phase| match *phase {
            Phase::Idle => Some(Phase::Confirming(MeetingApp::Discord)),
            Phase::Confirming(app) => Some(Phase::Active(app)),
            Phase::Active(app) => Some(Phase::Fading(app)),
            Phase::Fading(_) => None,
        };
        for phase in std::iter::successors(Some(Phase::Idle), next_phase) {
            meeting_check.phase = phase.name();
            meeting_check.phase_app = phase.app();
            let payload = meeting_check.prepare();
            assert_eq!(payload.fields()["phase"], json!(phase.name()));
            samples.push(LogEvent::MeetingCheck(payload));
        }

        for (id, name_kind, location) in [
            (
                r"C:\Program Files\WindowsApps\Sample\SampleMeet.exe",
                "exe",
                "WindowsApps",
            ),
            (
                r"C:\Program Files (x86)\Sample\SampleMeet.exe",
                "exe",
                "ProgramFilesX86",
            ),
            (
                r"C:\Program Files\Sample\SampleMeet.exe",
                "exe",
                "ProgramFiles",
            ),
            (
                r"C:\Users\sample\AppData\Local\Sample\SampleMeet.exe",
                "exe",
                "AppDataLocal",
            ),
            (
                r"C:\Users\sample\AppData\Roaming\Sample\SampleMeet.exe",
                "exe",
                "AppDataRoaming",
            ),
            (r"C:\Windows\Sample\SampleMeet.exe", "exe", "Windows"),
            (
                r"C:\Users\sample\Sample\SampleMeet.exe",
                "exe",
                "UserFolder",
            ),
            ("Sample.Meet_8wekyb3d8bbwe", "package", "package"),
            ("discord.exe", "exe", "unknown"),
            (r"D:\Sample\SampleMeet", "other", "other"),
        ] {
            let store = MicStore {
                opened: true,
                entries: vec![MicEntry {
                    id: id.into(),
                    last_start: 100,
                    last_stop: Some(0),
                }],
            };
            let mut changes = MicChanges::default();
            changes.observe(&MicStore {
                opened: true,
                entries: vec![],
            });
            changes.observe(&store);
            let (changed_total, changed_mics) = changes.changed_entries(&store);
            let payload = MeetingCheckFields {
                mic_in_use: vec![],
                store: Some(&store),
                changed_mics: &changed_mics,
                changed_total,
                slack: None,
                ..meeting_check
            }
            .prepare();
            let mic_store = &payload.fields()["micStore"];
            assert_eq!(mic_store["entries"][0]["nameKind"], name_kind, "{id}");
            assert_eq!(mic_store["entries"][0]["location"], location, "{id}");
            assert_eq!(mic_store["changed"][0]["location"], location, "{id}");
            samples.push(LogEvent::MeetingCheck(payload));
        }

        // captureSessions.error の全値も確かめる。
        for err_code in ["com", "endpoints", "other"] {
            let unavailable = capture_unavailable(err_code);
            let payload = MeetingCheckFields {
                mic_in_use: vec![],
                verdict: Verdict::NoMicUse,
                app: None,
                phase: PhaseName::Idle,
                phase_app: None,
                confirming_ms: None,
                store: None,
                now_ms: None,
                changed_mics: &[],
                changed_total: 0,
                consent: None,
                capture: Some(&unavailable),
                browser: None,
                slack: None,
                changed: false,
            }
            .prepare();
            samples.push(LogEvent::MeetingCheck(payload));
        }
        for reason in [
            AutoRecordSkipReason::ConfirmTimedOut,
            AutoRecordSkipReason::NoApiKey,
            AutoRecordSkipReason::NoOpenAiKey,
            AutoRecordSkipReason::InvalidTranscriptionSettings,
        ] {
            samples.push(LogEvent::MeetingAutoRecordSkipped {
                app: MeetingApp::Discord,
                reason,
                diagnostic: None,
            });
        }
        samples.push(recording_started(
            TranscriptionProvider::OpenRouter,
            DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL,
        ));
        samples.push(recording_started(
            TranscriptionProvider::Custom,
            "sample-model",
        ));

        let at = "2026-12-16T09:30:00.000+09:00";
        let expected: Vec<Line> = samples
            .into_iter()
            .map(|event| event.into_line(at.into()))
            .collect();
        let mut raw_log = Vec::new();
        for line in &expected {
            serde_json::to_writer(&mut raw_log, line).unwrap();
            raw_log.push(b'\n');
        }
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("sample.log");
        std::fs::write(&log_file, raw_log).unwrap();
        let (zip_bytes, _) = build_bundle(&BundleInput {
            log_files: &[log_file],
            environment: &Environment {
                app_version: "0.5.11".into(),
                os: "test".into(),
                os_build: None,
                arch: "x86_64".into(),
                created_at: at.into(),
                verbose_until: None,
                settings: None,
            },
            meeting_record: &MeetingRecorder::default().export("0.5.11", None),
        })
        .unwrap();

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let bundled_log = archive.by_name(&format!("{LOG_DIR}/sample.log")).unwrap();
        let bundled: Vec<Line> = BufReader::new(bundled_log)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(bundled.len(), expected.len(), "ZIP のログ行数が変わった");
        for (out, raw) in bundled.iter().zip(&expected) {
            assert_eq!(out, raw, "{} のログ行が ZIP で変わった", raw.event);
        }
    }
    fn saved_names(provider: crate::secrets::Provider, ids: &[&str]) -> ModelList {
        ModelList {
            provider,
            base_url: None,
            models: ids
                .iter()
                .map(|id| crate::model_list::ModelEntry {
                    id: id.to_string(),
                    ..Default::default()
                })
                .collect(),
        }
    }

    // [LOG-014][LOG-061]
    #[test]
    fn only_public_names_from_the_saved_list_are_logged() {
        use crate::secrets::Provider;

        let claude = saved_names(
            Provider::Anthropic,
            &["claude-opus-9-9", "corp/secret-model", "ft:claude-x:acme"],
        );
        let name = |value| {
            SafeModelName::claude(Some(&claude), value)
                .as_str()
                .to_string()
        };
        assert_eq!(name("claude-opus-9-9"), "claude-opus-9-9");
        assert_eq!(name("claude-typed-by-hand"), "other");
        assert_eq!(name("corp/secret-model"), "other");
        assert_eq!(name("ft:claude-x:acme"), "other");
        assert_eq!(name(" claude-opus-5-6 "), "claude-opus-5-6");
        assert_eq!(
            SafeModelName::claude(None, "claude-sonnet-5-6").as_str(),
            "claude-sonnet-5-6"
        );
        assert_eq!(
            SafeModelName::claude(None, "claude-opus-9-9").as_str(),
            "other"
        );

        let openai = saved_names(Provider::OpenAi, &["gpt-transcribe-2", "ft:gpt-x:acme"]);
        let openrouter = saved_names(
            Provider::OpenRouter,
            &["vendor/stt-v2", "ft:vendor/model:acme"],
        );
        let custom = saved_names(Provider::Custom, &["corp-stt"]);
        for (list, provider, value, expected) in [
            (
                &openai,
                TranscriptionProvider::OpenAi,
                "gpt-transcribe-2",
                "gpt-transcribe-2",
            ),
            (
                &openai,
                TranscriptionProvider::OpenAi,
                "ft:gpt-x:acme",
                "other",
            ),
            (&openai, TranscriptionProvider::OpenAi, "gpt-typed", "other"),
            (
                &openrouter,
                TranscriptionProvider::OpenRouter,
                "vendor/stt-v2",
                "vendor/stt-v2",
            ),
            (
                &openrouter,
                TranscriptionProvider::OpenRouter,
                "vendor/typed",
                "other",
            ),
            (
                &openrouter,
                TranscriptionProvider::OpenRouter,
                "ft:vendor/model:acme",
                "other",
            ),
            (&custom, TranscriptionProvider::Custom, "corp-stt", "other"),
        ] {
            assert_eq!(
                SafeModelName::transcription(Some(list), provider, value).as_str(),
                expected,
                "{value}"
            );
        }
    }

    // [LOG-014]
    #[test]
    fn model_list_lines_keep_only_the_provider_result_count_time_and_error_kind() {
        let raw = json!({
            "provider": "custom", "ms": 12, "count": 3, "kind": "api", "status": 404,
            "url": "https://corp.example/v1", "models": ["corp-model"], "message": "secret"
        });
        let fields = |event| {
            Value::Object(validate_event_fields(
                event,
                raw.as_object().unwrap(),
                false,
            ))
        };
        assert_eq!(
            fields("models.fetched"),
            json!({ "provider": "custom", "ms": 12, "count": 3 })
        );
        assert_eq!(
            fields("models.failed"),
            json!({ "provider": "custom", "ms": 12, "kind": "api", "status": 404 })
        );
    }

    // [LOG-014][LOG-073]
    #[test]
    fn exported_lines_check_the_shape_of_model_names() {
        let model = |raw: &str, legacy: bool| {
            let fields = json!({ "model": raw });
            validate_event_fields("ai.started", fields.as_object().unwrap(), legacy)["model"]
                .clone()
        };
        assert_eq!(model("claude-opus-9-9", false), "claude-opus-9-9");
        assert_eq!(model("claude-opus-9-9", true), "other");
        assert_eq!(model("claude-opus-5-6", true), "claude-opus-5-6");
        for raw in [
            "sk-ant-secret",
            "corp-secret",
            "ft:claude-x:acme",
            "claude-社内",
        ] {
            assert_eq!(model(raw, false), "other", "{raw}");
        }

        for (provider, raw, expected) in [
            ("openrouter", "vendor/stt-v2", "vendor/stt-v2"),
            ("openrouter", "ft:vendor/model:acme", "other"),
            ("openai", "gpt-transcribe-2", "gpt-transcribe-2"),
            ("openai", "my-transcriber", "other"),
            ("openai", "gpt-acme corp", "other"),
        ] {
            let fields = json!({ "transcriptionProvider": provider, "transcriptionModel": raw });
            let line =
                validate_event_fields("recording.started", fields.as_object().unwrap(), false);
            assert_eq!(line["transcriptionModel"], expected, "{provider}: {raw}");
        }
    }

    // [LOG-020]
    #[test]
    fn a_refused_update_is_logged_with_its_kind_and_version_only() {
        for (cause, name) in [
            (UpdateFailureCause::Envelope, "envelope"),
            (UpdateFailureCause::Signature, "signature"),
            (UpdateFailureCause::Format, "format"),
            (UpdateFailureCause::Product, "product"),
            (UpdateFailureCause::Channel, "channel"),
            (UpdateFailureCause::Target, "target"),
            (UpdateFailureCause::VersionMismatch, "versionMismatch"),
            (UpdateFailureCause::NotNewer, "notNewer"),
            (UpdateFailureCause::Size, "size"),
            (UpdateFailureCause::Artifact, "artifact"),
            (UpdateFailureCause::ResponseTooLarge, "responseTooLarge"),
        ] {
            // 版は配信元の文字列なので、版の形でないものは残さない
            for (version, logged) in [("0.6.0", "0.6.0"), ("<script>alert(1)</script>", "unknown")]
            {
                let line = LogEvent::UpdateCheckFailed {
                    current: "0.5.18".into(),
                    version: Some(version.into()),
                    kind: UpdateFailureKind::Signature,
                    cause,
                    status: None,
                    io_kind: None,
                    os_error: None,
                }
                .into_line("2026-12-24T09:00:00.000+09:00".into());
                assert_eq!(
                    Value::Object(line.fields.clone()),
                    json!({
                        "current": "0.5.18",
                        "version": logged,
                        "kind": "signature",
                        "cause": name,
                    })
                );
                assert_eq!(
                    validate_event_fields("update.check_failed", &line.fields, false),
                    line.fields
                );
            }
        }
    }

    // [LOG-021][UPD-037]
    #[test]
    fn the_self_check_result_is_logged_with_the_version() {
        for (refusal, expected) in [
            (None, json!({ "version": "0.6.0", "passed": true })),
            (
                Some(UpdateFailureCause::Signature),
                json!({ "version": "0.6.0", "passed": false, "cause": "signature" }),
            ),
        ] {
            let line = LogEvent::UpdateSelfChecked {
                version: "0.6.0".into(),
                refusal,
            }
            .into_line("2026-12-24T09:00:00.000+09:00".into());
            assert_eq!(line.event, "update.self_checked");
            assert_eq!(Value::Object(line.fields.clone()), expected);
            assert!(is_known_event(&line.event));
            assert_eq!(
                validate_event_fields(&line.event, &line.fields, false),
                line.fields
            );
        }
    }

    /// 自動更新の判断は、理由と、判断に使った値をすべて書く。理由の名前は固定する。
    // [LOG-024]
    #[test]
    fn an_auto_update_decision_is_logged_with_its_reason_and_inputs() {
        for (reason, name) in [
            (AutoDecisionReason::AutoOff, "autoOff"),
            (AutoDecisionReason::NotDownloaded, "notDownloaded"),
            (AutoDecisionReason::Downloading, "downloading"),
            (
                AutoDecisionReason::WaitingAfterFailure,
                "waitingAfterFailure",
            ),
            (AutoDecisionReason::VersionSkipped, "versionSkipped"),
            (AutoDecisionReason::Recording, "recording"),
            (AutoDecisionReason::AiBusy, "aiBusy"),
            (AutoDecisionReason::WindowVisible, "windowVisible"),
            (AutoDecisionReason::WindowUnknown, "windowUnknown"),
            (AutoDecisionReason::PopupOpen, "popupOpen"),
            (AutoDecisionReason::Ready, "ready"),
        ] {
            let line = LogEvent::UpdateAutoDecision {
                install: false,
                reason,
                auto: true,
                downloaded: true,
                downloading: false,
                recording: true,
                ai_busy: false,
                window_known: true,
                window_visible: Some(false),
                popup_open: false,
                version_skipped: false,
                version: Some("0.6.0".into()),
            }
            .into_line("2026-12-24T09:00:00.000+09:00".into());
            assert_eq!(line.event, "update.auto_decision");
            assert_eq!(
                Value::Object(line.fields),
                json!({
                    "install": false,
                    "reason": name,
                    "auto": true,
                    "downloaded": true,
                    "downloading": false,
                    "recording": true,
                    "aiBusy": false,
                    "windowKnown": true,
                    "windowVisible": false,
                    "popupOpen": false,
                    "versionSkipped": false,
                    "version": "0.6.0",
                })
            );
        }
    }

    // [LOG-022]
    #[test]
    fn a_postponed_update_is_logged_with_a_fixed_reason() {
        for (reason, name) in [
            (UpdatePostponeReason::Recording, "recording"),
            (UpdatePostponeReason::AiBusy, "aiBusy"),
        ] {
            let line = LogEvent::UpdateInstallPostponed {
                auto: false,
                reason,
            }
            .into_line("2026-12-24T09:00:00.000+09:00".into());
            assert_eq!(line.event, "update.install_postponed");
            assert_eq!(
                Value::Object(line.fields),
                json!({ "auto": false, "reason": name })
            );
        }
    }

    /// 自動録音の保留の取り消し、確認の取り下げ、答えの破棄、見送りの理由は、固定の名前で書き、ZIP の検証でも残す。
    // [LOG-045][LOG-046][LOG-047]
    #[test]
    fn auto_record_reasons_have_fixed_names() {
        let app = MeetingApp::Discord;
        let mut cases: Vec<(LogEvent, &str, &str)> = Vec::new();
        for (reason, name) in [
            (DeferCancelReason::AutoRecordOff, "autoRecordOff"),
            (DeferCancelReason::AutoRecordEnabled, "autoRecordEnabled"),
            (DeferCancelReason::MeetingStarted, "meetingStarted"),
            (DeferCancelReason::MeetingEnded, "meetingEnded"),
            (
                DeferCancelReason::ManualRecordingStarted,
                "manualRecordingStarted",
            ),
            (DeferCancelReason::AppQuit, "appQuit"),
            (DeferCancelReason::AuthError, "authError"),
        ] {
            let event = LogEvent::MeetingAutoRecordDeferCancelled { app, reason };
            cases.push((event, "meeting.auto_record.defer_cancelled", name));
        }
        for (reason, name) in [
            (ConfirmWithdrawReason::AutoRecordOff, "autoRecordOff"),
            (
                ConfirmWithdrawReason::AutoRecordEnabled,
                "autoRecordEnabled",
            ),
            (ConfirmWithdrawReason::MeetingStarted, "meetingStarted"),
            (ConfirmWithdrawReason::MeetingEnded, "meetingEnded"),
            (
                ConfirmWithdrawReason::CaptureOnlyCleared,
                "captureOnlyCleared",
            ),
            (ConfirmWithdrawReason::PopupClosed, "popupClosed"),
            (ConfirmWithdrawReason::WindowClosed, "windowClosed"),
            (ConfirmWithdrawReason::WindowDestroyed, "windowDestroyed"),
            (
                ConfirmWithdrawReason::ManualRecordingStarted,
                "manualRecordingStarted",
            ),
            (ConfirmWithdrawReason::Timeout, "timeout"),
        ] {
            let event = LogEvent::MeetingAutoRecordConfirmWithdrawn {
                request_id: 1,
                reason,
            };
            cases.push((event, "meeting.auto_record.confirm_withdrawn", name));
        }
        for (reason, name) in [
            (ConfirmIgnoreReason::StaleRequest, "staleRequest"),
            (ConfirmIgnoreReason::MeetingChanged, "meetingChanged"),
        ] {
            let event = LogEvent::MeetingAutoRecordConfirmIgnored {
                request_id: 1,
                reason,
            };
            cases.push((event, "meeting.auto_record.confirm_ignored", name));
        }
        for (reason, name) in [
            (AutoRecordSkipReason::AutoRecordOff, "autoRecordOff"),
            (AutoRecordSkipReason::AlreadyRecording, "alreadyRecording"),
            (AutoRecordSkipReason::AppQuit, "appQuit"),
            (AutoRecordSkipReason::NoApiKey, "noApiKey"),
            (AutoRecordSkipReason::NoOpenAiKey, "noOpenAiKey"),
            (
                AutoRecordSkipReason::InvalidTranscriptionSettings,
                "invalidTranscriptionSettings",
            ),
            (AutoRecordSkipReason::UserDeclined, "userDeclined"),
            (AutoRecordSkipReason::ConfirmSuppressed, "confirmSuppressed"),
            (AutoRecordSkipReason::ConfirmTimedOut, "confirmTimedOut"),
            (AutoRecordSkipReason::NoteFailed, "noteFailed"),
            (AutoRecordSkipReason::StartFailed, "startFailed"),
        ] {
            let event = LogEvent::MeetingAutoRecordSkipped {
                app,
                reason,
                diagnostic: None,
            };
            cases.push((event, "meeting.auto_record.skipped", name));
        }
        for (reason, name) in [
            (AutoStopSkipReason::NoAutoRecording, "noAutoRecording"),
            (AutoStopSkipReason::OtherMeeting, "otherMeeting"),
        ] {
            let event = LogEvent::MeetingAutoStopSkipped {
                app,
                reason,
                recording: None,
            };
            cases.push((event, "meeting.auto_stop.skipped", name));
        }
        for (event, event_name, reason) in cases {
            let line = event.into_line("2026-12-24T09:00:00.000+09:00".into());
            assert_eq!(line.event, event_name);
            assert_eq!(line.fields["reason"], reason, "{event_name}");
            let bundled = validate_event_fields(event_name, &line.fields, false);
            assert_eq!(bundled["reason"], reason, "{event_name}");
        }
    }

    /// Slack の判定方法の切り替えは専用の出来事に書き、ログでの判定に戻った回は理由を付けない。
    // [LOG-049]
    #[test]
    fn a_slack_mode_switch_is_logged_as_its_own_event() {
        for (mode, reason, expected) in [
            (
                SlackMode::Microphone,
                Some(SlackFallbackReason::NotFound),
                json!({ "mode": "microphone", "reason": "notFound" }),
            ),
            (SlackMode::Log, None, json!({ "mode": "log" })),
        ] {
            let line = LogEvent::MeetingSlackSwitched { mode, reason }
                .into_line("2026-12-24T09:00:00.000+09:00".into());
            assert_eq!(line.event, "meeting.slack.switched");
            let mut fields = Value::Object(line.fields);
            if reason.is_none() {
                assert!(fields.get("reason").is_none_or(Value::is_null), "{fields}");
                fields.as_object_mut().unwrap().remove("reason");
            }
            assert_eq!(fields, expected);
        }
    }

    /// 判定の様子の Slack の欄には、判定の方法と理由、読んだ行の種類と時刻、状態の名前、
    /// 参加の行より前から slack.exe が動いているかだけを書く。
    // [LOG-048]
    #[test]
    fn slack_check_fields_have_only_the_listed_values() {
        for before_join in [true, false] {
            let fields = MeetingCheckFields {
                mic_in_use: Vec::new(),
                verdict: Verdict::NoMicUse,
                app: None,
                phase: PhaseName::Idle,
                phase_app: None,
                confirming_ms: None,
                store: None,
                now_ms: None,
                changed_mics: &[],
                changed_total: 0,
                consent: None,
                capture: None,
                browser: None,
                slack: Some(SlackLogFields {
                    mode: "microphone",
                    reason: Some("startUnavailable"),
                    line_kind: Some("join"),
                    line_at: Some("2026-12-16T09:00:00.000+09:00".into()),
                    huddle_state: Some("STARTED".into()),
                    room: Some("join"),
                    slack_running_before_join: before_join,
                }),
                changed: true,
            };
            assert_eq!(
                fields.prepare().as_value()["slack"],
                json!({
                    "mode": "microphone",
                    "reason": "startUnavailable",
                    "lineKind": "join",
                    "lineAt": "2026-12-16T09:00:00.000+09:00",
                    "huddleState": "STARTED",
                    "room": "join",
                    "slackRunningBeforeJoin": before_join,
                })
            );
        }
    }

    /// 相棒のウィンドウの作成の失敗と、画面の取り込みからの除外の結果は、固定の名前で書く。
    // [LOG-076]
    #[test]
    fn companion_window_results_have_fixed_names() {
        let at = "2026-12-24T09:00:00.000+09:00";
        for (kind, name) in [
            (CompanionWindowFailureKind::AlreadyExists, "alreadyExists"),
            (CompanionWindowFailureKind::Io, "io"),
            (CompanionWindowFailureKind::Runtime, "runtime"),
            (CompanionWindowFailureKind::Other, "other"),
        ] {
            let line = LogEvent::CompanionWindowFailed {
                kind,
                os_error: None,
            }
            .into_line(at.into());
            assert_eq!(line.event, "companion.window.failed");
            assert_eq!(line.fields["kind"], name);
        }
        for (status, name) in [
            (ContentProtectionStatus::Applied, "applied"),
            (ContentProtectionStatus::Failed, "failed"),
            (ContentProtectionStatus::Unsupported, "unsupported"),
        ] {
            let line = LogEvent::CompanionWindowProtection {
                status,
                os_error: None,
            }
            .into_line(at.into());
            assert_eq!(line.event, "companion.window.protection");
            assert_eq!(line.fields["status"], name);
        }
    }
}
