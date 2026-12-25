//! 会議の自動検出。
//!
//! 信号の源ごとに、いま参加中の会議の候補を作る。
//! - Slack のログ: 参加の行があり、その時刻より前から slack.exe が動いていて、`huddleState` が `STARTED`
//!   （または `huddleState` が未取得で slack.exe の録音セッションが Active）の間、Slack ハドルの候補。
//!   退出の行があっても、`huddleState` が `STARTED` で slack.exe の録音セッションが Active の間は候補を残す
//! - マイクの使用: Zoom・Teams・Discord が使っている間、そのアプリの候補。Slack は、ログが使えないときに限る
//! - 録音セッション: 同じアプリの入力セッションが Active の間、そのアプリの候補。Slack は含めない
//! - Zoom の会議の窓: zoom.exe の見えている窓のクラス名が会議の窓のとき、Zoom の候補（題は読まない）
//! - 拡張機能の通知: 対象のサイトのタブで、フレームのマイクの数の合計が 1 以上のとき、そのタブの候補
//!
//! 候補には、優先（デスクトップのアプリを先）・開始の確定・終了・切り替えを当てはめる。
//! 始まったデスクトップの会議は、そのアプリの候補（マイクの使用、録音セッション、Slack のログ、Zoom の会議の窓）がある間続く。
//! 始まったブラウザの会議は、そのタブの候補がある間続く。
//! 優先で選んだ候補が同じサービスである間も続く。
//!
//! Windows は、タスクバーのマイク表示のために、アプリごとのマイク使用状況をレジストリ
//! （CapabilityAccessManager）に記録している。それを数秒ごとに読む。
//! 判定（[`detect`]）と開始・終了の確定（[`MeetingTracker`]）は OS に依存しないのでテストできる。

use std::borrow::Cow;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::browser_signals::{active_tabs, BrowserView};
use crate::mic_store::LocationKind;
use crate::slack_log::{SlackFallbackReason, SlackView};
use crate::time::Moment;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MeetingApp {
    GoogleMeet,
    SlackHuddle,
    Zoom,
    Teams,
    Discord,
}

impl MeetingApp {
    pub fn label(self) -> &'static str {
        match self {
            MeetingApp::GoogleMeet => "Google Meet",
            MeetingApp::SlackHuddle => "Slack ハドル",
            MeetingApp::Zoom => "Zoom",
            MeetingApp::Teams => "Teams",
            MeetingApp::Discord => "Discord",
        }
    }
}

/// マイクを使った記録のあるアプリ。`id` は実行ファイルのフルパス、またはストアアプリのパッケージ名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicUser {
    pub id: String,
    pub in_use: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    pub mic_users: Vec<MicUser>,
    /// Slack のログを読んだ様子。無いときは、Slack のログの信号が無かったものとして扱う。
    pub slack: Option<SlackView>,
    /// zoom.exe の見えている会議の窓（最小化を含む）がある。
    /// クラス名は [`ZOOM_MEETING_WINDOW_CLASSES`]。題は持たない。
    pub zoom_meeting_window: bool,
    /// 拡張機能の通知。無いときは、この信号が無かったものとして扱う。
    pub browser: Option<BrowserView>,
    /// この様子を調べた時刻（UNIX ミリ秒）。フレームの通知の鮮度に使う。
    pub at_ms: i64,
    /// 入力デバイスの録音セッション。
    /// `None` は、この信号を調べていない（Windows 以外、記録に欄が無い）。
    /// 欄の無い記録は、この信号が無かったものとして再生する。
    pub capture: Option<CaptureSignal>,
}

/// 1 回に読んだ、入力デバイスの録音セッション。
///
/// 判定に使うのは、実行ファイルの名前と状態だけ。
/// 表示名、デバイスの ID、フルパスは持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSignal {
    /// セッション一覧を読めたか。
    /// `false` は、API のエラーで一覧が取れなかったことであり、セッションが無いことではない。
    pub opened: bool,
    /// 上限まで読めたか。`false` は、読み残しがあること。
    pub complete: bool,
    pub sessions: Vec<CaptureSnap>,
}

/// 発生源の置き場所チェック（[`safe_app_name`]）を通過したアプリ名。
/// 任意の未検査の文字列をそのまま構築できないよう内部文字列を非公開にする。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SafeAppName(String);

impl SafeAppName {
    /// 発生源のパス・パッケージ ID から安全なアプリ名を生成する。
    pub fn from_raw(id: &str) -> Self {
        Self(safe_app_name(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for SafeAppName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for SafeAppName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SafeAppName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SafeAppName {
    fn from(raw: &str) -> Self {
        Self::from_raw(raw)
    }
}

impl From<String> for SafeAppName {
    fn from(raw: String) -> Self {
        Self::from_raw(&raw)
    }
}

impl PartialEq<&str> for SafeAppName {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<str> for SafeAppName {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<String> for SafeAppName {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

/// 発生源の置き場所チェック（[`crate::mic_store::safe_capture_name`]）を通過した録音セッション名。
/// 任意の未検査の文字列をそのまま構築できないよう内部文字列を非公開にする。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SafeCaptureName(String);

impl SafeCaptureName {
    /// 発生源の実行ファイルパスまたは名前から安全な録音セッション名を生成する。
    pub fn from_raw(name: &str) -> Self {
        Self(crate::mic_store::safe_capture_name(name))
    }

    /// 記録済みデータ（`MeetingRecord`）の再生時に再検証して生成する。
    pub(crate) fn from_recorded(name: &str) -> Self {
        Self(crate::mic_store::safe_recorded_capture_name(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for SafeCaptureName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for SafeCaptureName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SafeCaptureName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SafeCaptureName {
    fn from(raw: &str) -> Self {
        Self::from_raw(raw)
    }
}

impl From<String> for SafeCaptureName {
    fn from(raw: String) -> Self {
        Self::from_raw(&raw)
    }
}

impl PartialEq<&str> for SafeCaptureName {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<str> for SafeCaptureName {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<String> for SafeCaptureName {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

/// 録音セッション 1 件。`name` は発生源チェックを通過した安全な実行ファイル名（小文字）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSnap {
    pub name: SafeCaptureName,
    pub state: String,
}

impl CaptureSignal {
    /// 一覧を読めなかったときの信号。候補は作らない。直前に読めた一覧は、追跡側が維持する。
    pub fn failed() -> Self {
        Self {
            opened: false,
            complete: false,
            sessions: Vec::new(),
        }
    }

    /// 読んだセッションから、判定に使う形を作る。
    /// 同じ名前は 1 件にし、`active` をほかの状態より先にする。
    /// `incomplete` が真のときは、読み切れていない（失敗か、件数の上限）。
    pub fn from_samples(samples: &[crate::mic_store::CaptureSample], incomplete: bool) -> Self {
        let mut sessions: Vec<CaptureSnap> = Vec::new();
        for sample in samples {
            let name =
                SafeCaptureName::from_raw(&crate::mic_store::capture_process_name_raw(sample));
            let state = crate::mic_store::session_state_name(sample.state).to_string();
            if let Some(existing) = sessions.iter_mut().find(|row| row.name == name) {
                if capture_state_rank(&state) > capture_state_rank(&existing.state) {
                    existing.state = state;
                }
            } else {
                sessions.push(CaptureSnap { name, state });
            }
        }
        sessions.sort_by(|left, right| left.name.cmp(&right.name));
        Self {
            opened: true,
            complete: !incomplete,
            sessions,
        }
    }
}

/// 読めない、または読み残した一覧の代わりに、直前の読み切りを使ってよい時間。
///
/// 調査は 2 秒ごとである。60 秒は、その 30 回分にあたる。
/// 短い失敗では会議を終わらせず、失敗が続くときに直前の Active を使い続けて録音が止まらなくなることを防ぐ。
pub const CAPTURE_HOLD_MS: i64 = 60_000;

/// 会議が見え始めてから開始を確定するまでの時間（4 秒）。
pub const DEFAULT_START_CONFIRM_MS: i64 = 4_000;

/// 会議が見えなくなってから終了を確定するまでの通常の猶予（20 秒）。
pub const DEFAULT_END_GRACE_MS: i64 = 20_000;

/// 録音セッションだけを根拠にした会議を録音しているときに、見えなくなってから終了を確定するまでの猶予（5 分）。
pub const CAPTURE_ONLY_END_GRACE_MS: i64 = 5 * 60 * 1_000;

/// `active` をいちばん強い状態にする。
fn capture_state_rank(state: &str) -> u8 {
    match state {
        "active" => 3,
        "inactive" => 2,
        "expired" => 1,
        _ => 0,
    }
}

/// 読み切れていない一覧を、終了の判定に使わない形にする。
///
/// 直前の一覧は残す。今回 Active と読めた名前は足す。
/// 今回の一覧に無いことと、Inactive への変化では、会議を終わらせない。
fn hold_capture(held: Option<&CaptureSignal>, partial: &CaptureSignal) -> CaptureSignal {
    let mut sessions = held
        .filter(|signal| signal.opened)
        .map(|signal| signal.sessions.clone())
        .unwrap_or_default();
    for snap in &partial.sessions {
        if snap.state != "active" {
            continue;
        }
        if let Some(existing) = sessions.iter_mut().find(|row| row.name == snap.name) {
            existing.state = snap.state.clone();
        } else {
            sessions.push(snap.clone());
        }
    }
    sessions.sort_by(|left, right| left.name.cmp(&right.name));
    CaptureSignal {
        opened: true,
        complete: false,
        sessions,
    }
}

/// マイクの使用状況の記録で、ブラウザとして扱う実行ファイル名（小文字）。
pub(crate) const BROWSERS: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "vivaldi.exe",
    "opera.exe",
    "arc.exe",
    "zen.exe",
];

/// ConsentStore の NonPackaged キー形式（パスの `\` を `#` に置き換えた書式）か。
fn is_consent_store_hash_path(id: &str) -> bool {
    if id.contains(['\\', '/']) {
        return false;
    }
    let bytes = id.as_bytes();
    bytes.first() == Some(&b'#')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'#')
}

/// ConsentStore の `#` 区切りパスを `\` 区切りへ正規化する。
pub(crate) fn normalize_path_separators(id: &str) -> Cow<'_, str> {
    if is_consent_store_hash_path(id) {
        Cow::Owned(id.replace('#', "\\"))
    } else {
        Cow::Borrowed(id)
    }
}

/// 文字列がパス区切り（`\`・`/`、または ConsentStore の `#` パス）を含むか。
fn has_path_structure(id: &str) -> bool {
    id.contains(['\\', '/']) || is_consent_store_hash_path(id)
}

/// パスの最後の要素（実行ファイル名）を小文字で返す。
pub fn exe_name(id: &str) -> String {
    let normalized = normalize_path_separators(id);
    normalized
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(normalized.as_ref())
        .to_lowercase()
}

/// パッケージ名（小文字）の先頭と、その会議アプリ。ストアアプリ・MSIX のアプリは、パッケージ名で記録される。
const PACKAGE_PREFIXES: &[(&str, MeetingApp)] = &[
    // Microsoft Store 版の Slack（https://slack.com/help/articles/360048367814 ）
    ("91750d7e.slack_", MeetingApp::SlackHuddle),
    // MSIX 版の Slack（https://slack.com/help/articles/212475728 ）
    ("com.tinyspeck.slackdesktop_", MeetingApp::SlackHuddle),
    ("msteams_", MeetingApp::Teams),
    ("microsoftteams_", MeetingApp::Teams),
];

/// パッケージ名（小文字）から会議アプリを判定する。パス（区切りを含むもの）と実行ファイル名（.exe で終わるもの）は、
/// パッケージ名ではないので対象にしない（記録では、フルパスを実行ファイル名だけに縮めるため）。
fn packaged_app(lower_id: &str) -> Option<MeetingApp> {
    if lower_id.contains(['\\', '/']) || lower_id.ends_with(".exe") {
        return None;
    }
    PACKAGE_PREFIXES.iter().find_map(|(prefix, app)| {
        let rest = lower_id.strip_prefix(prefix)?;
        (!rest.is_empty()).then_some(*app)
    })
}

/// マイクを使ったプログラム（フルパスかパッケージ名）が、デスクトップの会議アプリなら、そのアプリ。
pub(crate) fn desktop_app(id: &str) -> Option<MeetingApp> {
    let lower = id.to_lowercase();
    if let Some(app) = packaged_app(&lower) {
        return Some(app);
    }
    match exe_name(&lower).as_str() {
        "slack.exe" => Some(MeetingApp::SlackHuddle),
        "zoom.exe" | "cpthost.exe" => Some(MeetingApp::Zoom),
        // ms-teams_modulehost.exe は、新しい Teams の通話を受け持つプロセス（Microsoft 365 メッセージセンター MC1189656）
        "ms-teams.exe" | "ms-teams_modulehost.exe" | "teams.exe" => Some(MeetingApp::Teams),
        // Discord はボイスチャンネル・通話に入っている間だけマイクを使う（PTB・Canary・Development 版も対象）
        "discord.exe" | "discordptb.exe" | "discordcanary.exe" | "discorddevelopment.exe" => {
            Some(MeetingApp::Discord)
        }
        _ => None,
    }
}

/// Zoom のデスクトップ版の、会議の窓のクラス名。
/// 参加前のプレビュー（`VideoPreviewWndClass`）は含めない。
pub const ZOOM_MEETING_WINDOW_CLASSES: &[&str] =
    &["ZPContentViewWndClass", "ConfMultiTabContentWndClass"];

/// クラス名が Zoom の会議の窓か。大文字小文字は区別する。
pub fn is_zoom_meeting_window_class(class: &str) -> bool {
    ZOOM_MEETING_WINDOW_CLASSES.contains(&class)
}

/// 見えている zoom.exe の窓に、会議のクラス名があるか。
///
/// 各要素は（実行ファイルの名前かパス、クラス名、見えているか）。
/// 見えていない窓と、プレビューの窓は数えない。最小化は見えているものとする。
pub fn has_zoom_meeting_window<'a, I>(windows: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a str, bool)>,
{
    windows.into_iter().any(|(exe, class, visible)| {
        visible && exe_name(exe) == "zoom.exe" && is_zoom_meeting_window_class(class)
    })
}

/// パッケージ名（小文字）の先頭と、ログ・記録に残す固定の正規化名。
const CANONICAL_PACKAGES: &[(&str, &str)] = &[
    ("91750d7e.slack_", "91750d7e.slack_package"),
    (
        "com.tinyspeck.slackdesktop_",
        "com.tinyspeck.slackdesktop_package",
    ),
    ("msteams_", "msteams_package"),
    ("microsoftteams_", "microsoftteams_package"),
];

/// ログ・記録に残すアプリ名の最大文字数（NTFS のファイル名要素の上限）。
const MAX_APP_NAME_LEN: usize = 255;

/// 名前が ASCII の英数字と `.` `_` `-` だけで構成され、空や `.` のみでないか。
fn is_safe_app_chars(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_APP_NAME_LEN
        && !name.bytes().all(|b| b == b'.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 既知の会議アプリ・ブラウザ・診断対象・自分自身の実行ファイル名。
fn known_exe_name(lower: &str) -> Option<&'static str> {
    match lower {
        "slack.exe" => Some("slack.exe"),
        "zoom.exe" => Some("zoom.exe"),
        "cpthost.exe" => Some("cpthost.exe"),
        "ms-teams.exe" => Some("ms-teams.exe"),
        "ms-teams_modulehost.exe" => Some("ms-teams_modulehost.exe"),
        "teams.exe" => Some("teams.exe"),
        "discord.exe" => Some("discord.exe"),
        "discordptb.exe" => Some("discordptb.exe"),
        "discordcanary.exe" => Some("discordcanary.exe"),
        "discorddevelopment.exe" => Some("discorddevelopment.exe"),
        "chrome.exe" => Some("chrome.exe"),
        "msedge.exe" => Some("msedge.exe"),
        "firefox.exe" => Some("firefox.exe"),
        "brave.exe" => Some("brave.exe"),
        "vivaldi.exe" => Some("vivaldi.exe"),
        "opera.exe" => Some("opera.exe"),
        "arc.exe" => Some("arc.exe"),
        "zen.exe" => Some("zen.exe"),
        "msedgewebview2.exe" => Some("msedgewebview2.exe"),
        "ms-teamsupdate.exe" => Some("ms-teamsupdate.exe"),
        "msteams_autostarter.exe" => Some("msteams_autostarter.exe"),
        "zcscpthost.exe" => Some("zcscpthost.exe"),
        "update.exe" => Some("update.exe"),
        "webexmta.exe" => Some("webexmta.exe"),
        "webex.exe" => Some("webex.exe"),
        "skype.exe" => Some("skype.exe"),
        "kiroscribe.exe" => Some("kiroscribe.exe"),
        "kiroscribe" => Some("kiroscribe"),
        "self" => Some("self"),
        _ => None,
    }
}

/// 許可するインストール先（`Program Files`・`Program Files (x86)`）のルート 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallRoot {
    /// ドライブ文字（ASCII 小文字、例: `b'c'`）
    drive: u8,
    /// ドライブに対応する NT デバイスパス（ASCII 小文字・末尾の `\` なし、例: `\device\harddiskvolume3`）
    device_volume: Option<String>,
    /// ルート直下からの相対パス（ASCII 小文字・前後 `\` なし、例: `program files`）
    rel_path: String,
}

impl InstallRoot {
    fn new(drive: u8, device_volume: Option<String>, rel_path: &str) -> Option<Self> {
        if !drive.is_ascii_alphabetic() {
            return None;
        }
        let rel = rel_path.replace('/', "\\").to_ascii_lowercase();
        let rel = rel.trim_matches('\\');
        if rel.is_empty()
            || rel
                .split('\\')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return None;
        }
        let device_volume = device_volume.and_then(|vol| normalize_device_volume(&vol));
        Some(Self {
            drive: drive.to_ascii_lowercase(),
            device_volume,
            rel_path: rel.to_string(),
        })
    }

    #[cfg(any(windows, test))]
    fn from_path(raw: &str, device_volume: Option<String>) -> Option<Self> {
        let lower = raw.replace('/', "\\").to_ascii_lowercase();
        let (drive, rest) = strip_drive_root(&lower)?;
        Self::new(drive, device_volume, rest)
    }

    /// `path_lower` がこのルートのドライブまたは対応する NT デバイスパス上にあるなら、
    /// ルート直下からの相対パスを返す。
    fn strip_volume<'a>(&self, path_lower: &'a str) -> Option<&'a str> {
        if let Some((drive, rest)) = strip_drive_root(path_lower) {
            return (drive == self.drive).then_some(rest);
        }
        if let Some(device) = self.device_volume.as_deref() {
            if let Some(after_device) = path_lower.strip_prefix(device) {
                if let Some(rest) = after_device.strip_prefix('\\') {
                    return Some(rest);
                }
            }
        }
        None
    }

    /// `path_lower` がこのルート（さらに `subpath` があればその配下）の下にあるなら、
    /// その配下の相対パスを返す。
    fn strip_under<'a>(&self, path_lower: &'a str, subpath: Option<&str>) -> Option<&'a str> {
        let after_vol = self.strip_volume(path_lower)?;
        let after_root = after_vol.strip_prefix(&self.rel_path)?.strip_prefix('\\')?;
        match subpath {
            Some(sub) => after_root.strip_prefix(sub)?.strip_prefix('\\'),
            None => Some(after_root),
        }
    }
}

/// 許可するインストール先（`FOLDERID_ProgramFiles`・`FOLDERID_ProgramFilesX86`）の組。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallRoots {
    program_files: Option<InstallRoot>,
    program_files_x86: Option<InstallRoot>,
}

impl InstallRoots {
    #[cfg(any(not(windows), test))]
    fn default_for_drive(drive: u8, device_volume: Option<&str>) -> Self {
        Self {
            program_files: InstallRoot::new(
                drive,
                device_volume.map(str::to_string),
                "program files",
            ),
            program_files_x86: InstallRoot::new(
                drive,
                device_volume.map(str::to_string),
                "program files (x86)",
            ),
        }
    }
}

fn normalize_device_volume(raw: &str) -> Option<String> {
    let lower = raw.replace('/', "\\").to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('\\');
    (trimmed.starts_with(r"\device\") && trimmed.len() > r"\device\".len())
        .then(|| trimmed.to_string())
}

#[cfg(any(windows, test))]
fn parse_system_drive(value: &str) -> Option<u8> {
    let bytes = value.trim().as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_lowercase())
    } else if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        Some(bytes[0].to_ascii_lowercase())
    } else {
        None
    }
}

/// Windows のドライブ表記（`X:\`・`\\?\X:\`・`\\.\X:\`）を外し、ドライブ文字（小文字）と相対パスを返す。
/// UNC パス（`\\server\...`・`\\?\UNC\...`）や相対パスは対象にしない。
fn strip_drive_root(path_lower: &str) -> Option<(u8, &str)> {
    let rest = path_lower
        .strip_prefix(r"\\?\")
        .or_else(|| path_lower.strip_prefix(r"\\.\"))
        .unwrap_or(path_lower);
    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        Some((bytes[0], &rest[3..]))
    } else {
        None
    }
}

#[cfg(windows)]
fn known_folder_path(folder_id: &windows_sys::core::GUID) -> Option<String> {
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    const RPC_E_CHANGED_MODE: i32 = 0x80010106u32 as i32;

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct CoTaskMemGuard(*mut u16);
    impl Drop for CoTaskMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(self.0 as *const std::ffi::c_void) };
            }
        }
    }

    let hr_com = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
    let _com = if hr_com == 0 || hr_com == 1 {
        ComGuard(true)
    } else if hr_com == RPC_E_CHANGED_MODE {
        ComGuard(false)
    } else {
        return None;
    };

    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(folder_id, 0, std::ptr::null_mut(), &mut raw) };
    let _mem = CoTaskMemGuard(raw);
    if hr < 0 || raw.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *raw.add(len) != 0 {
            len += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(
            raw, len,
        )))
    }
}

#[cfg(windows)]
fn query_dos_device_volume(drive: u8) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;

    let name = [drive.to_ascii_uppercase() as u16, b':' as u16, 0];
    let mut buf = [0u16; 1024];
    let len = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return None;
    }
    let n = (len as usize).min(buf.len());
    let end = buf[..n].iter().position(|&unit| unit == 0).unwrap_or(n);
    let target = String::from_utf16_lossy(&buf[..end]);
    normalize_device_volume(&target)
}

#[cfg(windows)]
fn install_root_from_known_folder(folder_id: &windows_sys::core::GUID) -> Option<InstallRoot> {
    let raw = known_folder_path(folder_id)?;
    let mut root = InstallRoot::from_path(&raw, None)?;
    root.device_volume = query_dos_device_volume(root.drive);
    Some(root)
}

#[cfg(windows)]
fn detect_install_roots() -> InstallRoots {
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86};

    let fallback_drive = std::env::var("SystemDrive")
        .ok()
        .and_then(|value| parse_system_drive(&value))
        .unwrap_or(b'c');
    let program_files = install_root_from_known_folder(&FOLDERID_ProgramFiles).or_else(|| {
        let vol = query_dos_device_volume(fallback_drive);
        InstallRoot::new(fallback_drive, vol, "program files")
    });
    let program_files_x86 =
        install_root_from_known_folder(&FOLDERID_ProgramFilesX86).or_else(|| {
            let vol = query_dos_device_volume(fallback_drive);
            InstallRoot::new(fallback_drive, vol, "program files (x86)")
        });
    InstallRoots {
        program_files,
        program_files_x86,
    }
}

#[cfg(not(windows))]
fn detect_install_roots() -> InstallRoots {
    InstallRoots::default_for_drive(b'c', None)
}

fn current_install_roots() -> &'static InstallRoots {
    static ROOTS: OnceLock<InstallRoots> = OnceLock::new();
    ROOTS.get_or_init(detect_install_roots)
}

fn is_valid_install_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.ends_with('\\')
        && !rel
            .split('\\')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

/// 指定したインストール先ルートの配下（`Program Files\WindowsApps`・`Program Files (x86)`・`Program Files`）
/// にパスがあれば、その区分名を返す。ドライブ直下の `X:\WindowsApps\` や対象外ドライブ、
/// 相対パス・UNC パス・`..` や `.` を含むパス・末尾が区切り文字のパスは対象にしない。
fn install_location_with(id: &str, roots: &InstallRoots) -> Option<LocationKind> {
    let normalized = normalize_path_separators(id);
    if !normalized.contains(['\\', '/']) {
        return None;
    }
    let lower = normalized.replace('/', "\\").to_ascii_lowercase();
    if let Some(pf) = roots.program_files.as_ref() {
        if let Some(rel) = pf.strip_under(&lower, Some("windowsapps")) {
            return is_valid_install_rel(rel).then_some(LocationKind::WindowsApps);
        }
    }
    let x86_distinct = match (
        roots.program_files_x86.as_ref(),
        roots.program_files.as_ref(),
    ) {
        (Some(x86), Some(pf)) => x86 != pf,
        (Some(_), None) => true,
        _ => false,
    };
    if x86_distinct {
        if let Some(x86) = roots.program_files_x86.as_ref() {
            if let Some(rel) = x86.strip_under(&lower, None) {
                return is_valid_install_rel(rel).then_some(LocationKind::ProgramFilesX86);
            }
        }
    }
    if let Some(pf) = roots.program_files.as_ref() {
        if let Some(rel) = pf.strip_under(&lower, None) {
            return is_valid_install_rel(rel).then_some(LocationKind::ProgramFiles);
        }
    }
    None
}

/// パスがシステムドライブ（Windows の既知フォルダ `FOLDERID_ProgramFiles`・`FOLDERID_ProgramFilesX86`）の
/// Program Files・Program Files (x86)・Program Files\WindowsApps 配下にあれば、その区分名を返す。
/// ドライブ直下の `X:\WindowsApps\` や別ドライブ、相対パス・UNC パス・`..` を含むパス・末尾が区切り文字のパスは対象にしない。
pub(crate) fn install_location(id: &str) -> Option<LocationKind> {
    install_location_with(id, current_install_roots())
}

/// 発行元 ID をそのまま残してよい既知の Store / MSIX 発行元 ID（小文字）。
const KNOWN_STORE_PUBLISHER_IDS: &[&str] = &[
    // Microsoft Corporation（Teams・Edge・Microsoft 製ストアアプリ）
    "8wekyb3d8bbwe",
    // Microsoft Windows（Windows 同梱のストアアプリ・システム部品）
    "cw5n1h2txyewy",
    // Skype（Microsoft Store 版 Skype）
    "kzf8qxf38zg5c",
    // Slack（Microsoft Store 版）
    "8she8kybcnzg4",
    // Slack（MSIX 版）
    "8yrtsj140pw4g",
];

/// 既知外の発行元 ID を置き換える固定の語。
const STORE_PUBLISHER_PLACEHOLDER: &str = "publisher";

/// Store / MSIX のパッケージ名部分（`Identity/@Name`）の書式に合うか。
fn is_store_identity_name(name: &str) -> bool {
    name.len() >= 3
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name.bytes().any(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

/// Store / MSIX の発行元 ID（13 文字の ASCII 英数字）の書式に合うか。
fn is_store_publisher_id(id: &str) -> bool {
    id.len() == 13 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// 発行元 ID が既知であればそのまま返し、既知外の 13 文字の発行元 ID は固定の語へ置き換える。
/// 正規化済みの固定の語 `"publisher"` も冪等に受け入れる。
fn normalize_store_publisher_id(pub_id: &str) -> Option<&str> {
    if pub_id == STORE_PUBLISHER_PLACEHOLDER || KNOWN_STORE_PUBLISHER_IDS.contains(&pub_id) {
        Some(pub_id)
    } else if is_store_publisher_id(pub_id) {
        Some(STORE_PUBLISHER_PLACEHOLDER)
    } else {
        None
    }
}

/// Store / MSIX のパッケージバージョン（4 節の十進数）の書式に合うか。
fn is_store_package_version(version: &str) -> bool {
    let mut count = 0;
    for part in version.split('.') {
        if part.is_empty() || part.len() > 5 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count == 4
}

/// 文字列（小文字）が Windows Store / MSIX のパッケージファミリ名またはパッケージ完全名であれば、
/// 既知の発行元 ID 以外を固定の語 `publisher` に置き換えた名前を返す。
fn normalize_store_package_name(lower: &str) -> Option<String> {
    if !is_safe_app_chars(lower) || lower.ends_with(".exe") {
        return None;
    }
    let parts: Vec<&str> = lower.split('_').collect();
    match parts.as_slice() {
        // パッケージファミリ名: <Name>_<PublisherId>（または正規化済みの <Name>_publisher）
        [name, pub_id] if is_store_identity_name(name) => {
            let normalized_pub = normalize_store_publisher_id(pub_id)?;
            Some(format!("{name}_{normalized_pub}"))
        }
        // パッケージ完全名: <Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>
        [name, version, arch, resource, pub_id]
            if is_store_identity_name(name)
                && is_store_package_version(version)
                && matches!(*arch, "x86" | "x64" | "arm" | "arm64" | "neutral")
                && resource
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')) =>
        {
            let normalized_pub = normalize_store_publisher_id(pub_id)?;
            Some(format!(
                "{name}_{version}_{arch}_{resource}_{normalized_pub}"
            ))
        }
        _ => None,
    }
}

fn safe_app_name_with(id: &str, roots: &InstallRoots) -> String {
    let normalized = normalize_path_separators(id);
    if !normalized.contains(['\\', '/']) {
        let lower = normalized.to_ascii_lowercase();
        if !lower.ends_with(".exe") && is_safe_app_chars(&lower) {
            for &(prefix, canonical) in CANONICAL_PACKAGES {
                if let Some(rest) = lower.strip_prefix(prefix) {
                    if !rest.is_empty() {
                        return canonical.to_string();
                    }
                }
            }
        }
        if let Some(known) = known_exe_name(&lower) {
            return known.to_string();
        }
        if let Some(pkg) = normalize_store_package_name(&lower) {
            return pkg;
        }
        return "other".to_string();
    }
    let base = normalized
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if let Some(known) = known_exe_name(&base) {
        return known.to_string();
    }
    if install_location_with(&normalized, roots).is_some()
        && base.ends_with(".exe")
        && base.len() > ".exe".len()
        && is_safe_app_chars(&base)
    {
        return base;
    }
    "other".to_string()
}

/// ログや会議検出の記録に残すアプリ名、または `"other"`。
///
/// - 既知の会議アプリ・ブラウザ・診断用の既知プロセス・Kiroscribe 自身の実行ファイル名、および既知ストアアプリの正規化名は、置き場所によらず残す
/// - それ以外のアプリは、次の両方を満たす場合だけ実行ファイル名（小文字）またはストアアプリのパッケージ名（小文字）を残す
///   - 置き場所がシステムドライブ（Windows の既知フォルダ `FOLDERID_ProgramFiles`・`FOLDERID_ProgramFilesX86`）の
///     `Program Files`・`Program Files (x86)`・`Program Files\WindowsApps` 配下にある、またはストアアプリのパッケージ名である
///   - 名前が ASCII の英数字と `.` `_` `-` だけで構成され、実行ファイル名は `.exe` で終わる
/// - ストアアプリのパッケージ名のうち、既知の発行元 ID 以外は固定の語 `publisher` に置き換える
/// - それ以外は `"other"` にまとめ、フルパス・利用者名・利用者のフォルダ配下のアプリ名は残さない
pub fn safe_app_name(id: &str) -> String {
    safe_app_name_with(id, current_install_roots())
}

/// 発生源で置き場所を検証済みのアプリ名（`v: 2` のログ行や `MeetingRecord`）を再検証する。
///
/// パス区切りを含む場合は [`safe_app_name`] で置き場所から判定し直す。
/// 単体名の場合は既知アプリ・既知ストアアプリの正規化名・ストアアプリのパッケージ名、
/// または ASCII の英数字と `.` `_` `-` だけで構成された名前だけを小文字で残す。
pub fn safe_recorded_app_name(name: &str) -> String {
    if has_path_structure(name) {
        return safe_app_name(name);
    }
    let normalized = safe_app_name(name);
    if normalized != "other" {
        return normalized;
    }
    let lower = name.to_ascii_lowercase();
    if is_safe_app_chars(&lower) {
        lower
    } else {
        "other".to_string()
    }
}

/// 自分自身の実行ファイル名を、記録に残す安全な固定名へ変換する。
pub fn safe_own_exe(id: &str) -> &'static str {
    match exe_name(id).as_str() {
        "kiroscribe.exe" => "kiroscribe.exe",
        "kiroscribe" => "kiroscribe",
        _ => "self",
    }
}

/// 対象のサイトのホスト名から、会議のサービスを返す。
pub fn service_of_host(host: &str) -> Option<MeetingApp> {
    match host {
        "meet.google.com" => Some(MeetingApp::GoogleMeet),
        "app.slack.com" => Some(MeetingApp::SlackHuddle),
        "discord.com" => Some(MeetingApp::Discord),
        "teams.microsoft.com" | "teams.live.com" | "teams.cloud.microsoft" => {
            Some(MeetingApp::Teams)
        }
        crate::browser_signals::ZOOM_SUBDOMAIN_HOST => Some(MeetingApp::Zoom),
        host if crate::browser_signals::is_target_host(host) && host.ends_with(".zoom.us") => {
            Some(MeetingApp::Zoom)
        }
        _ => None,
    }
}

/// 拡張機能が見たタブ。プロセス ID と起動時刻で、プロセス ID の再利用と区別する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabKey {
    pub pid: u32,
    pub started_ms: i64,
    pub tab_id: u64,
}

/// 検出した会議。`via_browser` なら拡張機能の通知で見たタブの会議。
/// `capture_only` は、入力デバイスの録音セッションだけを根拠にした検出であることを表す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detection {
    pub app: MeetingApp,
    pub via_browser: bool,
    /// ブラウザの会議なら、そのタブ。
    pub tab: Option<TabKey>,
    /// 録音セッションだけを根拠にした検出か。
    pub capture_only: bool,
}

impl Detection {
    /// デスクトップの会議アプリでの会議。
    pub fn desktop(app: MeetingApp) -> Self {
        Self {
            app,
            via_browser: false,
            tab: None,
            capture_only: false,
        }
    }

    /// 入力デバイスの録音セッションだけを根拠にしたデスクトップの会議アプリでの会議。
    pub fn capture_only(app: MeetingApp) -> Self {
        Self {
            app,
            via_browser: false,
            tab: None,
            capture_only: true,
        }
    }

    /// 拡張機能が見たタブの会議。
    pub fn in_browser(app: MeetingApp, tab: TabKey) -> Self {
        Self {
            app,
            via_browser: true,
            tab: Some(tab),
            capture_only: false,
        }
    }
}

/// 自分自身（録音中の Kiroscribe）を除いた、いまマイクを使っているアプリ。
fn active_mic_users<'a>(observation: &'a Observation, own_exe: Option<&str>) -> Vec<&'a MicUser> {
    let own = own_exe.map(str::to_lowercase);
    let own_name = own.as_deref().map(exe_name);
    observation
        .mic_users
        .iter()
        .filter(|u| u.in_use)
        .filter(|u| {
            let id = u.id.to_lowercase();
            Some(&id) != own.as_ref() && Some(exe_name(&id)) != own_name
        })
        .collect()
}

/// いまマイクを使っているブラウザの実行ファイル名（小文字）。
fn browsers_in_use(active: &[&MicUser]) -> Vec<String> {
    active
        .iter()
        .map(|u| exe_name(&u.id))
        .filter(|exe| BROWSERS.contains(&exe.as_str()))
        .collect()
}

/// 候補を作った信号の源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalSource {
    /// マイクの使用（デスクトップの会議アプリ）。
    Microphone,
    /// 入力デバイスの録音セッションが Active。
    Capture,
    /// Zoom の会議の窓のクラス名。
    ZoomWindow,
    /// 拡張機能の通知（タブのマイクの数）。
    Browser,
    /// Slack のログの参加の行。
    SlackLog,
}

/// 候補の識別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingIdentity {
    /// デスクトップのアプリ。
    Desktop(MeetingApp),
    /// 拡張機能が見たタブ。
    Tab(TabKey),
}

/// 信号の源がいま出している、参加中の会議の候補。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeetingCandidate {
    pub service: MeetingApp,
    pub identity: MeetingIdentity,
    pub source: SignalSource,
}

impl MeetingCandidate {
    /// 検出結果の形にする。
    pub fn to_detection(self) -> Detection {
        match self.identity {
            MeetingIdentity::Desktop(app) => {
                debug_assert_eq!(app, self.service);
                if self.source == SignalSource::Capture {
                    Detection::capture_only(self.service)
                } else {
                    Detection::desktop(self.service)
                }
            }
            MeetingIdentity::Tab(tab) => Detection::in_browser(self.service, tab),
        }
    }
}

/// マイクを使っているデスクトップの会議アプリを、観測の順に候補にする。
/// Slack は、ログが使えずマイクの使用で判定しているときだけ含める。
fn microphone_candidates(active: &[&MicUser], slack_fallback: bool) -> Vec<MeetingCandidate> {
    active
        .iter()
        .filter_map(|user| {
            let service = desktop_app(&user.id)?;
            if service == MeetingApp::SlackHuddle && !slack_fallback {
                return None;
            }
            Some(MeetingCandidate {
                service,
                identity: MeetingIdentity::Desktop(service),
                source: SignalSource::Microphone,
            })
        })
        .collect()
}

/// 録音セッションが Active のデスクトップ会議アプリを候補にする。
///
/// Slack は含めない。ハドルはログで判定し、ログが使えないときは ConsentStore だけを使う。
/// Inactive と Expired は候補にしない。アプリが動いているだけの Discord は Inactive のままである。
fn capture_candidates(observation: &Observation, own_exe: Option<&str>) -> Vec<MeetingCandidate> {
    let Some(capture) = observation.capture.as_ref() else {
        return Vec::new();
    };
    if !capture.opened {
        return Vec::new();
    }
    let own_name = own_exe.map(exe_name);
    let mut found = Vec::new();
    for snap in &capture.sessions {
        if snap.state != "active" {
            continue;
        }
        if own_name.as_deref() == Some(snap.name.as_str()) {
            continue;
        }
        let Some(service) = desktop_app(&snap.name) else {
            continue;
        };
        if service == MeetingApp::SlackHuddle {
            continue;
        }
        if found
            .iter()
            .any(|candidate: &MeetingCandidate| candidate.service == service)
        {
            continue;
        }
        found.push(MeetingCandidate {
            service,
            identity: MeetingIdentity::Desktop(service),
            source: SignalSource::Capture,
        });
    }
    found
}

/// 録音セッションが Active なデスクトップ会議アプリの一覧（自分自身と Slack は除く）。
pub fn active_capture_apps(observation: &Observation, own_exe: Option<&str>) -> Vec<MeetingApp> {
    capture_candidates(observation, own_exe)
        .into_iter()
        .map(|candidate| candidate.service)
        .collect()
}

/// 読み取れた録音セッションに、slack.exe が Active である。
///
/// 信号が無いときと、一覧を開けていないときは偽。
/// 読み残しでも、一覧の中の Active は真にする。終了の判定では、直前の読み切りを置き換えてから呼ぶ。
pub fn slack_exe_capture_active(capture: Option<&CaptureSignal>) -> bool {
    let Some(capture) = capture else {
        return false;
    };
    if !capture.opened {
        return false;
    }
    capture.sessions.iter().any(|snap| {
        snap.state == "active" && desktop_app(&snap.name) == Some(MeetingApp::SlackHuddle)
    })
}

/// Slack のログがハドルへの参加を示しているとき、その候補。
///
/// 参加の行は `huddleState` が `STARTED` のとき（または未取得で slack.exe の録音セッションが Active のとき）候補にする。
/// 退出の行のあとは、`huddleState` が `STARTED` で slack.exe の録音セッションが Active の間だけ残す。
fn slack_log_candidate(
    slack: Option<&SlackView>,
    capture: Option<&CaptureSignal>,
) -> Option<MeetingCandidate> {
    slack
        .filter(|slack| slack.in_huddle_with_capture(slack_exe_capture_active(capture)))
        .map(|_| MeetingCandidate {
            service: MeetingApp::SlackHuddle,
            identity: MeetingIdentity::Desktop(MeetingApp::SlackHuddle),
            source: SignalSource::SlackLog,
        })
}

/// Slack（slack.exe、または Store 版・MSIX 版のパッケージ名）がマイクを使っている。
pub fn slack_mic_in_use(observation: &Observation, own_exe: Option<&str>) -> bool {
    active_mic_users(observation, own_exe)
        .iter()
        .any(|user| desktop_app(&user.id) == Some(MeetingApp::SlackHuddle))
}

/// Zoom の会議の窓があるとき、Zoom の候補を 1 つ返す。識別はマイクの使用と同じアプリ。
fn zoom_window_candidates(observation: &Observation) -> Vec<MeetingCandidate> {
    if !observation.zoom_meeting_window {
        return Vec::new();
    }
    vec![MeetingCandidate {
        service: MeetingApp::Zoom,
        identity: MeetingIdentity::Desktop(MeetingApp::Zoom),
        source: SignalSource::ZoomWindow,
    }]
}

/// 拡張機能の通知で、マイクの数が 1 以上のタブを候補にする。
fn browser_candidates(observation: &Observation) -> Vec<MeetingCandidate> {
    let Some(browser) = observation.browser.as_ref() else {
        return Vec::new();
    };
    active_tabs(browser, observation.at_ms)
        .into_iter()
        .filter_map(|tab| {
            let service = service_of_host(&tab.host)?;
            Some(MeetingCandidate {
                service,
                identity: MeetingIdentity::Tab(TabKey {
                    pid: tab.pid,
                    started_ms: tab.started_ms,
                    tab_id: tab.tab_id,
                }),
                source: SignalSource::Browser,
            })
        })
        .collect()
}

/// 信号の源ごとの候補。Slack のログ、マイクの使用、Zoom の会議の窓、録音セッション、拡張機能の通知の順で返す。
pub fn meeting_candidates(
    observation: &Observation,
    own_exe: Option<&str>,
) -> Vec<MeetingCandidate> {
    let active = active_mic_users(observation, own_exe);
    let fallback = observation
        .slack
        .as_ref()
        .is_some_and(SlackView::uses_microphone);
    let mut found = Vec::new();
    if let Some(slack) =
        slack_log_candidate(observation.slack.as_ref(), observation.capture.as_ref())
    {
        found.push(slack);
    }
    found.extend(microphone_candidates(&active, fallback));
    found.extend(zoom_window_candidates(observation));
    found.extend(capture_candidates(observation, own_exe));
    found.extend(browser_candidates(observation));
    found
}

/// 候補に優先を当てて 1 つに決める。
/// 確定根拠のあるデスクトップのアプリ（Slack のログ・マイクの使用・Zoom の会議の窓）をいちばん先にし、
/// 次にブラウザの会議（拡張機能の通知）、最後に録音セッションだけのデスクトップのアプリを選ぶ。
pub fn choose_candidate(candidates: &[MeetingCandidate]) -> Option<MeetingCandidate> {
    candidates
        .iter()
        .copied()
        .find(|candidate| {
            matches!(candidate.identity, MeetingIdentity::Desktop(_))
                && candidate.source != SignalSource::Capture
        })
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|candidate| candidate.source == SignalSource::Browser)
        })
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|candidate| candidate.source == SignalSource::Capture)
        })
}

/// 選んだ候補が、録音セッションだけを根拠にしているか。
/// 同じサービスに録音セッション以外の候補（ConsentStore、Zoom の会議の窓、拡張機能の通知など）があるときは偽。
fn is_capture_only(chosen: MeetingCandidate, candidates: &[MeetingCandidate]) -> bool {
    chosen.source == SignalSource::Capture
        && !candidates.iter().any(|candidate| {
            candidate.service == chosen.service && candidate.source != SignalSource::Capture
        })
}

fn detect_from_candidates(candidates: &[MeetingCandidate]) -> Option<Detection> {
    let chosen = choose_candidate(candidates)?;
    let mut detection = chosen.to_detection();
    detection.capture_only = is_capture_only(chosen, candidates);
    Some(detection)
}

/// いま会議が始まっているかどうか。`own_exe` は自分自身（録音中の Kiroscribe）を除外するためのパス。
pub fn detect(observation: &Observation, own_exe: Option<&str>) -> Option<Detection> {
    detect_from_candidates(&meeting_candidates(observation, own_exe))
}

/// 同じサービスの候補で、始まった会議を続けてよいか。
///
/// デスクトップの会議は、そのアプリの候補（マイクの使用、録音セッション、Slack のログ、Zoom の会議の窓）がある間も続ける。
/// 優先で選んだ候補が同じサービスである間も続ける。
/// ブラウザの会議を、そのタブの候補だけで続ける判定は [`still_active`] が行う。
pub fn same_service_continues(meeting: &Detection, candidates: &[MeetingCandidate]) -> bool {
    let own_app = !meeting.via_browser && desktop_candidate(candidates, meeting.app);
    own_app
        || choose_candidate(candidates).is_some_and(|candidate| candidate.service == meeting.app)
}

/// 始まった会議を、録音セッション以外の候補で続けられるか。
fn non_capture_continues(meeting: &Detection, candidates: &[MeetingCandidate]) -> bool {
    let own_desktop = !meeting.via_browser
        && candidates.iter().any(|candidate| {
            candidate.source != SignalSource::Capture
                && matches!(candidate.identity, MeetingIdentity::Desktop(identity) if identity == meeting.app)
        });
    own_desktop
        || choose_candidate(candidates).is_some_and(|candidate| {
            candidate.source != SignalSource::Capture && candidate.service == meeting.app
        })
}

fn desktop_candidate(candidates: &[MeetingCandidate], app: MeetingApp) -> bool {
    candidates
        .iter()
        .any(|candidate| matches!(candidate.identity, MeetingIdentity::Desktop(identity) if identity == app))
}

fn still_active_in_candidates(found: &[MeetingCandidate], meeting: &Detection) -> bool {
    if meeting.via_browser {
        let Some(tab) = meeting.tab else {
            return false;
        };
        found.iter().any(|candidate| {
            candidate.service == meeting.app
                && matches!(candidate.identity, MeetingIdentity::Tab(key) if key == tab)
        })
    } else {
        desktop_candidate(found, meeting.app)
    }
}

/// 始まった会議が続いているか。
/// ブラウザの会議は、始めたタブの候補（同じサービス）がある間。
/// デスクトップの会議は、そのアプリの候補（マイクの使用、録音セッション、Slack のログ、Zoom の会議の窓）がある間。
pub fn still_active(observation: &Observation, meeting: &Detection, own_exe: Option<&str>) -> bool {
    still_active_in_candidates(&meeting_candidates(observation, own_exe), meeting)
}

/// 段階の短い名前（ログの `phase`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PhaseName {
    Idle,
    Confirming,
    Active,
    Fading,
}

/// 会議の開始・終了を確定するまでの段階（[`MeetingTracker::phase`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 会議は見えていない
    Idle,
    /// 会議が見えていて、開始の確定を待っている
    Confirming(MeetingApp),
    /// 会議が続いている
    Active(MeetingApp),
    /// 会議が見えなくなり、終了の猶予の間
    Fading(MeetingApp),
}

impl Phase {
    /// 段階の短い名前（ログに書く）。
    pub fn name(self) -> PhaseName {
        match self {
            Phase::Idle => PhaseName::Idle,
            Phase::Confirming(_) => PhaseName::Confirming,
            Phase::Active(_) => PhaseName::Active,
            Phase::Fading(_) => PhaseName::Fading,
        }
    }

    pub fn app(self) -> Option<MeetingApp> {
        match self {
            Phase::Idle => None,
            Phase::Confirming(app) | Phase::Active(app) | Phase::Fading(app) => Some(app),
        }
    }
}

/// 判定の結果の種類（[`diagnose`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    /// マイクを使っているアプリがない（Kiroscribe 自身を除く）。拡張機能の会議のタブもない
    NoMicUse,
    /// マイクを使っているのは、会議アプリでもない
    NoMeetingApp,
    /// ブラウザがマイクを使っているが、拡張機能の会議のタブが無い
    NoMeetingTab,
    /// デスクトップの会議アプリがマイクを使っている
    DesktopApp,
    /// Zoom の会議の窓がある（マイクは使っていない）
    ZoomWindow,
    /// 拡張機能が、会議のタブのマイクを数えている
    BrowserTab,
    /// Slack のログが、ハドルへの参加を示している
    SlackLog,
    /// 会議アプリの録音セッションが Active
    CaptureSession,
}

impl Verdict {
    /// 利用者や開発者が読む説明。
    pub fn describe(self) -> &'static str {
        match self {
            Verdict::NoMicUse => "マイクを使っているアプリがない",
            Verdict::NoMeetingApp => "マイクを使っているのは、会議アプリでもない",
            Verdict::NoMeetingTab => "ブラウザがマイクを使っているが、拡張機能の会議のタブが無い",
            Verdict::DesktopApp => "会議アプリがマイクを使っている",
            Verdict::ZoomWindow => "Zoom の会議の窓がある",
            Verdict::BrowserTab => "拡張機能が会議のタブのマイクを数えている",
            Verdict::SlackLog => "Slack のログがハドルへの参加を示している",
            Verdict::CaptureSession => "会議アプリの録音セッションが動作している",
        }
    }
}

/// 1 回分の判定の様子（デバッグ用のログに書く）。なぜ会議とみなした・みなさなかったかを後から調べられるようにする。
/// 窓やタブの題は入れない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    /// いまマイクを使っているアプリ（Kiroscribe 自身を除く）。発生源チェック済みの名前
    pub mic_in_use: Vec<SafeAppName>,
    pub verdict: Verdict,
    /// 会議とみなしたなら、その会議アプリ
    pub app: Option<MeetingApp>,
}

/// 記録やログに残すアプリの名前。
/// 既知の会議アプリ・ブラウザ・診断用の既知プロセス・Kiroscribe 自身・既知パッケージのほか、
/// システムドライブの Program Files・Program Files (x86)・Program Files\WindowsApps 配下、
/// またはストアアプリのパッケージ（既知の発行元 ID 以外は `publisher` に置換）で
/// ASCII 英数字と `.` `_` `-` だけの名前を残し、それ以外は `"other"` を返す。
pub fn app_name(id: &str) -> String {
    safe_app_name(id)
}

/// 判定の様子を調べる（判定そのものは [`detect`] と同じ）。
pub fn diagnose(observation: &Observation, own_exe: Option<&str>) -> Diagnosis {
    let active = active_mic_users(observation, own_exe);
    let mut mic_in_use: Vec<SafeAppName> = active
        .iter()
        .map(|u| SafeAppName::from_raw(&u.id))
        .collect();
    mic_in_use.sort();
    mic_in_use.dedup();
    let mic_browsers = browsers_in_use(&active);
    let found = meeting_candidates(observation, own_exe);
    let (verdict, app) = match choose_candidate(&found) {
        Some(candidate) if candidate.source == SignalSource::SlackLog => {
            (Verdict::SlackLog, Some(candidate.service))
        }
        Some(candidate) if candidate.source == SignalSource::Browser => {
            (Verdict::BrowserTab, Some(candidate.service))
        }
        Some(candidate) if candidate.source == SignalSource::ZoomWindow => {
            (Verdict::ZoomWindow, Some(candidate.service))
        }
        Some(candidate) if candidate.source == SignalSource::Capture => {
            (Verdict::CaptureSession, Some(candidate.service))
        }
        Some(candidate) => (Verdict::DesktopApp, Some(candidate.service)),
        None if active.is_empty() => (Verdict::NoMicUse, None),
        None if mic_browsers.is_empty() => (Verdict::NoMeetingApp, None),
        None => (Verdict::NoMeetingTab, None),
    };
    Diagnosis {
        mic_in_use,
        verdict,
        app,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingEvent {
    /// 会議の開始を確定した。`capture_only` が真のときは、録音セッションだけを根拠にしている。
    Started {
        app: MeetingApp,
        capture_only: bool,
    },
    /// 録音セッションだけを根拠にして始まった会議に、録音セッション以外の根拠が加わった。
    CaptureOnlyCleared(MeetingApp),
    Ended(MeetingApp),
}

impl MeetingEvent {
    /// 通常の根拠で開始を確定した会議。
    pub fn started(app: MeetingApp) -> Self {
        Self::Started {
            app,
            capture_only: false,
        }
    }

    /// 録音セッションだけを根拠に開始を確定した会議。
    pub fn started_capture_only(app: MeetingApp) -> Self {
        Self::Started {
            app,
            capture_only: true,
        }
    }
}

/// 検出結果の揺れを吸収して、会議の開始・終了を確定させる。
///
/// - 開始: 同じ会議が `start_confirm_ms` 続いたら（一瞬マイクを使っただけでは反応しない）
/// - 終了: 会議が見えなくなってから `end_grace_ms` たったら（録音セッションだけを根拠にした会議を
///   録音している間は `capture_only_end_grace_ms`）
/// - 切り替え: 終了の猶予がたたないうちに、別のアプリの会議が `start_confirm_ms` 続いたら、
///   前の会議の終了を知らせ、次の回に新しい会議の開始を知らせる（別の会議を、前の会議の続きにしない）
/// - 未録音の `capture_only` からの切り替え: 録音していない録音セッションだけの会議が続いている間に、
///   別のアプリの録音セッション以外の候補が `start_confirm_ms` 続いたら、前の会議を終えて切り替える（MTG-010）
#[derive(Debug, Clone)]
pub struct MeetingTracker {
    pub start_confirm_ms: i64,
    pub end_grace_ms: i64,
    pub capture_only_end_grace_ms: i64,
    candidate: Option<(Detection, i64)>,
    active: Option<Detection>,
    /// 自動検出でいま録音中の会議アプリ（録音セッションだけを根拠にした会議の 5 分の猶予を当てはめる対象）。
    recording_app: Option<MeetingApp>,
    /// 終了の猶予の起点。
    grace_since_ms: i64,
    /// 時計が戻った回も、会議を検出できたかどうかで段階を区別する。
    fading: bool,
    /// 最後に調べた時刻
    last_tick_ms: i64,
    /// 直前に読み切れた録音セッションと、保持期間の起点。
    last_capture: Option<(CaptureSignal, i64)>,
    /// 直前の [`observe`] が判定に使った録音セッション。
    /// 外側の `None` は、まだ調べていないこと。内側の `None` は、分からないこと。
    judged_capture: Option<Option<CaptureSignal>>,
}

impl Default for MeetingTracker {
    fn default() -> Self {
        Self {
            start_confirm_ms: DEFAULT_START_CONFIRM_MS,
            end_grace_ms: DEFAULT_END_GRACE_MS,
            capture_only_end_grace_ms: CAPTURE_ONLY_END_GRACE_MS,
            candidate: None,
            active: None,
            recording_app: None,
            grace_since_ms: 0,
            fading: false,
            last_tick_ms: 0,
            last_capture: None,
            judged_capture: None,
        }
    }
}

impl MeetingTracker {
    /// 進行中の会議。
    pub fn active(&self) -> Option<Detection> {
        self.active
    }

    /// 自動検出（録音前の確認で「録音する」を選んだ場合を含む）でいま録音中の会議アプリ。
    pub fn recording_app(&self) -> Option<MeetingApp> {
        self.recording_app
    }

    /// 自動検出（録音前の確認で「録音する」を選んだ場合を含む）でいま録音中の会議アプリを設定する。
    /// 録音セッションだけを根拠にした会議の 5 分の終了猶予は、この会議を録音している間だけ当てはめる。
    pub fn set_recording_app(&mut self, app: Option<MeetingApp>) {
        self.recording_app = app;
    }

    fn grace_for(&self, active: Detection) -> i64 {
        if active.capture_only && self.recording_app == Some(active.app) {
            self.capture_only_end_grace_ms
        } else {
            self.end_grace_ms
        }
    }

    /// 進行中の会議に当てはまる終了の猶予（進行中がなければ通常の猶予）。
    pub fn active_end_grace_ms(&self) -> i64 {
        self.active
            .map_or(self.end_grace_ms, |active| self.grace_for(active))
    }

    fn adjust_timer_starts(&mut self, adjust: impl Fn(i64) -> i64) {
        if self.active.is_some() {
            self.grace_since_ms = adjust(self.grace_since_ms);
        }
        if let Some((_, since)) = &mut self.candidate {
            *since = adjust(*since);
        }
        if let Some((_, since)) = &mut self.last_capture {
            *since = adjust(*since);
        }
    }

    /// 時計が戻る直前の時刻がない記録では、従来どおり各起点を再生時刻にそろえる。
    pub(crate) fn restart_legacy_replay_timers(&mut self, now_ms: i64) {
        self.adjust_timer_starts(|_| now_ms);
        self.last_tick_ms = now_ms;
    }

    /// 実行中は単調時計で判定し、記録の再生では記録した時刻を使う。
    pub fn tick_live(
        &mut self,
        detected: Option<Detection>,
        continuing: bool,
        now: Moment,
    ) -> Option<MeetingEvent> {
        self.tick(detected, continuing, now.ticks)
    }

    pub fn observe_live(
        &mut self,
        observation: &Observation,
        own_exe: Option<&str>,
        now: Moment,
    ) -> Option<MeetingEvent> {
        self.observe(observation, own_exe, now.ticks)
    }

    pub fn slack_capture_active_live(
        &mut self,
        capture: Option<&CaptureSignal>,
        now: Moment,
    ) -> bool {
        self.slack_capture_active(capture, now.ticks)
    }

    pub fn confirming_ms(&self, now: Moment) -> Option<i64> {
        self.confirming_since()
            .map(|since| now.ticks.saturating_sub(since))
    }

    /// 記録の再生で時刻が戻った場合は、各起点を同じだけ戻す。
    fn update_clock(&mut self, now_ms: i64) {
        if now_ms < self.last_tick_ms {
            let rollback = self.last_tick_ms.abs_diff(now_ms);
            self.adjust_timer_starts(|since| since.saturating_sub_unsigned(rollback));
        }
        self.last_tick_ms = now_ms;
        // 期限切れの一覧は、時計が戻っても再利用しない。
        if let Some((_, since)) = &self.last_capture {
            if now_ms.saturating_sub(*since) > CAPTURE_HOLD_MS {
                self.last_capture = None;
            }
        }
    }

    /// `detected` はいま検出した会議、`continuing` は進行中の会議がまだ続いているか。
    /// 観測から呼ぶときは、[`still_active`] と [`same_service_continues`] のどちらが真でも真にする。
    pub fn tick(
        &mut self,
        detected: Option<Detection>,
        continuing: bool,
        now_ms: i64,
    ) -> Option<MeetingEvent> {
        self.update_clock(now_ms);
        self.tick_inner(detected, continuing, false, now_ms)
    }

    fn tick_inner(
        &mut self,
        detected: Option<Detection>,
        continuing: bool,
        non_capture_confirmed: bool,
        now_ms: i64,
    ) -> Option<MeetingEvent> {
        self.fading = false;
        if let Some(active) = self.active {
            // 進行中の会議が続いている（同じアプリの会議がまた見えたときも、続きとみなす）。
            // その間に別の会議が見えても、原則として新しい会議の開始にはしない。
            // ただし、録音していない capture_only の会議が続いているあいだに、
            // 別のアプリの録音セッション以外の候補が start_confirm_ms 続いたら切り替える
            if continuing || detected.is_some_and(|detection| detection.app == active.app) {
                let cleared = active.capture_only
                    && (non_capture_confirmed
                        || detected.is_some_and(|detection| {
                            detection.app == active.app && !detection.capture_only
                        }));
                if cleared {
                    if let Some(current) = self.active.as_mut() {
                        current.capture_only = false;
                    }
                }
                self.grace_since_ms = now_ms;
                if cleared {
                    self.candidate = None;
                    return Some(MeetingEvent::CaptureOnlyCleared(active.app));
                }
                let preempt = active.capture_only
                    && self.recording_app != Some(active.app)
                    && detected.is_some_and(|detection| {
                        detection.app != active.app && !detection.capture_only
                    });
                if preempt {
                    if let Some(detection) = detected {
                        match self.candidate {
                            Some((candidate, since)) if candidate.app == detection.app => {
                                if now_ms.saturating_sub(since) >= self.start_confirm_ms {
                                    self.active = None;
                                    return Some(MeetingEvent::Ended(active.app));
                                }
                            }
                            _ => self.candidate = Some((detection, now_ms)),
                        }
                    }
                } else {
                    self.candidate = None;
                }
                return None;
            }
            // 進行中の会議は見えなくなっている。その間に別のアプリの会議が続けて見えたら、前の会議を終わらせる
            // （新しい会議の開始は、候補を持ったまま、次の回に知らせる）
            match (detected, self.candidate) {
                (Some(detection), Some((candidate, since))) if candidate.app == detection.app => {
                    if now_ms.saturating_sub(since) >= self.start_confirm_ms {
                        self.active = None;
                        if self.recording_app == Some(active.app) {
                            self.recording_app = None;
                        }
                        return Some(MeetingEvent::Ended(active.app));
                    }
                }
                (Some(detection), _) => self.candidate = Some((detection, now_ms)),
                (None, _) => self.candidate = None,
            }
            if now_ms.saturating_sub(self.grace_since_ms) >= self.grace_for(active) {
                self.active = None;
                if self.recording_app == Some(active.app) {
                    self.recording_app = None;
                }
                return Some(MeetingEvent::Ended(active.app));
            }
            self.fading = true;
            return None;
        }

        match detected {
            Some(detection) => match self.candidate {
                Some((candidate, since)) if candidate.app == detection.app => {
                    if now_ms.saturating_sub(since) >= self.start_confirm_ms {
                        self.active = Some(detection);
                        self.grace_since_ms = now_ms;
                        self.candidate = None;
                        return Some(MeetingEvent::Started {
                            app: detection.app,
                            capture_only: detection.capture_only,
                        });
                    }
                    None
                }
                _ => {
                    self.candidate = Some((detection, now_ms));
                    None
                }
            },
            None => {
                self.candidate = None;
                None
            }
        }
    }

    /// 開始の確定を待っているなら、待ち始めた時刻（デバッグ用のログに書く）。
    pub fn confirming_since(&self) -> Option<i64> {
        match (self.active, self.candidate) {
            (None, Some((_, since))) => Some(since),
            _ => None,
        }
    }

    /// いまの段階（デバッグ用のログに書く）。
    pub fn phase(&self) -> Phase {
        match (self.active, self.candidate) {
            (Some(active), _) if self.fading => Phase::Fading(active.app),
            (Some(active), _) => Phase::Active(active.app),
            (None, Some((candidate, _))) => Phase::Confirming(candidate.app),
            (None, None) => Phase::Idle,
        }
    }

    /// 観測から候補を作り、優先で 1 つに決めてから、開始・終了の確定を進める。
    /// 続いているかは、始めた会議の信号（[`still_active`]）か、同じサービスの候補（[`same_service_continues`]）。
    /// 録音セッションの一覧が読めないときは、直前に読めた一覧で判定し、会議が無いとはみなさない。
    pub fn observe(
        &mut self,
        observation: &Observation,
        own_exe: Option<&str>,
        now_ms: i64,
    ) -> Option<MeetingEvent> {
        let decided = self.capture_for_detection(observation.capture.clone(), now_ms);
        self.judged_capture = Some(decided.clone());
        let owned;
        let observation = if decided == observation.capture {
            observation
        } else {
            owned = Observation {
                capture: decided,
                ..observation.clone()
            };
            &owned
        };
        let found = meeting_candidates(observation, own_exe);
        let detected = detect_from_candidates(&found);
        let continuing = self.active.is_some_and(|active| {
            // 参加中の専用ログを外した後だけ、録音セッションでハドルを継続する。
            let slack_audio = active.app == MeetingApp::SlackHuddle
                && observation.slack.as_ref().is_some_and(|view| {
                    view.removed_huddle
                        && matches!(
                            view.reason,
                            Some(SlackFallbackReason::MicWhileIdle | SlackFallbackReason::NotFound)
                        )
                })
                && slack_exe_capture_active(observation.capture.as_ref());
            slack_audio
                || still_active_in_candidates(&found, &active)
                || same_service_continues(&active, &found)
        });
        let non_capture_confirmed = self
            .active
            .is_some_and(|active| active.capture_only && non_capture_continues(&active, &found));
        self.tick_inner(detected, continuing, non_capture_confirmed, now_ms)
    }

    /// ログの理由を、判定に使った録音セッションに合わせる。
    /// まだ [`observe`] していないときは、渡された様子をそのまま返す。
    pub fn judged<'a>(&self, observation: &'a Observation) -> Cow<'a, Observation> {
        let Some(decided) = &self.judged_capture else {
            return Cow::Borrowed(observation);
        };
        if decided == &observation.capture {
            return Cow::Borrowed(observation);
        }
        Cow::Owned(Observation {
            capture: decided.clone(),
            ..observation.clone()
        })
    }

    /// Slack のログの判定に渡す、slack.exe の録音セッションが Active か。
    ///
    /// 同じ回の [`observe`] と同じく、[`CAPTURE_HOLD_MS`] の保持を当てはめた一覧で決める。
    pub fn slack_capture_active(&mut self, capture: Option<&CaptureSignal>, now_ms: i64) -> bool {
        slack_exe_capture_active(
            self.capture_for_detection(capture.cloned(), now_ms)
                .as_ref(),
        )
    }

    /// 判定に使う録音セッション。
    ///
    /// 読み切れた一覧は覚え、その時刻から [`CAPTURE_HOLD_MS`] まで、
    /// 失敗と読み残しの代わりに使う。そのあいだは、終了の判定に使わない。
    /// 期限を過ぎたら、古い一覧は使わない（分からない）。
    /// 読み残しのうち、今回 Active と読めた名前だけは、期限のあとでも開始と続きに使う。
    fn capture_for_detection(
        &mut self,
        incoming: Option<CaptureSignal>,
        now_ms: i64,
    ) -> Option<CaptureSignal> {
        self.update_clock(now_ms);
        let incoming = incoming?;
        if incoming.opened && incoming.complete {
            self.last_capture = Some((incoming.clone(), now_ms));
            return Some(incoming);
        }
        let held = self.last_capture.as_ref().map(|(capture, _)| capture);
        if !incoming.opened {
            return held.cloned();
        }
        Some(hold_capture(held, &incoming))
    }
}

/// 現在のマイク使用状況とウィンドウを調べる。Windows 以外では何も検出しない。
pub fn observe() -> Observation {
    observe_detailed().0
}

/// 現在のマイク使用状況とウィンドウを調べ、マイクの使用状況の記録の生の値（デバッグ用のログに書く）も返す。
/// Windows 以外では、何も検出せず、記録もない（`None`）。
pub fn observe_detailed() -> (Observation, Option<crate::mic_store::MicStore>) {
    #[cfg(windows)]
    {
        let (observation, store) = windows_observer::observe_detailed();
        (observation, Some(store))
    }
    #[cfg(not(windows))]
    {
        (Observation::default(), None)
    }
}

#[cfg(windows)]
pub mod windows_observer {
    use std::collections::HashMap;

    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    use super::{exe_name, MicUser, Observation};
    use crate::mic_store::{MicEntry, MicStore};

    pub const CONSENT_STORE: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";

    /// 記録 1 件の生の値を読む。
    fn entry(id: String, key: &RegKey) -> MicEntry {
        MicEntry {
            id,
            last_start: key.get_value("LastUsedTimeStart").unwrap_or(0),
            last_stop: key.get_value("LastUsedTimeStop").ok(),
        }
    }

    /// `root\path` 以下のマイク使用記録を、生の値のまま読む（テストでは別のキーを渡す）。
    pub fn read_mic_store(root: &RegKey, path: &str) -> MicStore {
        let Ok(base) = root.open_subkey(path) else {
            return MicStore::default();
        };
        let mut entries = Vec::new();
        for name in base.enum_keys().flatten() {
            let Ok(key) = base.open_subkey(&name) else {
                continue;
            };
            if name.eq_ignore_ascii_case("NonPackaged") {
                // 通常のデスクトップアプリ。キー名はパスの「\」を「#」に置き換えたもの
                for app in key.enum_keys().flatten() {
                    if let Ok(app_key) = key.open_subkey(&app) {
                        entries.push(entry(app.replace('#', "\\"), &app_key));
                    }
                }
            } else {
                entries.push(entry(name, &key));
            }
        }
        MicStore {
            opened: true,
            entries,
        }
    }

    /// `root\path` 以下のマイク使用記録を読む（テストでは別のキーを渡す）。
    /// 使用中は、使用を始めていて、終了の時刻が 0 のまま（[`MicEntry::in_use`]）。
    pub fn read_mic_users(root: &RegKey, path: &str) -> Vec<MicUser> {
        read_mic_store(root, path)
            .entries
            .into_iter()
            .map(|entry| MicUser {
                in_use: entry.in_use(),
                id: entry.id,
            })
            .collect()
    }

    /// プロセスの実行ファイルのフルパスを返す（ログには直接書かず、呼び出し側で [`super::safe_app_name`] を通す）。
    pub(crate) fn process_image_path(pid: u32, cache: &mut HashMap<u32, String>) -> String {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        if let Some(path) = cache.get(&pid) {
            return path.clone();
        }
        struct Opened(HANDLE);
        impl Drop for Opened {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { CloseHandle(self.0) };
                }
            }
        }
        let mut path = String::new();
        unsafe {
            let opened = Opened(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
            if !opened.0.is_null() {
                let mut buf = [0u16; 1024];
                let mut size = buf.len() as u32;
                if QueryFullProcessImageNameW(
                    opened.0,
                    PROCESS_NAME_WIN32,
                    buf.as_mut_ptr(),
                    &mut size,
                ) != 0
                {
                    let n = (size as usize).min(buf.len());
                    path = String::from_utf16_lossy(&buf[..n]);
                }
            }
        }
        cache.insert(pid, path.clone());
        path
    }

    pub(crate) fn process_exe(pid: u32, cache: &mut HashMap<u32, String>) -> String {
        exe_name(&process_image_path(pid, cache))
    }

    struct ListedWindow {
        pid: u32,
        class: String,
    }

    fn utf16_prefix(buf: &[u16], len: i32) -> String {
        let n = (len.max(0) as usize).min(buf.len());
        let end = buf[..n].iter().position(|unit| *unit == 0).unwrap_or(n);
        String::from_utf16_lossy(&buf[..end])
    }

    unsafe extern "system" fn collect_window(
        hwnd: windows_sys::Win32::Foundation::HWND,
        lparam: windows_sys::Win32::Foundation::LPARAM,
    ) -> windows_sys::core::BOOL {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClassNameW, GetWindowThreadProcessId, IsWindowVisible,
        };
        // 最小化の窓は WS_VISIBLE のままなので含む。見えない窓は含めない。題は読まない。
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        let class = utf16_prefix(&class_buf, class_len);
        if !super::is_zoom_meeting_window_class(&class) {
            return 1;
        }
        let collect = &mut *(lparam as *mut Vec<ListedWindow>);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        collect.push(ListedWindow { pid, class });
        1
    }

    /// 見えているトップレベル窓のクラス名だけを調べ、zoom.exe の会議の窓があるかを返す。題は読まない。
    fn scan_zoom_meeting_window() -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;
        let mut collect: Vec<ListedWindow> = Vec::new();
        unsafe {
            EnumWindows(
                Some(collect_window),
                &mut collect as *mut Vec<ListedWindow> as isize,
            );
        }
        let mut cache = HashMap::new();
        let described: Vec<(String, String)> = collect
            .into_iter()
            .map(|row: ListedWindow| (process_exe(row.pid, &mut cache), row.class))
            .collect();
        super::has_zoom_meeting_window(
            described
                .iter()
                .map(|(exe, class)| (exe.as_str(), class.as_str(), true)),
        )
    }

    pub fn observe() -> Observation {
        observe_detailed().0
    }

    pub fn observe_detailed() -> (Observation, MicStore) {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let store = read_mic_store(&hkcu, CONSENT_STORE);
        let mic_users: Vec<MicUser> = store
            .entries
            .iter()
            .map(|entry| MicUser {
                id: entry.id.clone(),
                in_use: entry.in_use(),
            })
            .collect();
        // 会議の窓のクラス名だけを読む。題は読まない。
        let zoom_meeting_window = scan_zoom_meeting_window();
        (
            Observation {
                mic_users,
                slack: None,
                zoom_meeting_window,
                browser: None,
                at_ms: 0,
                capture: None,
            },
            store,
        )
    }

    /// レジストリの `Value` を、ログに書いてよい語にする。
    pub fn consent_token(root: &RegKey, path: &str) -> crate::mic_store::ConsentToken {
        use std::io::ErrorKind;

        use crate::mic_store::ConsentToken;

        let sub = match root.open_subkey(path) {
            Ok(sub) => sub,
            Err(err) if err.kind() == ErrorKind::NotFound => return ConsentToken::Absent,
            Err(_) => return ConsentToken::Unreadable,
        };
        match sub.get_value::<String, _>("Value") {
            Ok(text) => ConsentToken::parse(&text),
            Err(err) if err.kind() == ErrorKind::NotFound => ConsentToken::Absent,
            Err(_) => ConsentToken::Other,
        }
    }

    /// HKCU と HKLM の、マイクそのものと NonPackaged の許可。
    pub fn read_mic_consent() -> crate::mic_store::MicConsent {
        use winreg::enums::HKEY_LOCAL_MACHINE;

        use crate::mic_store::MicConsent;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let non_packaged = format!(r"{CONSENT_STORE}\NonPackaged");
        MicConsent {
            hkcu: consent_token(&hkcu, CONSENT_STORE),
            hkcu_non_packaged: consent_token(&hkcu, &non_packaged),
            hklm: consent_token(&hklm, CONSENT_STORE),
            hklm_non_packaged: consent_token(&hklm, &non_packaged),
        }
    }

    #[cfg(test)]
    mod tests {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        use super::*;

        /// 本物と同じ形のキーをテスト用の場所に作って読む。デバッグ用のログに書く生の値（Stop の値と、開けたか）も読める
        // [MTG-020][LOG-030][LOG-036]
        #[test]
        fn reads_consent_store_layout() {
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let path = format!(
                r"Software\Kiroscribe-test-{}\microphone",
                std::process::id()
            );
            // 失敗したときも、テスト用のキーを残さない。
            struct RemoveKey<'a> {
                root: &'a RegKey,
                parent: String,
            }
            impl Drop for RemoveKey<'_> {
                fn drop(&mut self) {
                    let _ = self.root.delete_subkey_all(&self.parent);
                }
            }
            let _remove = RemoveKey {
                root: &hkcu,
                parent: path.rsplit_once('\\').unwrap().0.to_string(),
            };
            let (base, _) = hkcu.create_subkey(&path).unwrap();
            base.set_value("Value", &"Allow").unwrap();
            let (np, _) = base.create_subkey("NonPackaged").unwrap();
            np.set_value("Value", &"Deny").unwrap();
            let (slack, _) = np
                .create_subkey(r"C:#Users#me#AppData#Local#slack#slack.exe")
                .unwrap();
            slack
                .set_value("LastUsedTimeStart", &133_000_000_000_000_000u64)
                .unwrap();
            slack.set_value("LastUsedTimeStop", &0u64).unwrap();
            let (chrome, _) = np
                .create_subkey(r"C:#Program Files#Google#Chrome#Application#chrome.exe")
                .unwrap();
            chrome
                .set_value("LastUsedTimeStart", &133_000_000_000_000_000u64)
                .unwrap();
            chrome
                .set_value("LastUsedTimeStop", &133_000_000_000_100_000u64)
                .unwrap();
            let (teams, _) = base.create_subkey("MSTeams_8wekyb3d8bbwe").unwrap();
            teams
                .set_value("LastUsedTimeStart", &133_000_000_000_000_000u64)
                .unwrap();
            teams.set_value("LastUsedTimeStop", &0u64).unwrap();

            let mut users = read_mic_users(&hkcu, &path);
            users.sort_by(|a, b| a.id.cmp(&b.id));
            let store = read_mic_store(&hkcu, &path);
            assert_eq!(
                consent_token(&hkcu, &path),
                crate::mic_store::ConsentToken::Allow
            );
            assert_eq!(
                consent_token(&hkcu, &format!(r"{path}\NonPackaged")),
                crate::mic_store::ConsentToken::Deny
            );
            assert_eq!(
                consent_token(&hkcu, &format!(r"{path}\missing")),
                crate::mic_store::ConsentToken::Absent
            );
            hkcu.delete_subkey_all(path.rsplit_once('\\').unwrap().0)
                .unwrap();
            assert!(store.opened);
            let chrome_entry = store
                .entries
                .iter()
                .find(|e| e.id.ends_with("chrome.exe"))
                .unwrap();
            assert_eq!(chrome_entry.last_stop, Some(133_000_000_000_100_000));
            assert!(!read_mic_store(&hkcu, &path).opened, "消したキーは開けない");

            assert_eq!(users.len(), 3);
            let slack = users.iter().find(|u| u.id.ends_with("slack.exe")).unwrap();
            assert_eq!(slack.id, r"C:\Users\me\AppData\Local\slack\slack.exe");
            assert!(slack.in_use);
            assert!(
                !users
                    .iter()
                    .find(|u| u.id.ends_with("chrome.exe"))
                    .unwrap()
                    .in_use
            );
            assert!(
                users
                    .iter()
                    .find(|u| u.id.starts_with("MSTeams"))
                    .unwrap()
                    .in_use
            );
        }

        // [MTG-020]
        #[test]
        fn observe_does_not_fail() {
            // 実際のレジストリと、Zoom の会議の窓のクラス名を読んでもパニックしない。題は読まない。
            let _ = observe();
            let _ = read_mic_consent();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mic(id: &str, in_use: bool) -> MicUser {
        MicUser {
            id: id.into(),
            in_use,
        }
    }

    const CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
    const STARTED_AT: &str = "2026-11-29T00:00:00.000Z";

    fn app(d: Option<Detection>) -> Option<MeetingApp> {
        d.map(|d| d.app)
    }

    fn tab_key() -> TabKey {
        TabKey {
            pid: 7,
            started_ms: crate::browser_signals::parse_time(STARTED_AT).unwrap(),
            tab_id: 3,
        }
    }

    fn found(app: MeetingApp, via_browser: bool) -> Option<Detection> {
        Some(if via_browser {
            Detection::in_browser(app, tab_key())
        } else {
            Detection::desktop(app)
        })
    }

    fn browser_tab(host: &str, mic_count: u64) -> Observation {
        use crate::browser_signals::{
            BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView,
        };
        Observation {
            at_ms: 1_000,
            browser: Some(BrowserView {
                processes: vec![BrowserProcessSnap {
                    exe: "zen.exe".into(),
                    pid: 7,
                    started_at: STARTED_AT.into(),
                    ended: false,
                    hello_version: Some("0.4.3".into()),
                    tabs: vec![BrowserTabSnap {
                        tab_id: 3,
                        frames: vec![BrowserFrameSnap {
                            frame_id: 0,
                            host: host.into(),
                            mic_count,
                            connection_count: 1,
                            notified_at_ms: 1_000,
                        }],
                    }],
                }],
            }),
            ..Observation::default()
        }
    }

    /// ログの `phase` に書く文字列は、値ごとに決まっている。読み取りでは、この一覧に無い文字列を受け付けない。
    // [LOG-028]
    #[test]
    fn phase_name_strings_are_fixed() {
        // `PhaseName` に値を足すと、この `match` が網羅でなくなり、テストのコンパイルが失敗する。
        let text_and_next = |phase: PhaseName| match phase {
            PhaseName::Idle => ("idle", Some(PhaseName::Confirming)),
            PhaseName::Confirming => ("confirming", Some(PhaseName::Active)),
            PhaseName::Active => ("active", Some(PhaseName::Fading)),
            PhaseName::Fading => ("fading", None),
        };
        for phase in std::iter::successors(Some(PhaseName::Idle), |phase| text_and_next(*phase).1) {
            let text = text_and_next(phase).0;
            assert_eq!(
                serde_json::to_value(phase).unwrap(),
                serde_json::json!(text)
            );
            assert_eq!(
                serde_json::from_value::<PhaseName>(serde_json::json!(text)).unwrap(),
                phase
            );
        }
        assert!(serde_json::from_value::<PhaseName>(serde_json::json!("Idle")).is_err());
    }

    /// 判定の様子: なぜ会議とみなさなかったかを、理由の種類と、マイクを使っているアプリの名前で分かるようにする。
    /// フルパス（利用者の名前を含む）とウィンドウのタイトルは入れない。
    // [LOG-025][LOG-027][LOG-029]
    #[test]
    fn diagnosis_tells_why_a_meeting_was_or_was_not_detected() {
        let own = r"C:\Users\山田\AppData\Local\Kiroscribe\kiroscribe.exe";
        let none = diagnose(
            &Observation {
                mic_users: vec![mic(own, true)],
                ..Observation::default()
            },
            Some(own),
        );
        assert_eq!(none.verdict, Verdict::NoMicUse);
        assert!(none.mic_in_use.is_empty(), "Kiroscribe 自身は入れない");

        let other = diagnose(
            &Observation {
                mic_users: vec![mic(r"C:\Users\山田\Apps\Audacity.exe", true)],
                ..Observation::default()
            },
            None,
        );
        assert_eq!(other.verdict, Verdict::NoMeetingApp);
        assert_eq!(other.mic_in_use, vec!["other"]);

        let tabs = Observation {
            mic_users: vec![mic(CHROME, true)],
            ..Observation::default()
        };
        let no_tab = diagnose(&tabs, None);
        assert_eq!(no_tab.verdict, Verdict::NoMeetingTab);
        assert_eq!(
            no_tab.verdict.describe(),
            "ブラウザがマイクを使っているが、拡張機能の会議のタブが無い"
        );
        assert_eq!(no_tab.app, None);
        assert!(!format!("{no_tab:?}").contains("Gmail"), "題は入れない");

        let mut meet = browser_tab("meet.google.com", 1);
        meet.mic_users = vec![mic(CHROME, true)];
        let found = diagnose(&meet, None);
        assert_eq!(
            (found.verdict, found.app),
            (Verdict::BrowserTab, Some(MeetingApp::GoogleMeet))
        );
        assert_eq!(
            found.verdict.describe(),
            "拡張機能が会議のタブのマイクを数えている"
        );

        let slack_mic = diagnose(
            &Observation {
                mic_users: vec![mic("com.tinyspeck.slackdesktop_8yrtsj140pw4g", true)],
                ..Observation::default()
            },
            None,
        );
        assert_eq!(
            (slack_mic.verdict, slack_mic.app),
            (Verdict::NoMeetingApp, None),
            "ログの信号が無い Slack のマイク使用は、会議にしない"
        );
        assert_eq!(
            slack_mic.mic_in_use,
            vec!["com.tinyspeck.slackdesktop_package".to_string()]
        );

        let mut fallback = Observation {
            mic_users: vec![mic("com.tinyspeck.slackdesktop_8yrtsj140pw4g", true)],
            slack: Some(crate::slack_log::SlackView::microphone(
                crate::slack_log::SlackFallbackReason::NotFound,
            )),
            ..Observation::default()
        };
        let by_mic = diagnose(&fallback, None);
        assert_eq!(
            (by_mic.verdict, by_mic.app),
            (Verdict::DesktopApp, Some(MeetingApp::SlackHuddle))
        );
        fallback.slack = Some(
            crate::slack_log::SlackView::log_room(
                crate::slack_log::SlackLineKind::Join,
                "[11/28/26, 13:22:33:760]",
                true,
            )
            .with_huddle_state("STARTED"),
        );
        fallback.mic_users.clear();
        let by_log = diagnose(&fallback, None);
        assert_eq!(
            (by_log.verdict, by_log.app),
            (Verdict::SlackLog, Some(MeetingApp::SlackHuddle))
        );
        assert_eq!(
            by_log.verdict.describe(),
            "Slack のログがハドルへの参加を示している"
        );
        assert!(!format!("{by_log:?}").contains("channelId"));

        let mut zoom_window = Observation::default();
        zoom_window.zoom_meeting_window = true;
        let by_window = diagnose(&zoom_window, None);
        assert_eq!(
            (by_window.verdict, by_window.app),
            (Verdict::ZoomWindow, Some(MeetingApp::Zoom))
        );
        assert_eq!(by_window.verdict.describe(), "Zoom の会議の窓がある");
        assert!(by_window.mic_in_use.is_empty());
    }

    /// 開始の確定待ち・続いている・猶予の間を、段階として読める。
    // [LOG-028]
    #[test]
    fn tracker_phase_follows_the_detection() {
        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.phase(), Phase::Idle);
        tracker.tick(found(MeetingApp::Zoom, false), false, 0);
        assert_eq!(tracker.phase(), Phase::Confirming(MeetingApp::Zoom));
        tracker.tick(found(MeetingApp::Zoom, false), false, 4_000);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Zoom));
        tracker.tick(None, false, 6_000);
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::Zoom));
        assert_eq!(serde_json::json!(tracker.phase().name()), "fading");
        tracker.tick(None, true, 8_000);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Zoom));
    }

    // [MTG-055][MTG-056][MTG-052][MTG-092]
    #[test]
    fn desktop_apps_using_mic_are_meetings() {
        let obs = |id: &str| Observation {
            mic_users: vec![mic(id, true)],
            ..Observation::default()
        };
        assert_eq!(
            detect(&obs(r"C:\Users\me\AppData\Local\slack\slack.exe"), None),
            None,
            "Slack のマイク使用だけでは会議にしない"
        );
        let mut slack = obs(r"C:\Users\me\AppData\Local\slack\slack.exe");
        slack.slack = Some(crate::slack_log::SlackView::microphone(
            crate::slack_log::SlackFallbackReason::NotFound,
        ));
        assert_eq!(
            detect(&slack, None),
            found(MeetingApp::SlackHuddle, false),
            "ログが無いときはマイクの使用で判定する"
        );
        assert_eq!(
            app(detect(
                &obs(r"C:\Users\me\AppData\Roaming\Zoom\bin\Zoom.exe"),
                None
            )),
            Some(MeetingApp::Zoom)
        );
        assert_eq!(
            app(detect(&obs("MSTeams_8wekyb3d8bbwe"), None)),
            Some(MeetingApp::Teams)
        );
        assert_eq!(
            detect(
                &obs(r"C:\Users\me\AppData\Local\Discord\app-1.0.9187\Discord.exe"),
                None
            ),
            found(MeetingApp::Discord, false)
        );
        assert_eq!(
            app(detect(
                &obs(r"C:\Users\me\AppData\Local\DiscordPTB\app-1.0.1100\DiscordPTB.exe"),
                None
            )),
            Some(MeetingApp::Discord)
        );
        assert_eq!(
            detect(&obs(r"C:\Program Files\Audacity\Audacity.exe"), None),
            None,
            "会議アプリ以外は無視"
        );
        for ignored in [
            r"C:\Users\me\AppData\Local\slack\update.exe",
            r"C:\Users\me\AppData\Local\Microsoft\Teams\ms-teamsupdate.exe",
            r"C:\Users\me\AppData\Local\Microsoft\Teams\msteams_autostarter.exe",
            r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application\msedgewebview2.exe",
            r"C:\Users\me\AppData\Roaming\Zoom\bin\zcscpthost.exe",
            "Slack_",
            "MSTeams",
        ] {
            assert_eq!(detect(&obs(ignored), None), None, "{ignored}");
        }
    }

    // [MTG-055]
    #[test]
    fn apps_not_using_mic_now_are_ignored() {
        let obs = Observation {
            mic_users: vec![mic(r"C:\slack\slack.exe", false)],
            ..Observation::default()
        };
        assert_eq!(detect(&obs, None), None);
    }

    /// 拡張機能のタブのマイクで会議にし、マイクだけでは会議にしない。
    // [MTG-046][MTG-048]
    #[test]
    fn browser_meetings_come_from_extension_tabs() {
        assert_eq!(
            detect(&browser_tab("meet.google.com", 1), None),
            found(MeetingApp::GoogleMeet, true)
        );
        assert_eq!(
            app(detect(&browser_tab("app.slack.com", 1), None)),
            Some(MeetingApp::SlackHuddle)
        );
        assert_eq!(
            app(detect(&browser_tab("discord.com", 1), None)),
            Some(MeetingApp::Discord)
        );
        assert_eq!(
            app(detect(&browser_tab("teams.live.com", 1), None)),
            Some(MeetingApp::Teams)
        );
        assert_eq!(
            app(detect(&browser_tab("app.zoom.us", 1), None)),
            Some(MeetingApp::Zoom)
        );
        assert_eq!(
            detect(&browser_tab("meet.google.com", 0), None),
            None,
            "マイクの数が 0 なら会議にしない"
        );
        let mic_only = Observation {
            mic_users: vec![mic(CHROME, true)],
            ..Observation::default()
        };
        assert_eq!(
            detect(&mic_only, None),
            None,
            "拡張機能が無いブラウザのマイク使用は会議にしない"
        );
    }

    // [MTG-005]
    #[test]
    fn own_process_is_excluded() {
        let own = r"C:\Users\me\AppData\Local\Kiroscribe\kiroscribe.exe";
        let obs = Observation {
            mic_users: vec![mic(own, true), mic(CHROME, true)],
            ..Observation::default()
        };
        assert_eq!(detect(&obs, Some(own)), None);
        let obs = Observation {
            mic_users: vec![mic(own, true), mic(r"C:\slack\slack.exe", true)],
            slack: Some(crate::slack_log::SlackView::microphone(
                crate::slack_log::SlackFallbackReason::NotFound,
            )),
            ..Observation::default()
        };
        assert_eq!(
            app(detect(&obs, Some(&own.to_uppercase()))),
            Some(MeetingApp::SlackHuddle)
        );
    }

    /// ブラウザの会議は、そのタブの候補がある間だけ続く。ブラウザがマイクを使っているだけでは続かない。
    // [MTG-085][MTG-087]
    #[test]
    fn a_browser_meeting_continues_only_while_that_tab_is_a_candidate() {
        let meet = Detection::in_browser(MeetingApp::GoogleMeet, tab_key());
        let active = browser_tab("meet.google.com", 1);
        assert!(still_active(&active, &meet, None));
        let mic_only = Observation {
            mic_users: vec![mic(CHROME, true)],
            ..Observation::default()
        };
        assert!(
            !still_active(&mic_only, &meet, None),
            "ブラウザのマイクだけでは続けない"
        );
        let other = browser_tab("teams.microsoft.com", 1);
        assert!(
            !still_active(&other, &meet, None),
            "同じタブでもサービスが違えば続けない"
        );
        assert_eq!(detect(&other, None).map(|d| d.app), Some(MeetingApp::Teams));
    }

    // [MTG-041]
    #[test]
    fn desktop_meeting_continues_only_while_that_app_has_a_candidate() {
        let zoom = Detection::desktop(MeetingApp::Zoom);
        let obs = |zoom_in_use: bool| Observation {
            mic_users: vec![mic(r"C:\Zoom\bin\Zoom.exe", zoom_in_use), mic(CHROME, true)],
            ..Observation::default()
        };
        assert!(still_active(&obs(true), &zoom, None));
        assert!(
            !still_active(&obs(false), &zoom, None),
            "ブラウザがマイクを使っていても Zoom の会議は終わり"
        );
    }

    // [MTG-007][MTG-008][MTG-046]
    #[test]
    fn tracker_follows_observations_end_to_end() {
        let mut t = MeetingTracker::default();
        let in_meet = browser_tab("meet.google.com", 1);
        let left = browser_tab("meet.google.com", 0);
        assert_eq!(t.observe(&in_meet, None, 0), None);
        assert_eq!(
            t.observe(&in_meet, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::GoogleMeet))
        );
        assert_eq!(t.observe(&in_meet, None, 10_000), None);
        assert_eq!(t.observe(&left, None, 12_000), None);
        assert_eq!(
            t.observe(&left, None, 32_000),
            Some(MeetingEvent::Ended(MeetingApp::GoogleMeet))
        );
    }

    // [MTG-007]
    #[test]
    fn tracker_confirms_start_after_a_few_seconds() {
        let mut t = MeetingTracker::default();
        let meet = found(MeetingApp::GoogleMeet, true);
        assert_eq!(t.tick(meet, false, 0), None);
        assert_eq!(t.tick(meet, false, 2_000), None);
        assert_eq!(
            t.tick(meet, false, 4_000),
            Some(MeetingEvent::started(MeetingApp::GoogleMeet))
        );
        assert_eq!(app(t.active()), Some(MeetingApp::GoogleMeet));
        assert_eq!(t.tick(meet, true, 6_000), None, "開始は一度だけ");
    }

    // [MTG-007][MTG-008]
    #[test]
    fn tracker_handles_timestamp_limits_during_confirmation_and_grace() {
        let zoom = found(MeetingApp::Zoom, false);
        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.tick(zoom, false, i64::MIN), None);
        assert_eq!(
            tracker.tick(zoom, false, i64::MAX),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );
        assert_eq!(tracker.tick(None, false, i64::MIN), None);
        assert_eq!(
            tracker.tick(None, false, i64::MAX),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );
    }

    // [MTG-010][MTG-069]
    #[test]
    fn tracker_handles_timestamp_limits_during_a_switch() {
        let discord = Some(Detection::capture_only(MeetingApp::Discord));
        let zoom = found(MeetingApp::Zoom, false);
        for continuing in [false, true] {
            let mut tracker = MeetingTracker::default();
            assert_eq!(tracker.tick(discord, false, 0), None);
            assert_eq!(
                tracker.tick(discord, false, 4_000),
                Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
            );
            assert_eq!(tracker.tick(zoom, continuing, 6_000), None);
            assert_eq!(tracker.tick(zoom, continuing, 8_000), None);
            assert_eq!(tracker.tick(zoom, continuing, i64::MIN), None);
            assert_eq!(
                tracker.tick(zoom, continuing, i64::MAX),
                Some(MeetingEvent::Ended(MeetingApp::Discord))
            );
        }
    }

    // [MTG-007]
    #[test]
    fn brief_mic_use_does_not_start() {
        let mut t = MeetingTracker::default();
        let slack = found(MeetingApp::SlackHuddle, false);
        assert_eq!(t.tick(slack, false, 0), None);
        assert_eq!(t.tick(None, false, 2_000), None);
        assert_eq!(t.tick(slack, false, 4_000), None, "途切れたら数え直す");
        assert_eq!(
            t.tick(slack, false, 8_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
    }

    /// 開始の確定を待つ間に、同じサービスの別のタブや別の信号に替わっても、数え直さない。
    // [MTG-007]
    #[test]
    fn another_tab_or_signal_of_the_same_service_keeps_confirming_the_start() {
        let first_tab = browser_tab("meet.google.com", 1);
        let mut other_tab = first_tab.clone();
        other_tab.browser.as_mut().unwrap().processes[0].tabs[0].tab_id = 4;
        let mut tabs = MeetingTracker::default();
        assert_eq!(tabs.observe(&first_tab, None, 0), None);
        assert_eq!(tabs.observe(&other_tab, None, 2_000), None);
        assert_eq!(
            tabs.observe(&other_tab, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::GoogleMeet)),
            "別のタブに替わっても同じ会議"
        );

        let capture = with_capture(opened(vec![snap("discord.exe", "active")]));
        let microphone = Observation {
            mic_users: vec![mic("discord.exe", true)],
            ..Observation::default()
        };
        let mut signals = MeetingTracker::default();
        assert_eq!(signals.observe(&capture, None, 0), None);
        assert_eq!(signals.observe(&microphone, None, 2_000), None);
        assert_eq!(
            signals.observe(&microphone, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::Discord)),
            "録音セッションからマイクの使用に替わっても同じ会議"
        );
    }

    // [MTG-008][MTG-083]
    #[test]
    fn clock_rollback_after_leaving_ends_recording_after_20_seconds() {
        for app in [MeetingApp::SlackHuddle, MeetingApp::Zoom] {
            let mut tracker = MeetingTracker::default();
            let meeting = found(app, false);
            tracker.tick(meeting, false, 56_000);
            assert_eq!(
                tracker.tick(meeting, false, 60_000),
                Some(MeetingEvent::started(app))
            );
            tracker.set_recording_app(Some(app));

            // 退出直後に時計が 30 秒戻り、退出の 2 秒後に初めて不在を検出する。
            let ended_after = (2_000..=60_000).step_by(2_000).find(|elapsed| {
                tracker.tick_live(
                    None,
                    false,
                    Moment::simulated(60_000 - 30_000 + elapsed, 60_000 + elapsed),
                ) == Some(MeetingEvent::Ended(app))
            });
            assert_eq!(ended_after, Some(20_000), "{app:?}");
            assert_eq!(tracker.recording_app(), None);
        }
    }

    // [MTG-083][MTG-145]
    #[test]
    fn wall_change_alone_does_not_end_a_meeting() {
        let mut live = MeetingTracker::default();
        let zoom = Observation {
            zoom_meeting_window: true,
            ..Observation::default()
        };
        live.observe_live(&zoom, None, Moment::simulated(0, 0));
        let changed = Moment::simulated(600_000, 2_000);
        assert_eq!(live.observe_live(&zoom, None, changed), None);
        assert_eq!(live.confirming_ms(changed), Some(2_000));
        assert_eq!(
            live.observe_live(&zoom, None, changed.offset(2_000)),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );
        let active = opened(vec![snap("slack.exe", "active")]);
        let mut sessions = MeetingTracker::default();
        assert!(sessions.slack_capture_active_live(Some(&active), Moment::simulated(0, 0)));
        assert!(sessions.slack_capture_active_live(Some(&CaptureSignal::failed()), changed));
        assert!(!sessions
            .slack_capture_active_live(Some(&CaptureSignal::failed()), changed.offset(58_001)));

        let mut tracker = MeetingTracker::default();
        let meeting = found(MeetingApp::Zoom, false);
        tracker.tick(meeting, false, 0);
        tracker.tick(meeting, false, 4_000);
        let now = Moment::simulated(34_000, 4_000);
        assert_eq!(tracker.tick_live(None, false, now), None);
    }

    /// 時計が戻っても、別のアプリの会議への切り替えは、単調時計で 4 秒続いたときに確定する。
    // [MTG-069][MTG-083]
    #[test]
    fn a_switch_is_confirmed_by_the_monotonic_clock() {
        let zoom = found(MeetingApp::Zoom, false);
        let teams = found(MeetingApp::Teams, false);
        let mut tracker = MeetingTracker::default();
        tracker.tick(zoom, false, 0);
        assert_eq!(
            tracker.tick(zoom, false, 4_000),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );
        // Zoom が終わり Teams が始まった後に、PC の時計だけが 30 秒戻る。
        let live = |wall: i64, ticks: i64| Moment::simulated(wall, ticks);
        assert_eq!(tracker.tick_live(teams, false, live(6_000, 6_000)), None);
        assert_eq!(tracker.tick_live(teams, false, live(-22_000, 8_000)), None);
        assert_eq!(
            tracker.tick_live(teams, false, live(-20_000, 10_000)),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );
        assert_eq!(
            tracker.tick_live(teams, false, live(-18_000, 12_000)),
            Some(MeetingEvent::started(MeetingApp::Teams))
        );
    }

    // [MTG-008][MTG-083]
    #[test]
    fn sleep_counts_toward_end_grace() {
        for (meeting, jump) in [
            (Detection::desktop(MeetingApp::SlackHuddle), 30_000),
            (Detection::capture_only(MeetingApp::Discord), 3_600_000),
        ] {
            let mut tracker = MeetingTracker::default();
            tracker.tick(Some(meeting), false, 0);
            tracker.tick(Some(meeting), false, 4_000);
            tracker.set_recording_app(Some(meeting.app));
            assert_eq!(
                tracker.tick_live(None, false, Moment::simulated(4_000 + jump, 4_000 + jump)),
                Some(MeetingEvent::Ended(meeting.app))
            );
        }
    }

    // [MTG-008][MTG-137]
    #[test]
    fn clock_rollback_preserves_each_grace_period_without_marking_the_meeting_active() {
        let zoom = Observation {
            zoom_meeting_window: true,
            ..Observation::default()
        };
        let discord = with_capture(opened(vec![snap("discord.exe", "active")]));
        let absent = with_capture(opened(vec![]));
        for (meeting, app, grace) in [
            (zoom, MeetingApp::Zoom, 20_000),
            (discord, MeetingApp::Discord, 300_000),
        ] {
            let mut tracker = MeetingTracker::default();
            tracker.observe(&meeting, None, 96_000);
            tracker.observe(&meeting, None, 100_000);
            tracker.set_recording_app(Some(app));
            for now in [70_000, 80_000, 75_000] {
                tracker.slack_capture_active(absent.capture.as_ref(), now);
                assert_eq!(tracker.observe(&absent, None, now), None);
                assert_eq!(tracker.phase(), Phase::Fading(app));
            }
            // 80 秒から 75 秒に戻る前に、すでに 10 秒経過している。
            let end = 75_000 + grace - 10_000;
            assert_eq!(tracker.observe(&absent, None, end - 1), None);
            tracker.slack_capture_active(absent.capture.as_ref(), end);
            assert_eq!(
                tracker.observe(&absent, None, end),
                Some(MeetingEvent::Ended(app))
            );
        }
    }

    // [MTG-007][MTG-010][MTG-069]
    #[test]
    fn clock_rollback_preserves_start_and_switch_confirmation() {
        // 開始、終了猶予中の切り替え、録音していない会議からの切り替え。
        for (switching, continuing) in [(false, false), (true, false), (true, true)] {
            let mut tracker = MeetingTracker::default();
            if switching {
                let discord = Some(Detection::capture_only(MeetingApp::Discord));
                tracker.tick(discord, false, 54_000);
                tracker.tick(discord, false, 58_000);
            }
            let zoom = found(MeetingApp::Zoom, false);
            for now in [60_000, 63_000, 30_000, 30_999] {
                assert_eq!(tracker.tick(zoom, continuing, now), None);
            }
            if switching {
                assert_eq!(
                    tracker.tick(zoom, continuing, 31_000),
                    Some(MeetingEvent::Ended(MeetingApp::Discord))
                );
            }
            assert_eq!(tracker.confirming_since(), Some(27_000));
            let start = if switching { 33_000 } else { 31_000 };
            assert_eq!(
                tracker.tick(zoom, false, start),
                Some(MeetingEvent::started(MeetingApp::Zoom))
            );
        }
    }

    // [MTG-143][MTG-144][MTG-145]
    #[test]
    fn clock_rollback_preserves_only_an_unexpired_capture_hold() {
        let active = opened(vec![snap("slack.exe", "active")]);
        let failed = CaptureSignal::failed();
        let mut tracker = MeetingTracker::default();
        assert!(tracker.slack_capture_active(Some(&active), 60_000));
        assert!(tracker.slack_capture_active(Some(&failed), 30_000));
        assert!(tracker.slack_capture_active(Some(&failed), 90_000));
        assert!(!tracker.slack_capture_active(Some(&failed), 90_001));
        assert!(!tracker.slack_capture_active(Some(&failed), 60_001));

        let mut tracker = MeetingTracker::default();
        let failed = with_capture(failed);
        tracker.observe(&with_capture(active), None, 60_000);
        tracker.observe(&failed, None, 30_000);
        tracker.observe(&failed, None, 90_000);
        assert!(tracker.judged(&failed).capture.is_some());
        tracker.observe(&failed, None, 90_001);
        assert!(tracker.judged(&failed).capture.is_none());
    }

    // [MTG-008]
    #[test]
    fn clock_rollback_without_capture_keeps_grace_during_a_switch() {
        let mut tracker = MeetingTracker::default();
        let zoom = Observation {
            zoom_meeting_window: true,
            ..Observation::default()
        };
        tracker.observe(&zoom, None, 96_000);
        tracker.observe(&zoom, None, 100_000);
        let absent = Observation::default();
        assert_eq!(tracker.observe(&absent, None, 118_000), None);
        let teams = Observation {
            mic_users: vec![mic("ms-teams.exe", true)],
            ..Observation::default()
        };
        assert_eq!(tracker.observe(&teams, None, 117_000), None);
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::Zoom));
        assert_eq!(tracker.confirming_since(), None);
        assert_eq!(tracker.observe(&teams, None, 118_999), None);
        assert_eq!(
            tracker.observe(&teams, None, 119_000),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );
        assert_eq!(tracker.phase(), Phase::Confirming(MeetingApp::Teams));
    }

    // [MTG-143][MTG-144][MTG-145]
    #[test]
    fn clock_rollback_keeps_elapsed_time_when_capture_reads_fail() {
        let mut tracker = MeetingTracker::default();
        let active = opened(vec![snap("slack.exe", "active")]);
        let failed = CaptureSignal::failed();
        assert!(tracker.slack_capture_active(Some(&active), 20_000));
        for now in [50_000, 30_000, 60_000] {
            assert!(tracker.slack_capture_active(Some(&failed), now));
        }
        assert!(!tracker.slack_capture_active(Some(&failed), 60_001));
    }

    // [MTG-007][MTG-069][MTG-145]
    #[test]
    fn clock_advance_counts_toward_confirmation_and_capture_expiry() {
        let mut tracker = MeetingTracker::default();
        let discord = Some(Detection::capture_only(MeetingApp::Discord));
        let teams = found(MeetingApp::Teams, false);
        tracker.tick(discord, false, 0);
        assert_eq!(
            tracker.tick(discord, false, 30_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        tracker.set_recording_app(Some(MeetingApp::Discord));
        tracker.tick(teams, false, 32_000);
        assert_eq!(
            tracker.tick(teams, false, 62_000),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
        assert_eq!(
            tracker.tick(teams, false, 64_000),
            Some(MeetingEvent::started(MeetingApp::Teams))
        );
        let active = opened(vec![snap("slack.exe", "active")]);
        assert!(tracker.slack_capture_active(Some(&active), 64_000));
        assert!(!tracker.slack_capture_active(Some(&CaptureSignal::failed()), 3_664_000));
    }

    // [MTG-008][MTG-068]
    #[test]
    fn tracker_ends_after_grace_period() {
        let mut t = MeetingTracker::default();
        let zoom = found(MeetingApp::Zoom, false);
        t.tick(zoom, false, 0);
        t.tick(zoom, false, 4_000);
        // 15 秒途切れても終わらない
        assert_eq!(t.tick(None, false, 10_000), None);
        assert_eq!(t.tick(None, false, 19_000), None);
        assert_eq!(t.tick(None, true, 20_000), None, "戻ってきたら続き");
        assert_eq!(t.tick(None, false, 30_000), None);
        assert_eq!(
            t.tick(None, false, 40_000),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );
        assert_eq!(t.active(), None);
        assert_eq!(t.tick(None, false, 50_000), None);
    }

    /// 会議の検出が調べるのは、マイクを使っているアプリの名前、録音セッションの名前と状態、
    /// 拡張機能の通知、Slack のログの様子、動いている slack.exe の起動時刻、
    /// Zoom の会議の窓のクラス名だけ。窓の題は読まない。
    /// 録音セッションの列挙は監視側が行い、この関数は足さない。
    /// 調べるものを増やすときは、仕様（SEC-013）と一緒に見直す。
    // [SEC-013][SEC-016][SEC-018][MTG-057][MTG-065][MTG-204]
    #[test]
    fn detection_reads_mic_users_extension_signals_slack_log_and_zoom_window_class() {
        let Observation {
            mic_users,
            slack,
            zoom_meeting_window,
            browser,
            at_ms,
            capture,
        } = observe();
        assert!(slack.is_none(), "ログの様子は、監視側が観測へ足す");
        assert!(browser.is_none(), "拡張機能の通知は、監視側が観測へ足す");
        assert!(capture.is_none(), "録音セッションは、監視側が観測へ足す");
        let _: i64 = at_ms;
        for MicUser { id, in_use } in mic_users {
            let _: (String, bool) = (id, in_use);
        }
        let _: bool = zoom_meeting_window;
        // 調べるのは PC の中だけ: 通信・音声・画面の取り込みの部品を、この部品（meetings.rs）は使わない
        // （Windows では改行が CRLF で取り出されることがあるので、そろえてから探す）
        let source = include_str!("meetings.rs").replace("\r\n", "\n");
        let code = &source[..source
            .find("\n#[cfg(test)]\nmod tests")
            .expect("テストの手前まで")];
        for forbidden in [
            "reqwest",
            "crate::http",
            "crate::audio",
            "crate::transcribe",
            "crate::claude",
            "BitBlt",
            "PrintWindow",
            "IAccessible",
            "IUIAutomation",
            "GetWindowText",
        ] {
            assert!(
                !code.contains(forbidden),
                "会議の検出が {forbidden} を使っている"
            );
        }
        let signals = include_str!("browser_signals.rs");
        for forbidden in ["reqwest", "crate::http", "GetWindowText"] {
            assert!(
                !signals.contains(forbidden),
                "信号の読み取りが {forbidden} を使っている"
            );
        }
    }

    /// 録音セッションから判定へ渡すのは、実行ファイルの名前と状態だけ。
    /// 表示名とデバイスの ID は受け取らず、フルパスは名前にしてから使う。
    // [SEC-016]
    #[test]
    fn capture_sessions_are_judged_by_the_process_name_and_state() {
        use crate::mic_store::CaptureSample;

        let signal = |process: &str| {
            let sample = CaptureSample {
                process: process.into(),
                pid: Some(9),
                state: 1,
            };
            // 項目を足したら、ここでコンパイルが止まる
            let CaptureSample {
                process: _,
                pid: _,
                state: _,
            } = &sample;
            CaptureSignal::from_samples(&[sample], false)
        };
        let from_path = signal(r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe");
        assert_eq!(from_path, signal("Discord.exe"));
        let [CaptureSnap { name, state }] = from_path.sessions.as_slice() else {
            panic!("{:?}", from_path.sessions);
        };
        assert_eq!((name.as_str(), state.as_str()), ("discord.exe", "active"));
    }

    /// 見えている zoom.exe の会議のクラス名だけを候補にする。題では会議にしない。
    // [MTG-041][MTG-057][MTG-081][MTG-150]
    #[test]
    fn zoom_meeting_window_class_is_a_candidate_without_a_title() {
        assert!(is_zoom_meeting_window_class("ZPContentViewWndClass"));
        assert!(is_zoom_meeting_window_class("ConfMultiTabContentWndClass"));
        assert!(!is_zoom_meeting_window_class("VideoPreviewWndClass"));
        assert!(!is_zoom_meeting_window_class("confmultitabcontentwndclass"));
        assert!(has_zoom_meeting_window([(
            r"C:\Zoom\bin\Zoom.exe",
            "ConfMultiTabContentWndClass",
            true,
        )]));
        assert!(has_zoom_meeting_window([(
            "ZOOM.EXE",
            "ZPContentViewWndClass",
            true,
        )]));
        assert!(
            !has_zoom_meeting_window([("Zoom.exe", "ConfMultiTabContentWndClass", false)]),
            "見えない窓"
        );
        assert!(
            !has_zoom_meeting_window([("Zoom.exe", "VideoPreviewWndClass", true)]),
            "参加前のプレビュー"
        );
        assert!(!has_zoom_meeting_window([(
            "cpthost.exe",
            "ConfMultiTabContentWndClass",
            true,
        )]));

        assert_eq!(
            detect(&Observation::default(), None),
            None,
            "窓の題は読まず、クラス名が無いときは Zoom にしない"
        );

        let mut window_only = Observation::default();
        window_only.zoom_meeting_window = true;
        assert_eq!(detect(&window_only, None), found(MeetingApp::Zoom, false));
        let candidates = meeting_candidates(&window_only, None);
        assert_eq!(candidates[0].source, SignalSource::ZoomWindow);
        assert_eq!(
            candidates[0].identity,
            MeetingIdentity::Desktop(MeetingApp::Zoom)
        );

        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.observe(&window_only, None, 0), None);
        assert_eq!(
            tracker.observe(&window_only, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );

        let mut with_slack = window_only.clone();
        with_slack.mic_users.push(mic(r"C:\slack\slack.exe", true));
        assert_eq!(
            detect(&with_slack, None).map(|detection| detection.app),
            Some(MeetingApp::Zoom),
            "ログの信号が無い Slack のマイク使用は、Zoom の会議の窓を奪わない"
        );
        assert!(still_active(
            &with_slack,
            &Detection::desktop(MeetingApp::Zoom),
            None
        ));
        assert_eq!(
            tracker.observe(&with_slack, None, 10_000),
            None,
            "窓がある間は Zoom が続く"
        );

        let mut mic_kept = Observation::default();
        mic_kept.mic_users.push(mic(r"C:\Zoom\bin\Zoom.exe", true));
        assert_eq!(diagnose(&mic_kept, None).verdict, Verdict::DesktopApp);
        assert_eq!(
            tracker.observe(&mic_kept, None, 20_000),
            None,
            "マイクを使っている間も続く"
        );

        let gone = Observation::default();
        assert_eq!(tracker.observe(&gone, None, 22_000), None);
        assert_eq!(
            tracker.observe(&gone, None, 40_000),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );
    }

    fn snap(name: &str, state: &str) -> CaptureSnap {
        CaptureSnap {
            name: name.into(),
            state: state.into(),
        }
    }

    fn opened(sessions: Vec<CaptureSnap>) -> CaptureSignal {
        CaptureSignal {
            opened: true,
            complete: true,
            sessions,
        }
    }

    fn with_capture(signal: CaptureSignal) -> Observation {
        Observation {
            capture: Some(signal),
            ..Observation::default()
        }
    }

    fn slack_huddle(
        kind: crate::slack_log::SlackLineKind,
        at: &str,
        running: bool,
        state: Option<&str>,
        sessions: Vec<CaptureSnap>,
    ) -> Observation {
        let mut view = crate::slack_log::SlackView::log_room(kind, at, running);
        view.huddle_state = state.map(str::to_string);
        Observation {
            slack: Some(view),
            ..with_capture(opened(sessions))
        }
    }

    fn start_slack_huddle(observation: &Observation) -> MeetingTracker {
        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.observe(observation, None, 0), None);
        assert_eq!(
            tracker.observe(observation, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        tracker
    }

    /// 録音セッションから作る候補は、マイクの使用で作る候補と同じ識別にする。
    // [MTG-081][MTG-131]
    #[test]
    fn a_capture_candidate_has_the_same_identity_as_the_microphone_candidate() {
        for (exe, app) in [
            ("zoom.exe", MeetingApp::Zoom),
            ("ms-teams.exe", MeetingApp::Teams),
            ("discord.exe", MeetingApp::Discord),
        ] {
            let by_mic = Observation {
                mic_users: vec![mic(exe, true)],
                ..Observation::default()
            };
            let by_capture = with_capture(opened(vec![snap(exe, "active")]));
            let by_mic = meeting_candidates(&by_mic, None);
            let by_capture = meeting_candidates(&by_capture, None);
            assert_eq!(by_mic.len(), 1, "{exe}");
            assert_eq!(by_capture.len(), 1, "{exe}");
            assert_eq!(by_mic[0].source, SignalSource::Microphone);
            assert_eq!(by_capture[0].source, SignalSource::Capture);
            assert_eq!(by_capture[0].service, app);
            assert_eq!(by_capture[0].identity, by_mic[0].identity, "{exe}");
        }
    }

    /// Slack のマイクの使用とみなすのは、slack.exe と、Slack のパッケージ名だけ。
    // [MTG-117]
    #[test]
    fn only_slack_and_its_packages_count_as_slack_mic_use() {
        for (id, expected) in [
            (r"C:\Users\sample-user\AppData\Local\slack\slack.exe", true),
            ("91750D7E.Slack_8she8kybcnzg4", true),
            ("com.tinyspeck.slackdesktop_8yrtsj140pw4g", true),
            (
                r"C:\Users\sample-user\AppData\Local\slack\update.exe",
                false,
            ),
            ("91750D7E.SlackBeta_8she8kybcnzg4", false),
            ("discord.exe", false),
        ] {
            let seen = |in_use| Observation {
                mic_users: vec![mic(id, in_use)],
                ..Observation::default()
            };
            assert_eq!(slack_mic_in_use(&seen(true), None), expected, "{id}");
            assert!(!slack_mic_in_use(&seen(false), None), "{id}");
        }
    }

    /// ConsentStore が使用中を示さなくても、Active の録音セッションで会議を始める。
    /// Inactive のまま残るセッションでは始めない。録音セッションだけを根拠にした会議は、
    /// 録音していないあいだは 20 秒で終わり、録音中だけ 5 分の終了猶予を使う（5 分未満のミュートでは終わらない）。
    // [MTG-064][MTG-134][MTG-137][MTG-138][MTG-007][MTG-008][MTG-055]
    #[test]
    fn an_active_capture_session_starts_a_meeting_without_consent_store() {
        assert_eq!(DEFAULT_END_GRACE_MS, 20_000);
        assert_eq!(CAPTURE_ONLY_END_GRACE_MS, 300_000);

        let stale = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "inactive")]))
        };
        assert_eq!(detect(&stale, None), None, "Inactive だけでは会議にしない");
        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.observe(&stale, None, 0), None);

        let active = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("Discord.EXE", "active")]))
        };
        assert_eq!(
            detect(&active, None),
            Some(Detection::capture_only(MeetingApp::Discord)),
            "ConsentStore が使用中でなくても Active なら録音セッションだけの会議"
        );
        assert_eq!(
            diagnose(&active, None).verdict.describe(),
            "会議アプリの録音セッションが動作している"
        );
        assert_eq!(tracker.observe(&active, None, 10_000), None);
        assert_eq!(
            tracker.observe(&active, None, 14_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );

        let quiet = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "inactive")]))
        };
        // 録音していないあいだ（未回答・拒否・閉じる・取り下げ）は、通常の 20 秒で終わる
        assert_eq!(
            tracker.observe(&quiet, None, 14_000 + DEFAULT_END_GRACE_MS - 2_000),
            None,
            "20 秒未満では終わらない"
        );
        assert_eq!(
            tracker.observe(&quiet, None, 14_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord)),
            "録音していないあいだは 20 秒で終わる"
        );

        // 5 分以内に再び Active になれば、新しい会議として開始が確定する
        let rejoined_at = 14_000 + DEFAULT_END_GRACE_MS + 6_000;
        assert_eq!(tracker.observe(&active, None, rejoined_at), None);
        assert_eq!(
            tracker.observe(&active, None, rejoined_at + 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord)),
            "20 秒の終了後に再び Active になれば新しい会議にする"
        );

        // 別のアプリを録音中でも、Discord の猶予は 5 分へ延ばさない
        let started_at = rejoined_at + 4_000;
        tracker.set_recording_app(Some(MeetingApp::Zoom));
        assert_eq!(
            tracker.observe(&quiet, None, started_at + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord)),
            "別アプリの録音中は 20 秒で終わる"
        );

        // Discord を録音中のあいだだけ、5 分の猶予を使う
        let call_start = started_at + DEFAULT_END_GRACE_MS + 6_000;
        assert_eq!(tracker.observe(&active, None, call_start), None);
        assert_eq!(
            tracker.observe(&active, None, call_start + 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        tracker.set_recording_app(Some(MeetingApp::Discord));
        let recorded_at = call_start + 4_000;
        assert_eq!(
            tracker.observe(&quiet, None, recorded_at + DEFAULT_END_GRACE_MS),
            None,
            "録音中は 20 秒では終わらない"
        );
        assert_eq!(
            tracker.observe(
                &quiet,
                None,
                recorded_at + CAPTURE_ONLY_END_GRACE_MS - 2_000
            ),
            None,
            "録音中は 5 分未満の Inactive（ミュート）では終わらない"
        );
        assert_eq!(
            tracker.observe(
                &active,
                None,
                recorded_at + CAPTURE_ONLY_END_GRACE_MS - 1_000
            ),
            None,
            "5 分以内に Active に戻れば続く"
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Discord));

        let last_active = recorded_at + CAPTURE_ONLY_END_GRACE_MS - 1_000;
        assert_eq!(tracker.observe(&quiet, None, last_active + 2_000), None);
        assert_eq!(
            tracker.observe(
                &quiet,
                None,
                last_active + CAPTURE_ONLY_END_GRACE_MS - 2_000
            ),
            None,
            "5 分未満では終わらない"
        );
        assert_eq!(
            tracker.observe(&quiet, None, last_active + CAPTURE_ONLY_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord)),
            "録音中は Active でなくなってから 5 分で終わる"
        );

        // 録音を止めたあとは、再び 20 秒の猶予に戻る
        let after_stop = last_active + CAPTURE_ONLY_END_GRACE_MS + 6_000;
        assert_eq!(tracker.observe(&active, None, after_stop), None);
        assert_eq!(
            tracker.observe(&active, None, after_stop + 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        tracker.set_recording_app(Some(MeetingApp::Discord));
        let muted_at = after_stop + 4_000;
        assert_eq!(
            tracker.observe(&quiet, None, muted_at + DEFAULT_END_GRACE_MS + 10_000),
            None,
            "録音中は 20 秒を超えても続く"
        );
        tracker.set_recording_app(None);
        assert_eq!(
            tracker.observe(&quiet, None, muted_at + DEFAULT_END_GRACE_MS + 12_000),
            Some(MeetingEvent::Ended(MeetingApp::Discord)),
            "録音を止めたあとは 20 秒の猶予に戻る"
        );
    }

    /// 録音セッション以外の根拠（ConsentStore、Zoom の会議の窓、Slack のログ）がある会議は、
    /// 録音中であっても終了の猶予を 20 秒のままにする。
    /// 録音セッションだけの会議でも、終了の猶予のあいだに別のアプリの会議が始まれば 4 秒で切り替わる。
    // [MTG-008][MTG-067][MTG-069][MTG-139]
    #[test]
    fn non_capture_only_meetings_keep_the_twenty_second_grace() {
        // Discord でも ConsentStore が使用中なら、録音中でも通常の 20 秒の猶予
        let discord_mic = Observation {
            mic_users: vec![mic("discord.exe", true)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        assert_eq!(
            detect(&discord_mic, None),
            Some(Detection::desktop(MeetingApp::Discord))
        );
        let mut tracker = MeetingTracker::default();
        tracker.observe(&discord_mic, None, 0);
        assert_eq!(
            tracker.observe(&discord_mic, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::Discord))
        );
        tracker.set_recording_app(Some(MeetingApp::Discord));
        // ConsentStore が先に切れて録音セッションだけ 1 回残っても、5 分の猶予へは変えない
        let capture_tail = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        assert_eq!(tracker.observe(&capture_tail, None, 6_000), None);
        assert!(!tracker.active().unwrap().capture_only);
        let quiet = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "inactive")]))
        };
        assert_eq!(
            tracker.observe(&quiet, None, 6_000 + DEFAULT_END_GRACE_MS - 2_000),
            None
        );
        assert_eq!(
            tracker.observe(&quiet, None, 6_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );

        // 録音セッションだけで始まり録音中でも、途中で ConsentStore が加われば 20 秒の猶予に戻る
        let mut upgraded = MeetingTracker::default();
        upgraded.observe(&capture_tail, None, 0);
        assert_eq!(
            upgraded.observe(&capture_tail, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        upgraded.set_recording_app(Some(MeetingApp::Discord));
        assert_eq!(
            upgraded.observe(&discord_mic, None, 6_000),
            Some(MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord))
        );
        assert_eq!(upgraded.observe(&discord_mic, None, 8_000), None);
        assert!(!upgraded.active().unwrap().capture_only);
        assert_eq!(
            upgraded.observe(&quiet, None, 8_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );

        // Zoom で会議の窓と録音セッションの両方があるときは、録音セッションだけとはみなさない
        let zoom_both = Observation {
            zoom_meeting_window: true,
            ..with_capture(opened(vec![snap("zoom.exe", "active")]))
        };
        assert_eq!(
            detect(&zoom_both, None),
            Some(Detection::desktop(MeetingApp::Zoom))
        );
        let mut zoom = MeetingTracker::default();
        zoom.observe(&zoom_both, None, 0);
        assert_eq!(
            zoom.observe(&zoom_both, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );
        zoom.set_recording_app(Some(MeetingApp::Zoom));
        let empty = with_capture(opened(vec![]));
        assert_eq!(
            zoom.observe(&empty, None, 4_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );

        // Slack のログの会議も通常の 20 秒の猶予
        let slack_join = Observation {
            slack: Some(
                crate::slack_log::SlackView::log_room(
                    crate::slack_log::SlackLineKind::Join,
                    "[11/28/26, 13:22:33:760]",
                    true,
                )
                .with_huddle_state("STARTED"),
            ),
            ..Observation::default()
        };
        let slack_leave = Observation {
            slack: Some(crate::slack_log::SlackView::log_room(
                crate::slack_log::SlackLineKind::Leave,
                "[11/28/26, 13:40:26:408]",
                true,
            )),
            ..Observation::default()
        };
        let mut slack = MeetingTracker::default();
        slack.observe(&slack_join, None, 0);
        assert_eq!(
            slack.observe(&slack_join, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        slack.set_recording_app(Some(MeetingApp::SlackHuddle));
        assert_eq!(
            slack.observe(&slack_leave, None, 4_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );

        // 録音セッションだけの Discord が終了待ちのあいだに Slack が始まれば、5 分を待たずに切り替わる
        let discord_capture = with_capture(opened(vec![snap("discord.exe", "active")]));
        let mut switched = MeetingTracker::default();
        switched.observe(&discord_capture, None, 0);
        assert_eq!(
            switched.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        switched.set_recording_app(Some(MeetingApp::Discord));
        assert_eq!(switched.observe(&slack_join, None, 10_000), None);
        assert_eq!(
            switched.observe(&slack_join, None, 14_000),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
        assert_eq!(
            switched.observe(&slack_join, None, 16_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
    }

    /// 録音セッションだけを根拠にして始まった会議へ別の根拠（ConsentStore・Zoom の会議の窓・拡張機能の通知）が加わると、
    /// `CaptureOnlyCleared` を 1 回だけ返し、進行中の会議の `capture_only` を外す。
    // [MTG-140]
    #[test]
    fn adding_non_capture_grounds_emits_capture_only_cleared_once() {
        let discord_capture = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        let discord_quiet = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "inactive")]))
        };
        let discord_mic = Observation {
            mic_users: vec![mic("discord.exe", true)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };

        // ConsentStore が加わると 1 回だけ CaptureOnlyCleared を返す（Fading 中に戻った場合も同じ）
        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.observe(&discord_capture, None, 0), None);
        assert_eq!(
            tracker.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        assert_eq!(tracker.observe(&discord_quiet, None, 10_000), None);
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::Discord));
        assert_eq!(
            tracker.observe(&discord_mic, None, 14_000),
            Some(MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord))
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Discord));
        assert!(!tracker.active().unwrap().capture_only);
        assert_eq!(
            tracker.observe(&discord_mic, None, 16_000),
            None,
            "2 回目以降は重複して返さない"
        );

        // 別の優先候補（Slack のログ）が同時にあっても、Zoom の会議の窓が加われば CaptureOnlyCleared(Zoom) を返す
        let zoom_capture = with_capture(opened(vec![snap("zoom.exe", "active")]));
        let zoom_window_with_slack = Observation {
            zoom_meeting_window: true,
            slack: Some(
                crate::slack_log::SlackView::log_room(
                    crate::slack_log::SlackLineKind::Join,
                    "[11/28/26, 13:22:33:760]",
                    true,
                )
                .with_huddle_state("STARTED"),
            ),
            ..with_capture(opened(vec![snap("zoom.exe", "active")]))
        };
        let mut zoom_tracker = MeetingTracker::default();
        assert_eq!(zoom_tracker.observe(&zoom_capture, None, 0), None);
        assert_eq!(
            zoom_tracker.observe(&zoom_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Zoom))
        );
        assert_eq!(
            zoom_tracker.observe(&zoom_window_with_slack, None, 6_000),
            Some(MeetingEvent::CaptureOnlyCleared(MeetingApp::Zoom))
        );
        assert!(!zoom_tracker.active().unwrap().capture_only);
        assert_eq!(
            zoom_tracker.observe(&zoom_window_with_slack, None, 8_000),
            None
        );

        // tick を直接呼んだ経路でも、capture_only=false の同じアプリで 1 回だけ返す
        let mut direct = MeetingTracker::default();
        assert_eq!(
            direct.tick(Some(Detection::capture_only(MeetingApp::Teams)), false, 0),
            None
        );
        assert_eq!(
            direct.tick(
                Some(Detection::capture_only(MeetingApp::Teams)),
                false,
                4_000
            ),
            Some(MeetingEvent::started_capture_only(MeetingApp::Teams))
        );
        assert_eq!(
            direct.tick(Some(Detection::desktop(MeetingApp::Teams)), true, 6_000),
            Some(MeetingEvent::CaptureOnlyCleared(MeetingApp::Teams))
        );
        assert_eq!(
            direct.tick(Some(Detection::desktop(MeetingApp::Teams)), true, 8_000),
            None
        );
    }

    /// 録音していない録音セッションだけの会議が続いているあいだに、別のアプリの録音セッション以外の
    /// デスクトップ候補（Slack のログ・Zoom の会議の窓など）が 4 秒続いたら切り替わる。
    /// Zoom の会議の窓は録音セッションより先に選び、録音中の会議や 4 秒未満の検出・別の録音セッションだけの候補では切り替えない。
    // [MTG-010][MTG-142]
    #[test]
    fn unrecorded_capture_only_meeting_yields_to_another_desktop_meeting() {
        let discord_capture = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        let slack_with_discord = Observation {
            slack: Some(
                crate::slack_log::SlackView::log_room(
                    crate::slack_log::SlackLineKind::Join,
                    "[11/28/26, 13:22:33:760]",
                    true,
                )
                .with_huddle_state("STARTED"),
            ),
            ..discord_capture.clone()
        };
        let zoom_window_with_discord = Observation {
            zoom_meeting_window: true,
            ..discord_capture.clone()
        };
        let teams_capture_with_discord = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![
                snap("discord.exe", "active"),
                snap("ms-teams.exe", "active"),
            ]))
        };

        // Zoom の会議の窓は録音セッションだけの別アプリより先に選ぶ
        assert_eq!(
            detect(&zoom_window_with_discord, None),
            Some(Detection::desktop(MeetingApp::Zoom))
        );
        assert_eq!(
            diagnose(&zoom_window_with_discord, None).verdict,
            Verdict::ZoomWindow
        );

        // 録音していない Discord のあいだに Slack ハドルが 4 秒続けば切り替わる（4 秒未満では切り替えない）
        let mut tracker = MeetingTracker::default();
        assert_eq!(tracker.observe(&discord_capture, None, 0), None);
        assert_eq!(
            tracker.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        assert_eq!(tracker.observe(&slack_with_discord, None, 10_000), None);
        assert_eq!(tracker.observe(&slack_with_discord, None, 12_000), None);
        // 4 秒未満で途切れたら数え直す
        assert_eq!(tracker.observe(&discord_capture, None, 14_000), None);
        assert_eq!(tracker.observe(&slack_with_discord, None, 16_000), None);
        assert_eq!(tracker.observe(&slack_with_discord, None, 18_000), None);
        assert_eq!(
            tracker.observe(&slack_with_discord, None, 20_000),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
        assert_eq!(
            tracker.observe(&slack_with_discord, None, 22_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );

        // Zoom の会議の窓でも 4 秒で切り替わる
        let mut zoom_switch = MeetingTracker::default();
        zoom_switch.observe(&discord_capture, None, 0);
        assert_eq!(
            zoom_switch.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        assert_eq!(
            zoom_switch.observe(&zoom_window_with_discord, None, 10_000),
            None
        );
        assert_eq!(
            zoom_switch.observe(&zoom_window_with_discord, None, 14_000),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
        assert_eq!(
            zoom_switch.observe(&zoom_window_with_discord, None, 16_000),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );

        // 別の録音セッションだけの候補（Teams）では切り替えない
        let mut capture_only_other = MeetingTracker::default();
        capture_only_other.observe(&discord_capture, None, 0);
        assert_eq!(
            capture_only_other.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        for now in [10_000, 12_000, 14_000, 20_000] {
            assert_eq!(
                capture_only_other.observe(&teams_capture_with_discord, None, now),
                None
            );
            assert_eq!(
                capture_only_other.active().map(|d| d.app),
                Some(MeetingApp::Discord)
            );
        }

        // 録音中の Discord は Slack ハドルが始まっても切り替えない
        let mut recording = MeetingTracker::default();
        recording.observe(&discord_capture, None, 0);
        assert_eq!(
            recording.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        recording.set_recording_app(Some(MeetingApp::Discord));
        for now in [10_000, 12_000, 14_000, 20_000, 30_000] {
            assert_eq!(recording.observe(&slack_with_discord, None, now), None);
            assert_eq!(recording.active().map(|d| d.app), Some(MeetingApp::Discord));
        }
    }

    /// ブラウザの会議（拡張機能の通知）は、録音セッションだけのデスクトップの会議より優先する。
    /// 一方で、確定根拠のあるデスクトップの会議（マイクの使用・Zoom の会議の窓）は引き続きブラウザより優先する。
    /// 録音していない録音セッションだけの会議が続いているあいだにブラウザの会議が 4 秒続いたら切り替わり、
    /// 録音中なら切り替えない。
    // [MTG-006][MTG-010][MTG-142]
    #[test]
    fn browser_meeting_takes_priority_over_capture_only_and_preempts_unrecorded_one() {
        let meet_tab = |at_ms: i64| crate::browser_signals::BrowserView {
            processes: vec![crate::browser_signals::BrowserProcessSnap {
                exe: "zen.exe".into(),
                pid: 42,
                started_at: "2026-11-29T00:00:00.000Z".into(),
                ended: false,
                hello_version: Some("0.5.0".into()),
                tabs: vec![crate::browser_signals::BrowserTabSnap {
                    tab_id: 7,
                    frames: vec![crate::browser_signals::BrowserFrameSnap {
                        frame_id: 0,
                        host: "meet.google.com".into(),
                        mic_count: 1,
                        connection_count: 1,
                        notified_at_ms: at_ms,
                    }],
                }],
            }],
        };
        let discord_capture = Observation {
            mic_users: vec![mic("discord.exe", false)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        let meet_with_discord_capture = |at_ms: i64| Observation {
            browser: Some(meet_tab(at_ms)),
            at_ms,
            ..discord_capture.clone()
        };

        // 録音セッションだけの Discord より、ブラウザの Google Meet を優先する
        let both = meet_with_discord_capture(10_000);
        let detected = detect(&both, None).expect("Google Meet が選ばれる");
        assert_eq!(detected.app, MeetingApp::GoogleMeet);
        assert!(detected.via_browser);
        assert!(!detected.capture_only);
        assert_eq!(diagnose(&both, None).verdict, Verdict::BrowserTab);

        // 確定根拠のあるデスクトップ（ConsentStore・Zoom の会議の窓）は引き続きブラウザより優先する
        let zoom_window_and_meet = Observation {
            zoom_meeting_window: true,
            browser: Some(meet_tab(10_000)),
            at_ms: 10_000,
            ..Observation::default()
        };
        assert_eq!(
            detect(&zoom_window_and_meet, None),
            Some(Detection::desktop(MeetingApp::Zoom))
        );
        let discord_mic_and_meet = Observation {
            mic_users: vec![mic("discord.exe", true)],
            browser: Some(meet_tab(10_000)),
            at_ms: 10_000,
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        assert_eq!(
            detect(&discord_mic_and_meet, None),
            Some(Detection::desktop(MeetingApp::Discord))
        );

        // 録音していない Discord（capture_only）のあいだに Google Meet が 4 秒続くと切り替わる
        let mut tracker = MeetingTracker::default();
        tracker.observe(&discord_capture, None, 0);
        assert_eq!(
            tracker.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        assert_eq!(
            tracker.observe(&meet_with_discord_capture(10_000), None, 10_000),
            None
        );
        assert_eq!(
            tracker.observe(&meet_with_discord_capture(14_000), None, 14_000),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
        assert_eq!(
            tracker.observe(&meet_with_discord_capture(16_000), None, 16_000),
            Some(MeetingEvent::started(MeetingApp::GoogleMeet))
        );

        // 録音中の Discord は Google Meet が始まっても切り替えない
        let mut recording = MeetingTracker::default();
        recording.observe(&discord_capture, None, 0);
        assert_eq!(
            recording.observe(&discord_capture, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        recording.set_recording_app(Some(MeetingApp::Discord));
        for now in [10_000, 14_000, 20_000, 30_000] {
            assert_eq!(
                recording.observe(&meet_with_discord_capture(now), None, now),
                None
            );
            assert_eq!(recording.active().map(|d| d.app), Some(MeetingApp::Discord));
        }
    }

    /// 一覧が読めないことは、会議が無いことではない。録音中の会議は終わらない。
    /// 読み残しで今回の一覧に無いアプリは、直前の状態を残す。
    // [MTG-134][MTG-143][MTG-144][MTG-146]
    #[test]
    fn a_failed_capture_read_does_not_end_or_start_a_meeting() {
        let mut tracker = MeetingTracker::default();
        let failed = with_capture(CaptureSignal::failed());
        assert_eq!(tracker.observe(&failed, None, 0), None);
        assert_eq!(
            tracker.observe(&failed, None, 10_000),
            None,
            "最初の失敗では始めない"
        );

        let active = with_capture(opened(vec![snap("ms-teams.exe", "active")]));
        tracker.observe(&active, None, 0);
        assert_eq!(
            tracker.observe(&active, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Teams))
        );
        tracker.set_recording_app(Some(MeetingApp::Teams));
        assert_eq!(tracker.observe(&failed, None, 6_000), None);
        assert_eq!(
            tracker.phase(),
            Phase::Active(MeetingApp::Teams),
            "読めないあいだは録音中の会議を続けて"
        );
        assert_eq!(
            diagnose(tracker.judged(&failed).as_ref(), None).verdict,
            Verdict::CaptureSession
        );
        assert_eq!(
            tracker.observe(&failed, None, 30_000),
            None,
            "失敗が続いても終わらない"
        );

        let partial = CaptureSignal {
            opened: true,
            complete: false,
            sessions: vec![snap("chrome.exe", "active")],
        };
        assert_eq!(
            tracker.observe(&with_capture(partial), None, 32_000),
            None,
            "読み残しで Teams が見えなくても、直前の Active を残す"
        );

        let gone = with_capture(opened(vec![]));
        assert_eq!(tracker.observe(&gone, None, 34_000), None);
        assert_eq!(
            tracker.observe(&gone, None, 32_000 + CAPTURE_ONLY_END_GRACE_MS - 2_000),
            None
        );
        assert_eq!(
            tracker.observe(&gone, None, 32_000 + CAPTURE_ONLY_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Teams))
        );
    }

    /// 読み取りの失敗を 60 秒を超えて続けると、直前の Active は使わない。
    /// 録音セッションだけを根拠にした会議は、録音中ならそのあと 5 分、録音していなければ 20 秒で終わる。
    /// 失敗の瞬間は、会議が無いことにはしない。
    // [MTG-143][MTG-144][MTG-145]
    #[test]
    fn a_capture_hold_expires_after_sixty_seconds() {
        assert_eq!(CAPTURE_HOLD_MS, 60_000);
        let mut tracker = MeetingTracker::default();
        let active = with_capture(opened(vec![snap("discord.exe", "active")]));
        let failed = with_capture(CaptureSignal::failed());
        tracker.observe(&active, None, 0);
        assert_eq!(
            tracker.observe(&active, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        tracker.set_recording_app(Some(MeetingApp::Discord));
        let at_limit = 4_000 + CAPTURE_HOLD_MS;
        assert_eq!(tracker.observe(&failed, None, at_limit), None);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Discord));
        let expired = at_limit + 2_000;
        assert_eq!(tracker.observe(&failed, None, expired), None);
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::Discord));
        assert!(
            tracker.judged(&failed).capture.is_none(),
            "期限のあとは分からない"
        );
        assert_eq!(
            tracker.observe(&failed, None, at_limit + CAPTURE_ONLY_END_GRACE_MS - 2_000),
            None
        );
        assert_eq!(
            tracker.observe(&failed, None, at_limit + CAPTURE_ONLY_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );

        let mut unrecorded = MeetingTracker::default();
        unrecorded.observe(&active, None, 0);
        assert_eq!(
            unrecorded.observe(&active, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        assert_eq!(unrecorded.observe(&failed, None, at_limit), None);
        assert_eq!(
            unrecorded.observe(&failed, None, at_limit + DEFAULT_END_GRACE_MS - 2_000),
            None
        );
        assert_eq!(
            unrecorded.observe(&failed, None, at_limit + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
    }

    /// 読み残しで Discord が見えなくても、また Inactive と読めなくても、会議は終わらない。
    /// 読み残しの中の Active は、開始に使える。
    // [MTG-143][MTG-144][MTG-147]
    #[test]
    fn an_incomplete_capture_read_does_not_end_the_meeting() {
        let mut tracker = MeetingTracker::default();
        let active = with_capture(opened(vec![snap("discord.exe", "active")]));
        tracker.observe(&active, None, 0);
        tracker.observe(&active, None, 4_000);
        let missing = CaptureSignal {
            opened: true,
            complete: false,
            sessions: vec![snap("chrome.exe", "active")],
        };
        assert_eq!(tracker.observe(&with_capture(missing), None, 6_000), None);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Discord));
        let inactive = CaptureSignal {
            opened: true,
            complete: false,
            sessions: vec![snap("discord.exe", "inactive")],
        };
        assert_eq!(tracker.observe(&with_capture(inactive), None, 8_000), None);
        assert_eq!(
            tracker.phase(),
            Phase::Active(MeetingApp::Discord),
            "読み残しの Inactive では終わらない"
        );

        let mut fresh = MeetingTracker::default();
        let partial = CaptureSignal {
            opened: true,
            complete: false,
            sessions: vec![snap("discord.exe", "active")],
        };
        fresh.observe(&with_capture(partial.clone()), None, 0);
        assert_eq!(
            fresh.observe(&with_capture(partial), None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord)),
            "読み残しでも Active なら始められる"
        );
    }

    /// 読み残しが 60 秒を超えて続くと、直前の Active は使わない。
    /// 期限の判定を外すと、この会議は終わらない。
    // [MTG-143][MTG-144][MTG-145]
    #[test]
    fn an_incomplete_capture_past_the_hold_ends_the_meeting() {
        let mut tracker = MeetingTracker::default();
        let active = with_capture(opened(vec![snap("discord.exe", "active")]));
        let partial = CaptureSignal {
            opened: true,
            complete: false,
            sessions: vec![snap("chrome.exe", "active")],
        };
        tracker.observe(&active, None, 0);
        assert_eq!(
            tracker.observe(&active, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord))
        );
        tracker.set_recording_app(Some(MeetingApp::Discord));
        let during = 4_000 + CAPTURE_HOLD_MS;
        assert_eq!(
            tracker.observe(&with_capture(partial.clone()), None, during),
            None
        );
        assert_eq!(
            tracker.phase(),
            Phase::Active(MeetingApp::Discord),
            "60 秒ちょうどまでは直前の Active を使う"
        );
        let expired = during + 2_000;
        assert_eq!(
            tracker.observe(&with_capture(partial.clone()), None, expired),
            None
        );
        assert_eq!(
            tracker.phase(),
            Phase::Fading(MeetingApp::Discord),
            "60 秒を過ぎた読み残しでは直前の Active を使わず、終了の猶予に入る"
        );
        assert_eq!(
            tracker.observe(
                &with_capture(partial.clone()),
                None,
                during + CAPTURE_ONLY_END_GRACE_MS - 2_000
            ),
            None
        );
        assert_eq!(
            tracker.observe(
                &with_capture(partial),
                None,
                during + CAPTURE_ONLY_END_GRACE_MS
            ),
            Some(MeetingEvent::Ended(MeetingApp::Discord))
        );
    }

    /// 4 秒続く前に Active でなくなれば、会議にしない。
    /// 4 秒続けば、設定の音声入力の確認でも録音セッションだけの会議として検出する。
    // [MTG-148][MTG-007]
    #[test]
    fn a_short_capture_is_not_a_meeting_and_four_seconds_is() {
        let active = with_capture(opened(vec![snap("discord.exe", "active")]));
        let quiet = with_capture(opened(vec![snap("discord.exe", "inactive")]));
        let mut brief = MeetingTracker::default();
        assert_eq!(brief.observe(&active, None, 0), None);
        assert_eq!(brief.observe(&quiet, None, 2_000), None);
        assert_eq!(brief.observe(&quiet, None, 30_000), None);
        assert!(brief.active().is_none(), "4 秒未満は会議にしない");

        let mut held = MeetingTracker::default();
        assert_eq!(held.observe(&active, None, 0), None);
        assert_eq!(
            held.observe(&active, None, 4_000),
            Some(MeetingEvent::started_capture_only(MeetingApp::Discord)),
            "4 秒続けば録音セッションだけの会議にする"
        );
    }

    /// 録音セッションで候補にするのは、マイクの使用と同じデスクトップの会議アプリである。
    /// Slack、ブラウザ、自分自身、Expired は候補にしない。
    // [MTG-064][MTG-132][MTG-133][MTG-134][MTG-135][MTG-005][MTG-056]
    #[test]
    fn capture_sessions_use_the_same_desktop_apps_as_the_microphone() {
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("zoom.exe", "active")])),
                None
            ),
            Some(Detection::capture_only(MeetingApp::Zoom))
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("cpthost.exe", "active")])),
                None
            ),
            Some(Detection::capture_only(MeetingApp::Zoom))
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("discordptb.exe", "active")])),
                None
            ),
            Some(Detection::capture_only(MeetingApp::Discord))
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("slack.exe", "active")])),
                None
            ),
            None,
            "Slack の録音セッションだけではハドルにしない"
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("chrome.exe", "active")])),
                None
            ),
            None
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("discord.exe", "expired")])),
                None
            ),
            None
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("discord.exe", "active")])),
                Some(r"C:\Kiroscribe\discord.exe")
            ),
            None,
            "自分自身のセッションは入れない"
        );
        assert_eq!(
            detect(
                &with_capture(opened(vec![
                    snap("discord.exe", "active"),
                    snap("kiroscribe.exe", "active"),
                ])),
                Some(r"C:\Program Files\Kiroscribe\kiroscribe.exe")
            ),
            Some(Detection::capture_only(MeetingApp::Discord)),
            "自分自身を除いても、Discord の Active は会議にする"
        );
        assert_eq!(
            active_capture_apps(
                &with_capture(opened(vec![
                    snap("discord.exe", "active"),
                    snap("slack.exe", "active"),
                    snap("kiroscribe.exe", "active"),
                    snap("ms-teams.exe", "inactive"),
                    snap("zoom.exe", "active"),
                ])),
                Some(r"C:\Program Files\Kiroscribe\kiroscribe.exe")
            ),
            vec![MeetingApp::Discord, MeetingApp::Zoom]
        );

        let both = Observation {
            mic_users: vec![mic("zoom.exe", true)],
            ..with_capture(opened(vec![snap("discord.exe", "active")]))
        };
        assert_eq!(
            meeting_candidates(&both, None)[0].source,
            SignalSource::Microphone,
            "ConsentStore の使用中を、録音セッションより先に見る"
        );
        assert_eq!(diagnose(&both, None).verdict, Verdict::DesktopApp);

        let samples = [
            crate::mic_store::CaptureSample {
                process: r"C:\Program Files\Discord\Discord.exe".into(),
                pid: Some(4),
                state: 0,
            },
            crate::mic_store::CaptureSample {
                process: r"C:\Program Files\Discord\Discord.exe".into(),
                pid: Some(4),
                state: 1,
            },
        ];
        let signal = CaptureSignal::from_samples(&samples, true);
        assert!(!signal.complete);
        assert_eq!(signal.sessions, vec![snap("discord.exe", "active")]);
    }

    const SLACK_JOIN_AT: &str = "[11/28/26, 13:22:33:760]";
    const SLACK_LEAVE_AT: &str = "[11/28/26, 13:40:26:408]";

    /// 退出の行だけで、huddleState が STARTED かつ slack.exe が Active のハドルを終えない。
    /// そのあと参加の行が戻っても、同じ会議のままにする。
    // [MTG-220][MTG-068][MTG-130]
    #[test]
    fn a_slack_leave_while_started_and_capturing_does_not_end_the_meeting() {
        use crate::slack_log::SlackLineKind;

        let join = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        let leave = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        let mut tracker = start_slack_huddle(&join);
        assert_eq!(tracker.observe(&leave, None, 6_000), None);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));
        assert_eq!(
            tracker.observe(&leave, None, 6_000 + DEFAULT_END_GRACE_MS),
            None,
            "20 秒たっても終わらない"
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));
        let found = meeting_candidates(&leave, None);
        assert_eq!(found[0].source, SignalSource::SlackLog);
        assert!(!detect(&leave, None).unwrap().capture_only);

        // 退出のあと、猶予の内に参加の行が戻る。同じ会議を続ける。
        assert_eq!(tracker.observe(&join, None, 30_000), None);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));
        assert!(tracker.active().is_some());

        // プロセスの起動時刻が一度取れなくても、20 秒以内に戻れば終えない。
        let quiet_process = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            false,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        assert_eq!(tracker.observe(&quiet_process, None, 32_000), None);
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::SlackHuddle));
        assert_eq!(tracker.observe(&leave, None, 34_000), None);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));
    }

    /// 本当の終了（huddleState が STARTED 以外で、録音セッションが Active でない）は猶予のあとで終える。
    /// STARTED だけ、または Active だけでは、退出の行を残さない。
    // [MTG-214][MTG-217][MTG-222][MTG-223][MTG-008][MTG-130][MTG-133]
    #[test]
    fn a_real_slack_huddle_end_still_ends_the_meeting() {
        use crate::slack_log::SlackLineKind;

        let join = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        for state in ["NOT_STARTED", "ENDING", "SURVEY"] {
            let mut tracker = start_slack_huddle(&join);
            let leave = slack_huddle(
                SlackLineKind::Leave,
                SLACK_LEAVE_AT,
                true,
                Some(state),
                vec![snap("slack.exe", "inactive")],
            );
            assert_eq!(tracker.observe(&leave, None, 6_000), None, "{state}");
            assert_eq!(
                tracker.phase(),
                Phase::Fading(MeetingApp::SlackHuddle),
                "{state}"
            );
            assert_eq!(
                tracker.observe(&leave, None, 6_000 + DEFAULT_END_GRACE_MS),
                Some(MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                "{state}"
            );
        }

        // STARTED のままセッションが Active でなくなると、退出の行で終える。
        let mut dropped = start_slack_huddle(&join);
        let inactive = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "inactive")],
        );
        assert_eq!(
            dropped.observe(&inactive, None, 6_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );

        // セッションが Active でも、STARTED でなければ退出の行で終える。
        let mut not_started = start_slack_huddle(&join);
        let active_but_over = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            true,
            Some("NOT_STARTED"),
            vec![snap("slack.exe", "active")],
        );
        assert_eq!(
            not_started.observe(&active_but_over, None, 6_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );

        // 参加より前から slack.exe が動いていなければ、STARTED と Active があっても始めない。
        let unproven = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            false,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        assert!(detect(&unproven, None).is_none());
        assert_eq!(
            detect(
                &with_capture(opened(vec![snap("slack.exe", "active")])),
                None
            ),
            None
        );

        // 参加の行で STARTED のままなら、セッションが Inactive でも終えない。
        let mut joined = start_slack_huddle(&join);
        let join_quiet = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "inactive")],
        );
        assert_eq!(
            joined.observe(&join_quiet, None, 6_000 + DEFAULT_END_GRACE_MS),
            None
        );
        assert_eq!(joined.phase(), Phase::Active(MeetingApp::SlackHuddle));
    }

    /// 他人の参加の行（NOT_STARTED・PENDING・ENDING・SURVEY、または huddleState 未取得で非 Active・一覧取得不可）では
    /// 会議を開始せず、本人が参加（STARTED、または huddleState 未取得かつ Active）したときだけ開始する。
    /// 本人退出後に他人の参加の行が出ても再開しない。
    // [MTG-217][MTG-218][MTG-219][MTG-221][MTG-222][MTG-007][MTG-008][MTG-130][MTG-133][MTG-143][MTG-144][MTG-145]
    #[test]
    fn other_participant_join_does_not_start_and_missing_state_uses_active_capture() {
        use crate::slack_log::SlackLineKind;

        // 1. 他人の参加の行（NOT_STARTED・PENDING・ENDING・SURVEY）は、録音セッションの状態によらず候補にしない。
        for state in ["NOT_STARTED", "PENDING", "ENDING", "SURVEY"] {
            for sessions in [
                vec![],
                vec![snap("slack.exe", "inactive")],
                vec![snap("slack.exe", "active")],
            ] {
                let other_join = slack_huddle(
                    SlackLineKind::Join,
                    SLACK_JOIN_AT,
                    true,
                    Some(state),
                    sessions,
                );
                assert_eq!(
                    detect(&other_join, None),
                    None,
                    "{state} の参加の行は候補にしない"
                );
            }
        }

        // 1b. 参加の行が続いて退出まで進む会議を通しで流しても、huddleState が NOT_STARTED のまま・または None のまま
        //     録音セッションが Inactive のあいだは、開始イベントが一度も出ない。
        for state in [Some("NOT_STARTED"), None] {
            let mut full_meeting = MeetingTracker::default();
            let join_1 = slack_huddle(
                SlackLineKind::Join,
                "[11/28/26, 09:00:00:000]",
                true,
                state,
                vec![snap("slack.exe", "inactive")],
            );
            let join_2 = slack_huddle(
                SlackLineKind::Join,
                "[11/28/26, 09:00:06:000]",
                true,
                state,
                vec![snap("slack.exe", "inactive")],
            );
            let leave = slack_huddle(
                SlackLineKind::Leave,
                "[11/28/26, 09:00:40:000]",
                true,
                state,
                vec![snap("slack.exe", "inactive")],
            );
            for now in (0..=4_000).step_by(2_000) {
                assert_eq!(
                    full_meeting.observe(&join_1, None, now),
                    None,
                    "{state:?} {now}"
                );
            }
            for now in (6_000..=38_000).step_by(2_000) {
                assert_eq!(
                    full_meeting.observe(&join_2, None, now),
                    None,
                    "{state:?} {now}"
                );
            }
            for now in (40_000..=70_000).step_by(2_000) {
                assert_eq!(
                    full_meeting.observe(&leave, None, now),
                    None,
                    "{state:?} {now}"
                );
            }
            assert_eq!(full_meeting.phase(), Phase::Idle, "{state:?}");
            assert!(full_meeting.active().is_none(), "{state:?}");
        }

        // 2. 他人が始めたハドルに後から本人が参加し、退出後に再び他人の参加の行が出ても再開しない。
        let mut tracker = MeetingTracker::default();
        let other_not_started = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            Some("NOT_STARTED"),
            vec![],
        );
        let connecting = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            Some("PENDING"),
            vec![snap("slack.exe", "active")],
        );
        let user_started_no_capture = Observation {
            slack: Some(
                crate::slack_log::SlackView::log_room(SlackLineKind::Join, SLACK_JOIN_AT, true)
                    .with_huddle_state("STARTED"),
            ),
            capture: Some(CaptureSignal::failed()),
            ..Observation::default()
        };
        let user_left = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            true,
            Some("NOT_STARTED"),
            vec![snap("slack.exe", "inactive")],
        );

        assert_eq!(tracker.observe(&other_not_started, None, 0), None);
        assert_eq!(tracker.observe(&other_not_started, None, 10_000), None);
        assert_eq!(tracker.phase(), Phase::Idle);
        assert_eq!(tracker.observe(&connecting, None, 12_000), None);
        assert_eq!(tracker.observe(&connecting, None, 18_000), None);
        assert_eq!(tracker.phase(), Phase::Idle);

        // STARTED になれば、録音セッションの一覧を開けなくても 4 秒後に開始する。
        assert_eq!(
            tracker.observe(&user_started_no_capture, None, 20_000),
            None
        );
        assert_eq!(tracker.phase(), Phase::Confirming(MeetingApp::SlackHuddle));
        assert_eq!(
            tracker.observe(&user_started_no_capture, None, 24_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );

        assert_eq!(tracker.observe(&user_left, None, 30_000), None);
        assert_eq!(
            tracker.observe(&user_left, None, 30_000 + DEFAULT_END_GRACE_MS),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );

        // 本人の退出後に他人の参加の行が出ても再開しない。
        assert_eq!(tracker.observe(&other_not_started, None, 60_000), None);
        assert_eq!(tracker.observe(&other_not_started, None, 70_000), None);
        assert_eq!(tracker.phase(), Phase::Idle);

        // 2b. この PC で録音を始めたあと、この PC で退出して huddleState が NOT_STARTED（録音セッション非 Active）になり、
        //     退出の行が無く別の参加の行が続いても（別 PC で参加し続ける場合）、20 秒の猶予で終了する。
        let started_local = slack_huddle(
            SlackLineKind::Join,
            "[11/28/26, 11:00:00:000]",
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        let left_local_other_pc_join = slack_huddle(
            SlackLineKind::Join,
            "[11/28/26, 11:01:00:000]",
            true,
            Some("NOT_STARTED"),
            vec![snap("slack.exe", "inactive")],
        );
        let mut switch_pc = start_slack_huddle(&started_local);
        assert_eq!(
            switch_pc.observe(&left_local_other_pc_join, None, 6_000),
            None
        );
        assert_eq!(switch_pc.phase(), Phase::Fading(MeetingApp::SlackHuddle));
        assert_eq!(
            switch_pc.observe(
                &left_local_other_pc_join,
                None,
                4_000 + DEFAULT_END_GRACE_MS - 2_000
            ),
            None
        );
        assert_eq!(
            switch_pc.observe(
                &left_local_other_pc_join,
                None,
                4_000 + DEFAULT_END_GRACE_MS
            ),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );
        assert_eq!(switch_pc.phase(), Phase::Idle);

        // 3. huddleState が未取得（None）の参加の行は、slack.exe の録音セッションが Active のときだけ候補にする。
        let none_no_signal = Observation {
            slack: Some(crate::slack_log::SlackView::log_room(
                SlackLineKind::Join,
                SLACK_JOIN_AT,
                true,
            )),
            capture: None,
            ..Observation::default()
        };
        let none_failed = Observation {
            capture: Some(CaptureSignal::failed()),
            ..none_no_signal.clone()
        };
        let none_inactive = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            None,
            vec![snap("slack.exe", "inactive")],
        );
        let none_active = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            None,
            vec![snap("slack.exe", "active")],
        );
        assert_eq!(detect(&none_no_signal, None), None);
        assert_eq!(detect(&none_failed, None), None);
        assert_eq!(detect(&none_inactive, None), None);
        assert_eq!(
            detect(&none_active, None),
            Some(Detection::desktop(MeetingApp::SlackHuddle))
        );

        // 未取得 + Active で始まった会議は、60 秒以内の読み取り失敗では途切れず、60 秒超で終わる。
        let mut fallback_tracker = MeetingTracker::default();
        assert_eq!(fallback_tracker.observe(&none_active, None, 0), None);
        assert_eq!(
            fallback_tracker.observe(&none_active, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        assert_eq!(
            fallback_tracker.observe(&none_failed, None, 4_000 + CAPTURE_HOLD_MS),
            None
        );
        assert_eq!(
            fallback_tracker.phase(),
            Phase::Active(MeetingApp::SlackHuddle)
        );
        assert_eq!(
            fallback_tracker.observe(&none_failed, None, 4_000 + CAPTURE_HOLD_MS + 2_000),
            None
        );
        assert_eq!(
            fallback_tracker.phase(),
            Phase::Fading(MeetingApp::SlackHuddle)
        );
        assert_eq!(
            fallback_tracker.observe(
                &none_failed,
                None,
                4_000 + CAPTURE_HOLD_MS + DEFAULT_END_GRACE_MS
            ),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );
    }

    /// 読み残しと、60 秒以内の読み取り失敗では、退出を保留したハドルを終えない。
    /// 60 秒を過ぎて信号が無ければ、退出の行で終える。
    // [MTG-221][MTG-008][MTG-143][MTG-144][MTG-145]
    #[test]
    fn a_failed_capture_read_does_not_end_a_held_slack_leave_until_the_hold_expires() {
        use crate::slack_log::SlackLineKind;

        let join = slack_huddle(
            SlackLineKind::Join,
            SLACK_JOIN_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        let leave = slack_huddle(
            SlackLineKind::Leave,
            SLACK_LEAVE_AT,
            true,
            Some("STARTED"),
            vec![snap("slack.exe", "active")],
        );
        let mut tracker = start_slack_huddle(&join);
        assert_eq!(tracker.observe(&leave, None, 6_000), None);

        let partial = Observation {
            slack: leave.slack.clone(),
            capture: Some(CaptureSignal {
                opened: true,
                complete: false,
                sessions: vec![snap("slack.exe", "inactive")],
            }),
            ..Observation::default()
        };
        assert_eq!(
            tracker.observe(&partial, None, 8_000 + DEFAULT_END_GRACE_MS),
            None,
            "読み残しの Inactive では終えない"
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        let failed = Observation {
            slack: leave.slack.clone(),
            capture: Some(CaptureSignal::failed()),
            ..Observation::default()
        };
        assert_eq!(
            tracker.observe(&failed, None, 6_000 + CAPTURE_HOLD_MS),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));
        assert_eq!(
            tracker.observe(&failed, None, 6_000 + CAPTURE_HOLD_MS + 2_000),
            None
        );
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::SlackHuddle));
        assert_eq!(
            tracker.observe(
                &failed,
                None,
                6_000 + CAPTURE_HOLD_MS + DEFAULT_END_GRACE_MS
            ),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );
    }

    // [MTG-055]
    #[test]
    fn exe_name_handles_both_separators() {
        assert_eq!(exe_name(r"C:\A\Slack.EXE"), "slack.exe");
        assert_eq!(exe_name("/usr/bin/zoom"), "zoom");
        assert_eq!(exe_name("MSTeams_8wekyb3d8bbwe"), "msteams_8wekyb3d8bbwe");
        assert_eq!(
            exe_name(r"C:#Program Files#Google#Chrome#Application#Chrome.EXE"),
            "chrome.exe"
        );
    }

    /// システムドライブの Program Files・Program Files (x86)・Program Files\WindowsApps 配下の `.exe` で終わる ASCII 名と
    /// ストアアプリのパッケージ名（既知の発行元 ID 以外は `publisher` へ置換）だけを残し、
    /// 別ドライブ・ドライブ直下の WindowsApps・利用者のフォルダ配下・非 ASCII/空白/記号を含む名前・不正なパスは `other` にまとめる。
    // [LOG-025][LOG-060][MTG-155][MTG-160]
    #[test]
    fn safe_app_name_keeps_installed_ascii_and_store_packages_only() {
        let roots = InstallRoots::default_for_drive(b'c', Some(r"\Device\HarddiskVolume3"));

        // 残すもの: システムドライブの Program Files / Program Files (x86) / Program Files\WindowsApps の配下で ASCII 英数字と . _ - だけ
        // Program Files 配下のパスは、結果が実行環境のドライブ文字と NT デバイスパスで変わるため、固定の roots だけで確かめる。
        for (input, expected) in [
            (r"C:\Program Files\NewMeet\NewMeet.exe", "newmeet.exe"),
            (
                r"C:\Program Files (x86)\Vendor\Meet_Helper-2.1.exe",
                "meet_helper-2.1.exe",
            ),
            (
                r"C:\Program Files\WindowsApps\Vendor.NewMeet_1.2.3.0_x64__8wekyb3d8bbwe\app\MeetProc.exe",
                "meetproc.exe",
            ),
            // パスの書式の違い（/ 区切り、ConsentStore の # 区切り、\\?\・\\.\・\Device\HarddiskVolume）
            ("C:/Program Files/NewMeet/NewMeet.exe", "newmeet.exe"),
            (r"C:#Program Files#NewMeet#NewMeet.exe", "newmeet.exe"),
            (r"C:#Program Files (x86)#Vendor#App-1_0.exe", "app-1_0.exe"),
            (
                r"C:#Program Files#WindowsApps#Vendor.App_1.0.0.0_x64__8wekyb3d8bbwe#App.exe",
                "app.exe",
            ),
            (r"##?#C:#Program Files#NewMeet#NewMeet.exe", "newmeet.exe"),
            (r"##.#C:#Program Files#NewMeet#NewMeet.exe", "newmeet.exe"),
            (r"\\?\C:\Program Files\NewMeet\NewMeet.exe", "newmeet.exe"),
            (r"\\.\C:\Program Files\NewMeet\NewMeet.exe", "newmeet.exe"),
            (
                r"\Device\HarddiskVolume3\Program Files\NewMeet\NewMeet.exe",
                "newmeet.exe",
            ),
            (
                r"\Device\HarddiskVolume3\Program Files (x86)\Vendor\App-1_0.exe",
                "app-1_0.exe",
            ),
            (
                r"\Device\HarddiskVolume3\Program Files\WindowsApps\Vendor.App_1.0.0.0_x64__8wekyb3d8bbwe\App.exe",
                "app.exe",
            ),
            (
                r"#Device#HarddiskVolume3#Program Files#NewMeet#NewMeet.exe",
                "newmeet.exe",
            ),
        ] {
            assert_eq!(safe_app_name_with(input, &roots), expected, "{input}");
        }

        // 既知アプリとストアアプリのパッケージ名は、roots で結果が変わらないため、実機の roots でも確かめる。
        for (input, expected) in [
            // 既知アプリ・診断用の既知プロセスは利用者のフォルダや別ドライブでも残す
            (
                r"C:#Users#sample-user#AppData#Local#slack#slack.exe",
                "slack.exe",
            ),
            (r"D:\Program Files\Slack\slack.exe", "slack.exe"),
            (
                r"C:\Users\sample-user\AppData\Local\Vendor\Update.exe",
                "update.exe",
            ),
            // 既知ストアアプリとその正規化名
            ("91750D7E.Slack_8she8kybcnzg4", "91750d7e.slack_package"),
            ("91750d7e.slack_package", "91750d7e.slack_package"),
            (
                "com.tinyspeck.slackdesktop_8yrtsj140pw4g",
                "com.tinyspeck.slackdesktop_package",
            ),
            (
                "com.tinyspeck.slackdesktop_package",
                "com.tinyspeck.slackdesktop_package",
            ),
            ("MSTeams_8wekyb3d8bbwe", "msteams_package"),
            ("MSTeams_9x8y7z6w5v4u3", "msteams_package"),
            ("msteams_package", "msteams_package"),
            ("MicrosoftTeams_8wekyb3d8bbwe", "microsoftteams_package"),
            ("microsoftteams_package", "microsoftteams_package"),
            // 既知の発行元 ID を持つストアアプリのパッケージ名（発行元 ID ごと残す）
            (
                "Microsoft.Windows.VoiceRecorder_8wekyb3d8bbwe",
                "microsoft.windows.voicerecorder_8wekyb3d8bbwe",
            ),
            (
                "MicrosoftWindows.Client.CBS_cw5n1h2txyewy",
                "microsoftwindows.client.cbs_cw5n1h2txyewy",
            ),
            (
                "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
                "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
            ),
            (
                "91750D7E.SlackBeta_8she8kybcnzg4",
                "91750d7e.slackbeta_8she8kybcnzg4",
            ),
            (
                "Microsoft.SkypeApp_kzf8qxf38zg5c",
                "microsoft.skypeapp_kzf8qxf38zg5c",
            ),
            (
                "Vendor.NewMeet_1.2.3.4_x64__8wekyb3d8bbwe",
                "vendor.newmeet_1.2.3.4_x64__8wekyb3d8bbwe",
            ),
            // 自己署名など既知外の発行元 ID を持つ MSIX は、発行元 ID を固定の語 publisher に置き換える
            (
                "DevSample.MeetApp_9x8y7z6w5v4u3",
                "devsample.meetapp_publisher",
            ),
            ("devsample.meetapp_publisher", "devsample.meetapp_publisher"),
            (
                "DevSample.MeetApp_1.0.0.0_x64__9x8y7z6w5v4u3",
                "devsample.meetapp_1.0.0.0_x64__publisher",
            ),
            (
                "devsample.meetapp_1.0.0.0_x64__publisher",
                "devsample.meetapp_1.0.0.0_x64__publisher",
            ),
        ] {
            assert_eq!(safe_app_name_with(input, &roots), expected, "{input}");
            assert_eq!(safe_app_name(input), expected, "current roots: {input}");
        }

        // 自己署名 MSIX の発行元 ID は safe_recorded_app_name でも残らない
        assert_eq!(
            safe_recorded_app_name("DevSample.MeetApp_9x8y7z6w5v4u3"),
            "devsample.meetapp_publisher"
        );
        assert_eq!(
            safe_recorded_app_name("devsample.meetapp_publisher"),
            "devsample.meetapp_publisher"
        );

        // インストール先配下でも拡張子 .exe の無い名前は実行ファイル名ではないため other とし、
        // 再検証（safe_recorded_app_name）でストアアプリ名と誤判定されないようにする。
        for extensionless in [
            r"C:\Program Files\Vendor\MyApp_abcdefghijklm",
            r"C:\Program Files\Vendor\91750D7E.Slack_foo",
            r"C:\Program Files\Vendor\system",
            r"C:\Program Files\Vendor\.exe",
            r"C:#Program Files#Vendor#MyApp_abcdefghijklm",
        ] {
            let app = safe_app_name_with(extensionless, &roots);
            assert_eq!(app, "other", "{extensionless}");
            assert_eq!(safe_recorded_app_name(&app), app, "{extensionless}");
        }
        // .exe を持つ実行ファイル名は、名前にアンダースコアと 13 文字を含んでもそのまま保たれる。
        let installed_exe =
            safe_app_name_with(r"C:\Program Files\Vendor\MyApp_abcdefghijklm.exe", &roots);
        assert_eq!(installed_exe, "myapp_abcdefghijklm.exe");
        assert_eq!(safe_recorded_app_name(&installed_exe), installed_exe);
        // 既知名 kiroscribe は拡張子が無くても既知判定で残る。
        assert_eq!(
            safe_app_name_with(r"C:\Program Files\Kiroscribe\kiroscribe", &roots),
            "kiroscribe"
        );

        // other にまとめるもの: 別ドライブの Program Files・ドライブ直下の WindowsApps・別ボリューム・
        // 利用者フォルダ配下・対象外フォルダ・パス走査・UNC・空白/日本語/記号・単体の未知名
        // 別ドライブの Program Files と別ボリュームのパスは、結果が実行環境の roots で変わるため、固定の roots だけで確かめる。
        for rejected in [
            r"D:\Program Files\AcmeCustomer\custom-tool.exe",
            r"D:/Program Files/AcmeCustomer/custom-tool.exe",
            r"D:#Program Files#AcmeCustomer#custom-tool.exe",
            r"\\?\D:\Program Files\AcmeCustomer\custom-tool.exe",
            r"\\.\D:\Program Files\AcmeCustomer\custom-tool.exe",
            r"##?#D:#Program Files#AcmeCustomer#custom-tool.exe",
            r"D:\Program Files (x86)\Vendor\custom-tool.exe",
            r"D:\Program Files\WindowsApps\Vendor.NewMeet_1.2.3.0_x64__8wekyb3d8bbwe\MeetProc.exe",
            r"\Device\HarddiskVolume5\Program Files\NewMeet\NewMeet.exe",
            r"#Device#HarddiskVolume5#Program Files#NewMeet#NewMeet.exe",
            r"\Device\HarddiskVolume30\Program Files\NewMeet\NewMeet.exe",
        ] {
            assert_eq!(safe_app_name_with(rejected, &roots), "other", "{rejected}");
        }

        for rejected in [
            r"C:\WindowsApps\x\custom-tool.exe",
            r"C:#WindowsApps#x#custom-tool.exe",
            r"\\?\C:\WindowsApps\x\custom-tool.exe",
            r"C:\WindowsApps\Vendor.NewMeet_1.2.3.0_x64__8wekyb3d8bbwe\MeetProc.exe",
            r"D:\WindowsApps\x\custom-tool.exe",
            r"D:\WindowsApps\Vendor.NewMeet_1.2.3.0_x64__8wekyb3d8bbwe\MeetProc.exe",
            r"\Device\HarddiskVolume3\WindowsApps\x\custom-tool.exe",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\Program Files\NewMeet\NewMeet.exe",
            r"\\?\\Device\HarddiskVolume3\Program Files\NewMeet\NewMeet.exe",
            r"\??\C:\Program Files\NewMeet\NewMeet.exe",
            r"C:\Users\sample-user\Apps\PrivateMeet.exe",
            r"C:\Users\sample-user\AppData\Local\Programs\NewMeet\newmeet.exe",
            r"C:\Users\sample-user\AppData\Roaming\NewMeet\newmeet.exe",
            r"C:#Users#sample-user#AppData#Local#Secret#secret.exe",
            r"C:\Users\sample-user\Program Files\spoof.exe",
            r"C:\Users\sample-user\WindowsApps\spoof.exe",
            r"C:\Program Files\..\Users\sample-user\secret.exe",
            r"C:\Program Files\.\NewMeet\NewMeet.exe",
            r"C:\Program Files\\NewMeet\NewMeet.exe",
            r"\\server\share\Program Files\secret.exe",
            r"\\?\UNC\server\share\Program Files\secret.exe",
            r"D:\Tools\secret.exe",
            r"C:\Windows\System32\svchost.exe",
            r"Program Files\Vendor\relative.exe",
            r"C:\Program FilesOther\Vendor\app.exe",
            r"C:\Program Files\Vendor\My App.exe",
            r"C:\Program Files\Vendor\会議アプリ.exe",
            r"C:\Program Files\Vendor\app(1).exe",
            r"C:\Program Files\Vendor\foo#bar.exe",
            r"C:\Program Files\Vendor\",
            r"C:\Program Files\Vendor\..",
            r"C:\Program Files\Vendor\.",
            "My App_8wekyb3d8bbwe",
            "日本語.App_8wekyb3d8bbwe",
            "MSTeams_秘密",
            "audacity.exe",
            "corp_secret_tool",
            "Slack_",
            "",
        ] {
            assert_eq!(safe_app_name_with(rejected, &roots), "other", "{rejected}");
            assert_eq!(
                safe_app_name(rejected),
                "other",
                "current roots: {rejected}"
            );
        }

        // システムドライブが C: 以外の環境（例: E:）でも、指定ルートと対応ボリュームだけを許可する
        let custom_roots = InstallRoots {
            program_files: InstallRoot::from_path(
                r"E:\Program Files",
                Some(r"\Device\HarddiskVolume7".into()),
            ),
            program_files_x86: InstallRoot::from_path(
                r"E:\Program Files (x86)",
                Some(r"\Device\HarddiskVolume7".into()),
            ),
        };
        assert_eq!(
            safe_app_name_with(r"E:\Program Files\NewMeet\NewMeet.exe", &custom_roots),
            "newmeet.exe"
        );
        assert_eq!(
            safe_app_name_with(
                r"\Device\HarddiskVolume7\Program Files\WindowsApps\Vendor.App_1.0.0.0_x64__8wekyb3d8bbwe\App.exe",
                &custom_roots
            ),
            "app.exe"
        );
        assert_eq!(
            safe_app_name_with(r"C:\Program Files\NewMeet\NewMeet.exe", &custom_roots),
            "other"
        );
        assert_eq!(
            safe_app_name_with(
                r"\Device\HarddiskVolume3\Program Files\NewMeet\NewMeet.exe",
                &custom_roots
            ),
            "other"
        );
        assert_eq!(parse_system_drive("C:"), Some(b'c'));
        assert_eq!(parse_system_drive(r"E:\"), Some(b'e'));
        assert_eq!(parse_system_drive("invalid"), None);

        // 実機の roots では、検出したドライブと NT デバイスパスの配下だけを許可する
        let detected = current_install_roots();
        let pf = detected
            .program_files
            .as_ref()
            .expect("FOLDERID_ProgramFiles が解決できる");
        let pf_x86 = detected
            .program_files_x86
            .as_ref()
            .expect("FOLDERID_ProgramFilesX86 が解決できる");
        #[cfg(windows)]
        assert!(
            pf.device_volume.is_some(),
            "システムドライブの NT デバイスパスが解決できる"
        );
        let drive_of = |root: &InstallRoot| (root.drive as char).to_ascii_uppercase();
        let other_drive_of = |root: &InstallRoot| if root.drive == b'd' { 'E' } else { 'D' };
        for root in [pf, pf_x86] {
            let (drive, other_drive) = (drive_of(root), other_drive_of(root));
            let tail = format!(r"{}\NewMeet\NewMeet.exe", root.rel_path);
            assert_eq!(safe_app_name(&format!(r"{drive}:\{tail}")), "newmeet.exe");
            assert_eq!(safe_app_name(&format!(r"{other_drive}:\{tail}")), "other");
            if let Some(vol) = root.device_volume.as_deref() {
                assert_eq!(safe_app_name(&format!(r"{vol}\{tail}")), "newmeet.exe");
                assert_eq!(safe_app_name(&format!(r"{vol}999\{tail}")), "other");
            }
        }

        // diagnose の mic_in_use にも同じ規則が反映され、フルパス・利用者名・自己署名の発行元 ID は残らない
        let (drive, other_drive) = (drive_of(pf), other_drive_of(pf));
        let diag = diagnose(
            &Observation {
                mic_users: vec![
                    mic(
                        &format!(r"{drive}:\{}\NewMeet\NewMeet.exe", pf.rel_path),
                        true,
                    ),
                    mic("Vendor.NewMeet_8wekyb3d8bbwe", true),
                    mic("DevSample.MeetApp_9x8y7z6w5v4u3", true),
                    mic(
                        &format!(
                            r"{other_drive}:\{}\AcmeCustomer\custom-tool.exe",
                            pf.rel_path
                        ),
                        true,
                    ),
                    mic(r"C:\WindowsApps\x\local-tool.exe", true),
                    mic(r"C:\Users\sample-user\Apps\PrivateTool.exe", true),
                    mic(
                        &format!(r"{drive}:\{}\Vendor\会議 アプリ.exe", pf.rel_path),
                        true,
                    ),
                ],
                ..Observation::default()
            },
            None,
        );
        assert_eq!(diag.verdict, Verdict::NoMeetingApp);
        assert_eq!(
            diag.mic_in_use,
            vec![
                "devsample.meetapp_publisher".to_string(),
                "newmeet.exe".to_string(),
                "other".to_string(),
                "vendor.newmeet_8wekyb3d8bbwe".to_string(),
            ]
        );
    }

    // [MTG-133]
    #[test]
    fn slack_capture_after_log_loss_does_not_extend_zoom() {
        let mut tracker = MeetingTracker::default();
        let zoom = Observation {
            zoom_meeting_window: true,
            ..Observation::default()
        };
        tracker.observe(&zoom, None, 0);
        assert_eq!(
            tracker.observe(&zoom, None, 4_000),
            Some(MeetingEvent::started(MeetingApp::Zoom))
        );
        let mut slack = SlackView::microphone(SlackFallbackReason::NotFound);
        slack.removed_huddle = true;
        let obs = Observation {
            slack: Some(slack),
            ..with_capture(opened(vec![snap("slack.exe", "active")]))
        };
        assert_eq!(
            tracker.observe(&obs, None, 24_000),
            Some(MeetingEvent::Ended(MeetingApp::Zoom))
        );
    }

    // [MTG-133]
    #[test]
    fn slack_capture_does_not_extend_a_huddle_with_an_unreadable_start_or_timestamp() {
        for reason in [
            SlackFallbackReason::BadTimestamp,
            SlackFallbackReason::StartUnavailable,
        ] {
            let start = Observation {
                slack: Some(SlackView::microphone(SlackFallbackReason::NotFound)),
                mic_users: vec![mic("slack.exe", true)],
                ..Observation::default()
            };
            let mut tracker = start_slack_huddle(&start);
            let mut slack = SlackView::microphone(reason);
            slack.removed_huddle = true;
            let obs = Observation {
                slack: Some(slack),
                ..with_capture(opened(vec![snap("slack.exe", "active")]))
            };
            assert_eq!(
                tracker.observe(&obs, None, 24_000),
                Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
            );
        }
    }
}
