//! 会議の自動検出。
//!
//! 信号の源ごとに、いま参加中の会議の候補を作る。
//! - Slack のログ: 参加の行があり、その時刻より前から slack.exe が動いている間、Slack ハドルの候補
//! - マイクの使用: Zoom・Teams・Discord が使っている間、そのアプリの候補。Slack は、ログが使えないときに限る
//! - Zoom の会議の窓: zoom.exe の見えている窓のクラス名が会議の窓のとき、Zoom の候補（題は読まない）
//! - 窓の題: マイクを使っているブラウザの表示中のウィンドウが Google Meet などのとき、そのブラウザの候補
//!
//! 候補には、優先（デスクトップのアプリを先）・開始の確定・終了・切り替えを当てはめる。
//! 始まったデスクトップの会議は、そのアプリの候補（マイクの使用、Slack のログ、Zoom の会議の窓）がある間続く。
//! 優先で選んだ候補が同じサービスである間も続く。
//! ブラウザの会議は、始めたブラウザがマイクを使っている間も続く。
//!
//! Windows は、タスクバーのマイク表示のために、アプリごとのマイク使用状況をレジストリ
//! （CapabilityAccessManager）に記録している。それを数秒ごとに読む。
//! 判定（[`detect`]）と開始・終了の確定（[`MeetingTracker`]）は OS に依存しないのでテストできる。

use serde::{Deserialize, Serialize};

use crate::slack_log::SlackView;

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

/// 表示中のトップレベルウィンドウ。`exe` は実行ファイル名（小文字）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub exe: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    pub mic_users: Vec<MicUser>,
    pub windows: Vec<WindowInfo>,
    /// Slack のログを読んだ様子。無いときは、Slack のログの信号が無かったものとして扱う。
    pub slack: Option<SlackView>,
    /// zoom.exe の見えている会議の窓（最小化を含む）がある。
    /// クラス名は [`ZOOM_MEETING_WINDOW_CLASSES`]。題は持たない。
    pub zoom_meeting_window: bool,
}

/// マイクを使っていると、見えているウィンドウの題から会議を探すブラウザ（実行ファイル名、小文字）
pub(crate) const BROWSERS: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "vivaldi.exe",
    "opera.exe",
    "arc.exe",
];

/// パスの最後の要素（実行ファイル名）を小文字で返す。
pub fn exe_name(id: &str) -> String {
    id.rsplit(['\\', '/']).next().unwrap_or(id).to_lowercase()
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

/// ブラウザのウィンドウタイトル（表示中のタブ）から会議サービスを判定する。
pub fn web_meeting(title: &str) -> Option<MeetingApp> {
    let t = title.to_lowercase();
    let is_meet = t.contains("google meet")
        || t.starts_with("meet - ")
        || t.starts_with("meet – ")
        || t.starts_with("meet: ")
        || t.starts_with("meet：")
        || t.contains(" - meet - ")
        || t.contains("meet.google.com");
    if is_meet {
        return Some(MeetingApp::GoogleMeet);
    }
    if t.contains("slack") && (t.contains("huddle") || t.contains("ハドル")) {
        return Some(MeetingApp::SlackHuddle);
    }
    if t.contains("microsoft teams")
        && (t.contains("meeting") || t.contains("会議") || t.contains("call") || t.contains("通話"))
    {
        return Some(MeetingApp::Teams);
    }
    if t.contains("zoom") && (t.contains("meeting") || t.contains("ミーティング")) {
        return Some(MeetingApp::Zoom);
    }
    // ブラウザ版 Discord。ブラウザがマイクを使っていれば通話中
    if is_discord_web_title(&t) {
        return Some(MeetingApp::Discord);
    }
    None
}

/// ブラウザ版 Discord の画面のタブ名か（小文字にしたタイトルを渡す）。
///
/// Discord の画面のタブ名は「Discord | #雑談 | 開発チーム」か「#雑談 | 開発チーム - Discord」の形で、
/// 未読があると「(3) 」「• 」が前に付く。ウィンドウのタイトルでは、その後ろにブラウザの名前が付く。
/// 「discord」を含むだけのタイトル（Discord についての記事・検索結果・ヘルプのページ）は、会議とみなさない。
fn is_discord_web_title(lower_title: &str) -> bool {
    let mut tab = strip_browser_name(lower_title.trim());
    loop {
        if let Some(after) = tab.strip_prefix('•') {
            tab = after.trim_start();
        } else if let Some(after) = unread_count_prefix(tab) {
            tab = after.trim_start();
        } else {
            break;
        }
    }
    tab.starts_with("discord | ") || tab.ends_with(" | discord") || tab.ends_with(" - discord")
}

/// ウィンドウのタイトルの末尾に付くブラウザの名前（小文字）。Edge は、名前の途中に見えない空白を入れることがある。
const BROWSER_TITLE_SUFFIXES: &[&str] = &[
    "google chrome",
    "microsoft edge",
    "microsoft\u{200b} edge",
    "mozilla firefox",
    "brave",
    "vivaldi",
    "opera",
];

/// ウィンドウのタイトルの末尾の「 - Google Chrome」「 — Mozilla Firefox」などを除いて、タブ名だけにする。
fn strip_browser_name(lower_title: &str) -> &str {
    let last_separator = [" - ", " — ", " – "]
        .iter()
        .filter_map(|separator| lower_title.rfind(separator).map(|at| (at, separator.len())))
        .max();
    match last_separator {
        Some((at, len)) if BROWSER_TITLE_SUFFIXES.contains(&lower_title[at + len..].trim()) => {
            lower_title[..at].trim_end()
        }
        _ => lower_title,
    }
}

/// 先頭の「(3)」「(99+)」のような未読の数を除いた残りを返す。
fn unread_count_prefix(title: &str) -> Option<&str> {
    let inner = title.strip_prefix('(')?;
    let close = inner.find(')')?;
    let count = &inner[..close];
    let is_count = !count.is_empty() && count.chars().all(|c| c.is_ascii_digit() || c == '+');
    is_count.then(|| &inner[close + 1..])
}

/// 検出した会議。`via_browser` ならブラウザでの会議（タブのタイトルで判定した）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detection {
    pub app: MeetingApp,
    pub via_browser: bool,
    /// ブラウザでの会議なら、その会議を開いているブラウザの実行ファイル名（小文字。例: `chrome.exe`）。
    /// 会議が続いているかどうかは、このブラウザがマイクを使っているかで決める
    pub browser: Option<&'static str>,
}

impl Detection {
    /// デスクトップの会議アプリでの会議。
    pub fn desktop(app: MeetingApp) -> Self {
        Self {
            app,
            via_browser: false,
            browser: None,
        }
    }

    /// ブラウザでの会議。`exe` は、会議を開いているブラウザの実行ファイル名（一覧にないブラウザなら `None` になる）。
    pub fn in_browser(app: MeetingApp, exe: &str) -> Self {
        let exe = exe.to_lowercase();
        Self {
            app,
            via_browser: true,
            browser: BROWSERS.iter().copied().find(|browser| *browser == exe),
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
    /// Zoom の会議の窓のクラス名。
    ZoomWindow,
    /// マイクを使っているブラウザの窓の題。
    WindowTitle,
    /// Slack のログの参加の行。
    SlackLog,
}

/// 候補の識別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingIdentity {
    /// デスクトップのアプリ。
    Desktop(MeetingApp),
    /// 窓の題で見たブラウザの実行ファイル名（小文字。例: `chrome.exe`）。
    Browser(&'static str),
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
                Detection::desktop(self.service)
            }
            MeetingIdentity::Browser(exe) => Detection::in_browser(self.service, exe),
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

/// Slack のログがハドルへの参加を示しているとき、その候補。
fn slack_log_candidate(slack: Option<&SlackView>) -> Option<MeetingCandidate> {
    slack
        .filter(|slack| slack.in_huddle())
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

/// マイクを使っているブラウザの、会議の題の窓を、観測の順に候補にする。
/// マイクを使っているのとは別のブラウザの窓は、候補にしない。
fn window_title_candidates(
    observation: &Observation,
    mic_browsers: &[String],
) -> Vec<MeetingCandidate> {
    if mic_browsers.is_empty() {
        return Vec::new();
    }
    observation
        .windows
        .iter()
        .filter_map(|window| {
            let exe = window.exe.to_lowercase();
            if !mic_browsers.iter().any(|browser| browser == &exe) {
                return None;
            }
            let service = web_meeting(&window.title)?;
            let browser = BROWSERS.iter().copied().find(|name| *name == exe)?;
            Some(MeetingCandidate {
                service,
                identity: MeetingIdentity::Browser(browser),
                source: SignalSource::WindowTitle,
            })
        })
        .collect()
}

/// 信号の源ごとの候補。Slack のログ、マイクの使用、Zoom の会議の窓、窓の題の順で返す。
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
    if let Some(slack) = slack_log_candidate(observation.slack.as_ref()) {
        found.push(slack);
    }
    found.extend(microphone_candidates(&active, fallback));
    found.extend(zoom_window_candidates(observation));
    found.extend(window_title_candidates(
        observation,
        &browsers_in_use(&active),
    ));
    found
}

/// 候補に優先を当てて 1 つに決める。デスクトップのアプリを、窓の題より先にする。
pub fn choose_candidate(candidates: &[MeetingCandidate]) -> Option<MeetingCandidate> {
    candidates
        .iter()
        .copied()
        .find(|candidate| matches!(candidate.identity, MeetingIdentity::Desktop(_)))
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|candidate| candidate.source == SignalSource::WindowTitle)
        })
}

/// いま会議が始まっているかどうか。`own_exe` は自分自身（録音中の Kiroscribe）を除外するためのパス。
pub fn detect(observation: &Observation, own_exe: Option<&str>) -> Option<Detection> {
    choose_candidate(&meeting_candidates(observation, own_exe)).map(MeetingCandidate::to_detection)
}

/// 同じサービスの候補で、始まった会議を続けてよいか。
///
/// デスクトップの会議は、そのアプリの候補（マイクの使用、Slack のログ、Zoom の会議の窓）がある間も続ける。
/// 優先で選んだ候補が同じサービスである間も続ける。
/// ブラウザの会議を、始めたブラウザのマイクだけで続ける判定はしない（[`still_active`]）。
pub fn same_service_continues(meeting: &Detection, candidates: &[MeetingCandidate]) -> bool {
    let own_app = !meeting.via_browser && desktop_candidate(candidates, meeting.app);
    own_app
        || choose_candidate(candidates).is_some_and(|candidate| candidate.service == meeting.app)
}

fn desktop_candidate(candidates: &[MeetingCandidate], app: MeetingApp) -> bool {
    candidates
        .iter()
        .any(|candidate| matches!(candidate.identity, MeetingIdentity::Desktop(identity) if identity == app))
}

/// 始まった会議が続いているか。ブラウザでの会議は、別のタブに切り替えてタイトルが変わっても、
/// 会議を始めたブラウザがマイクを使い続けている間は続いているとみなす
/// （別のブラウザがマイクを使っていても、続きにはしない）。
/// デスクトップの会議は、そのアプリの候補（マイクの使用、Slack のログ、Zoom の会議の窓）がある間。
pub fn still_active(observation: &Observation, meeting: &Detection, own_exe: Option<&str>) -> bool {
    let active = active_mic_users(observation, own_exe);
    if meeting.via_browser {
        let in_use = browsers_in_use(&active);
        match meeting.browser {
            Some(browser) => in_use.iter().any(|exe| exe == browser),
            // どのブラウザの会議か分からないとき（通常は起きない）は、どれかのブラウザが使っていれば続きとする
            None => !in_use.is_empty(),
        }
    } else {
        desktop_candidate(&meeting_candidates(observation, own_exe), meeting.app)
    }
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
    pub fn name(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Confirming(_) => "confirming",
            Phase::Active(_) => "active",
            Phase::Fading(_) => "fading",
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    /// マイクを使っているアプリがない（Kiroscribe 自身を除く）
    NoMicUse,
    /// マイクを使っているのは、会議アプリでもブラウザでもない
    NoMeetingApp,
    /// ブラウザがマイクを使っているが、そのブラウザに会議のタブが見えない
    NoMeetingTab,
    /// デスクトップの会議アプリがマイクを使っている
    DesktopApp,
    /// Zoom の会議の窓がある（マイクは使っていない）
    ZoomWindow,
    /// マイクを使っているブラウザに、会議のタブが見えている
    BrowserTab,
    /// Slack のログが、ハドルへの参加を示している
    SlackLog,
}

impl Verdict {
    /// 利用者や開発者が読む説明。
    pub fn describe(self) -> &'static str {
        match self {
            Verdict::NoMicUse => "マイクを使っているアプリがない",
            Verdict::NoMeetingApp => "マイクを使っているのは、会議アプリでもブラウザでもない",
            Verdict::NoMeetingTab => {
                "ブラウザがマイクを使っているが、そのブラウザに会議のタブが見えない"
            }
            Verdict::DesktopApp => "会議アプリがマイクを使っている",
            Verdict::ZoomWindow => "Zoom の会議の窓がある",
            Verdict::BrowserTab => "マイクを使っているブラウザに、会議のタブが見えている",
            Verdict::SlackLog => "Slack のログがハドルへの参加を示している",
        }
    }
}

/// 1 回分の判定の様子（デバッグ用のログに書く）。なぜ会議とみなした・みなさなかったかを後から調べられるようにする。
/// ウィンドウのタイトルは入れない（「詳しい記録」のときだけ、[`browser_titles`] で別に書く）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    /// いまマイクを使っているアプリ（Kiroscribe 自身を除く）。実行ファイルの名前（小文字）か、ストアアプリのパッケージ名
    pub mic_in_use: Vec<String>,
    /// マイクを使っているブラウザの、表示中のウィンドウの数
    pub browser_windows: usize,
    pub verdict: Verdict,
    /// 会議とみなしたなら、その会議アプリ
    pub app: Option<MeetingApp>,
}

/// 記録やログに残すアプリの名前: パスなら実行ファイルの名前だけ（利用者の名前を含むフルパスは残さない）、
/// パッケージ名ならそのまま。
pub fn app_name(id: &str) -> String {
    if id.contains(['\\', '/']) {
        exe_name(id)
    } else {
        id.to_string()
    }
}

/// 判定の様子を調べる（判定そのものは [`detect`] と同じ）。
pub fn diagnose(observation: &Observation, own_exe: Option<&str>) -> Diagnosis {
    let active = active_mic_users(observation, own_exe);
    let mut mic_in_use: Vec<String> = active.iter().map(|u| app_name(&u.id)).collect();
    mic_in_use.sort();
    mic_in_use.dedup();
    let mic_browsers = browsers_in_use(&active);
    let browser_windows = observation
        .windows
        .iter()
        .filter(|w| mic_browsers.contains(&w.exe.to_lowercase()))
        .count();
    let zoom_mic = microphone_candidates(&active, false)
        .iter()
        .any(|candidate| candidate.service == MeetingApp::Zoom);
    let (verdict, app) = match detect(observation, own_exe) {
        Some(detection)
            if detection.app == MeetingApp::SlackHuddle
                && observation.slack.as_ref().is_some_and(SlackView::in_huddle) =>
        {
            (Verdict::SlackLog, Some(detection.app))
        }
        Some(detection) if detection.via_browser => (Verdict::BrowserTab, Some(detection.app)),
        Some(detection)
            if detection.app == MeetingApp::Zoom
                && observation.zoom_meeting_window
                && !zoom_mic =>
        {
            (Verdict::ZoomWindow, Some(detection.app))
        }
        Some(detection) => (Verdict::DesktopApp, Some(detection.app)),
        None if active.is_empty() => (Verdict::NoMicUse, None),
        None if mic_browsers.is_empty() => (Verdict::NoMeetingApp, None),
        None => (Verdict::NoMeetingTab, None),
    };
    Diagnosis {
        mic_in_use,
        browser_windows,
        verdict,
        app,
    }
}

/// マイクを使っているブラウザの、表示中のウィンドウのタイトル（「詳しい記録」のときだけログに書く）。
pub fn browser_titles(observation: &Observation, own_exe: Option<&str>) -> Vec<String> {
    let active = active_mic_users(observation, own_exe);
    let mic_browsers = browsers_in_use(&active);
    observation
        .windows
        .iter()
        .filter(|w| mic_browsers.contains(&w.exe.to_lowercase()))
        .map(|w| format!("{}: {}", w.exe.to_lowercase(), w.title))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingEvent {
    Started(MeetingApp),
    Ended(MeetingApp),
}

/// 検出結果の揺れを吸収して、会議の開始・終了を確定させる。
///
/// - 開始: 同じ会議が `start_confirm_ms` 続いたら（一瞬マイクを使っただけでは反応しない）
/// - 終了: 会議が見えなくなってから `end_grace_ms` たったら（タブの切り替えや一時的な中断では終わらせない）
/// - 切り替え: 会議が見えなくなって `end_grace_ms` たたないうちに、別のアプリの会議が `start_confirm_ms` 続いたら、
///   前の会議の終了を知らせ、次の回に新しい会議の開始を知らせる（別の会議を、前の会議の続きにしない）
#[derive(Debug, Clone)]
pub struct MeetingTracker {
    pub start_confirm_ms: i64,
    pub end_grace_ms: i64,
    candidate: Option<(Detection, i64)>,
    active: Option<Detection>,
    last_seen_ms: i64,
    /// 最後に調べた時刻
    last_tick_ms: i64,
}

impl Default for MeetingTracker {
    fn default() -> Self {
        Self {
            start_confirm_ms: 4_000,
            end_grace_ms: 20_000,
            candidate: None,
            active: None,
            last_seen_ms: 0,
            last_tick_ms: 0,
        }
    }
}

impl MeetingTracker {
    /// 進行中の会議。
    pub fn active(&self) -> Option<Detection> {
        self.active
    }

    /// `detected` はいま検出した会議、`continuing` は進行中の会議がまだ続いているか。
    /// 観測から呼ぶときは、[`still_active`] と [`same_service_continues`] のどちらが真でも真にする。
    pub fn tick(
        &mut self,
        detected: Option<Detection>,
        continuing: bool,
        now_ms: i64,
    ) -> Option<MeetingEvent> {
        self.last_tick_ms = now_ms;
        if let Some(active) = self.active {
            // 進行中の会議が続いている（同じアプリの会議がまた見えたときも、続きとみなす）。
            // その間に別の会議が見えても、新しい会議の開始にはしない
            if continuing || detected.is_some_and(|detection| detection.app == active.app) {
                self.last_seen_ms = now_ms;
                self.candidate = None;
                return None;
            }
            // 進行中の会議は見えなくなっている。その間に別のアプリの会議が続けて見えたら、前の会議を終わらせる
            // （新しい会議の開始は、候補を持ったまま、次の回に知らせる）
            match (detected, self.candidate) {
                (Some(detection), Some((candidate, since))) if candidate.app == detection.app => {
                    if now_ms - since >= self.start_confirm_ms {
                        self.active = None;
                        return Some(MeetingEvent::Ended(active.app));
                    }
                }
                (Some(detection), _) => self.candidate = Some((detection, now_ms)),
                (None, _) => self.candidate = None,
            }
            if now_ms - self.last_seen_ms >= self.end_grace_ms {
                self.active = None;
                return Some(MeetingEvent::Ended(active.app));
            }
            return None;
        }

        match detected {
            Some(detection) => match self.candidate {
                Some((candidate, since)) if candidate.app == detection.app => {
                    if now_ms - since >= self.start_confirm_ms {
                        self.active = Some(detection);
                        self.last_seen_ms = now_ms;
                        self.candidate = None;
                        return Some(MeetingEvent::Started(detection.app));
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
            (Some(active), _) if self.last_seen_ms == self.last_tick_ms => {
                Phase::Active(active.app)
            }
            (Some(active), _) => Phase::Fading(active.app),
            (None, Some((candidate, _))) => Phase::Confirming(candidate.app),
            (None, None) => Phase::Idle,
        }
    }

    /// 観測から候補を作り、優先で 1 つに決めてから、開始・終了の確定を進める。
    /// 続いているかは、始めた会議の信号（[`still_active`]）か、同じサービスの候補（[`same_service_continues`]）。
    pub fn observe(
        &mut self,
        observation: &Observation,
        own_exe: Option<&str>,
        now_ms: i64,
    ) -> Option<MeetingEvent> {
        let found = meeting_candidates(observation, own_exe);
        let detected = choose_candidate(&found).map(MeetingCandidate::to_detection);
        let continuing = self.active.is_some_and(|active| {
            still_active(observation, &active, own_exe) || same_service_continues(&active, &found)
        });
        self.tick(detected, continuing, now_ms)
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

    use super::{exe_name, MicUser, Observation, WindowInfo};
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

    fn process_exe(pid: u32, cache: &mut HashMap<u32, String>) -> String {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        if let Some(name) = cache.get(&pid) {
            return name.clone();
        }
        struct Opened(HANDLE);
        impl Drop for Opened {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { CloseHandle(self.0) };
                }
            }
        }
        let mut name = String::new();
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
                    name = exe_name(&String::from_utf16_lossy(&buf[..n]));
                }
            }
        }
        cache.insert(pid, name.clone());
        name
    }

    struct ListedWindow {
        pid: u32,
        class: String,
        title: Option<String>,
    }

    struct WindowCollect {
        want_titles: bool,
        windows: Vec<ListedWindow>,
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
            GetClassNameW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
            IsWindowVisible,
        };
        // 最小化の窓は WS_VISIBLE のままなので含む。見えない窓は含めない。
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let collect = &mut *(lparam as *mut WindowCollect);
        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        let class = utf16_prefix(&class_buf, class_len);
        let meeting_class = super::is_zoom_meeting_window_class(&class);
        let title = if collect.want_titles && !meeting_class {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                None
            } else {
                let mut buf = vec![0u16; len as usize + 1];
                let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                if copied <= 0 {
                    None
                } else {
                    Some(utf16_prefix(&buf, copied))
                }
            }
        } else {
            None
        };
        if title.is_none() && !meeting_class {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        collect.windows.push(ListedWindow { pid, class, title });
        1
    }

    /// 見えているトップレベル窓を調べる。
    ///
    /// 会議のクラス名は、マイクを使っていなくても読む。題は `want_titles` のときだけ読み、
    /// 会議のクラス名の窓では読まない。2 つ目の値は、zoom.exe の会議の窓があるか。
    fn scan_windows(want_titles: bool) -> (Vec<WindowInfo>, bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;
        let mut collect = WindowCollect {
            want_titles,
            windows: Vec::new(),
        };
        unsafe {
            EnumWindows(Some(collect_window), &mut collect as *mut _ as isize);
        }
        let mut cache = HashMap::new();
        let mut described = Vec::with_capacity(collect.windows.len());
        for row in collect.windows {
            let exe = process_exe(row.pid, &mut cache);
            described.push((exe, row.class, row.title));
        }
        let zoom_meeting_window = super::has_zoom_meeting_window(
            described
                .iter()
                .map(|(exe, class, _)| (exe.as_str(), class.as_str(), true)),
        );
        let windows = described
            .into_iter()
            .filter_map(|(exe, _, title)| title.map(|title| WindowInfo { exe, title }))
            .collect();
        (windows, zoom_meeting_window)
    }

    /// 表示中のトップレベルウィンドウのタイトルと実行ファイル名。
    pub fn list_windows() -> Vec<WindowInfo> {
        scan_windows(true).0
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
        // 題は、どれかのアプリがマイクを使っているときだけ読む。会議の窓のクラス名は、そのとき以外も読む。
        let want_titles = mic_users.iter().any(|user| user.in_use);
        let (windows, zoom_meeting_window) = scan_windows(want_titles);
        (
            Observation {
                mic_users,
                windows,
                slack: None,
                zoom_meeting_window,
            },
            store,
        )
    }

    #[cfg(test)]
    mod tests {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        use super::*;

        /// 本物と同じ形のキーをテスト用の場所に作って読む。デバッグ用のログに書く生の値（Stop の値と、開けたか）も読める
        // [MTG-020][LOG-005]
        #[test]
        fn reads_consent_store_layout() {
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let path = format!(
                r"Software\Kiroscribe-test-{}\microphone",
                std::process::id()
            );
            let (base, _) = hkcu.create_subkey(&path).unwrap();
            let (np, _) = base.create_subkey("NonPackaged").unwrap();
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
            // 実際のレジストリとウィンドウを読んでもパニックしない
            let _ = observe();
            let _ = list_windows();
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

    fn win(exe: &str, title: &str) -> WindowInfo {
        WindowInfo {
            exe: exe.into(),
            title: title.into(),
        }
    }

    const CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";

    fn app(d: Option<Detection>) -> Option<MeetingApp> {
        d.map(|d| d.app)
    }

    fn found(app: MeetingApp, via_browser: bool) -> Option<Detection> {
        Some(if via_browser {
            Detection::in_browser(app, "chrome.exe")
        } else {
            Detection::desktop(app)
        })
    }

    /// 判定の様子: なぜ会議とみなさなかったかを、理由の種類と、マイクを使っているアプリの名前で分かるようにする。
    /// フルパス（利用者の名前を含む）とウィンドウのタイトルは入れない。
    // [LOG-005]
    #[test]
    fn diagnosis_tells_why_a_meeting_was_or_was_not_detected() {
        let own = r"C:\Users\山田\AppData\Local\Kiroscribe\kiroscribe.exe";
        let none = diagnose(
            &Observation {
                mic_users: vec![mic(own, true)],
                windows: vec![],
                slack: None,
                zoom_meeting_window: false,
            },
            Some(own),
        );
        assert_eq!(none.verdict, Verdict::NoMicUse);
        assert!(none.mic_in_use.is_empty(), "Kiroscribe 自身は入れない");

        let other = diagnose(
            &Observation {
                mic_users: vec![mic(r"C:\Users\山田\Apps\Audacity.exe", true)],
                windows: vec![],
                slack: None,
                zoom_meeting_window: false,
            },
            None,
        );
        assert_eq!(
            (other.verdict, other.mic_in_use.clone()),
            (Verdict::NoMeetingApp, vec!["audacity.exe".to_string()])
        );

        let tabs = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, true)],
            windows: vec![
                win("chrome.exe", "受信トレイ - 山田 - Gmail - Google Chrome"),
                win("msedge.exe", "Meet - abc"),
            ],
            slack: None,
        };
        let no_tab = diagnose(&tabs, None);
        assert_eq!(no_tab.verdict, Verdict::NoMeetingTab);
        assert_eq!(
            no_tab.browser_windows, 1,
            "マイクを使っているブラウザのウィンドウだけを数える"
        );
        assert_eq!(no_tab.app, None);
        assert!(
            !format!("{no_tab:?}").contains("Gmail"),
            "タイトルは入れない"
        );
        assert_eq!(
            browser_titles(&tabs, None),
            vec!["chrome.exe: 受信トレイ - 山田 - Gmail - Google Chrome".to_string()]
        );

        let meet = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, true)],
            windows: vec![win("chrome.exe", "Meet - abc-defg-hij - Google Chrome")],
            slack: None,
        };
        let found = diagnose(&meet, None);
        assert_eq!(
            (found.verdict, found.app),
            (Verdict::BrowserTab, Some(MeetingApp::GoogleMeet))
        );

        let slack_mic = diagnose(
            &Observation {
                mic_users: vec![mic("com.tinyspeck.slackdesktop_8yrtsj140pw4g", true)],
                windows: vec![],
                slack: None,
                zoom_meeting_window: false,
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
            vec!["com.tinyspeck.slackdesktop_8yrtsj140pw4g".to_string()]
        );

        let mut fallback = Observation {
            mic_users: vec![mic("com.tinyspeck.slackdesktop_8yrtsj140pw4g", true)],
            windows: vec![],
            slack: Some(crate::slack_log::SlackView::microphone(
                crate::slack_log::SlackFallbackReason::NotFound,
            )),
            zoom_meeting_window: false,
        };
        let by_mic = diagnose(&fallback, None);
        assert_eq!(
            (by_mic.verdict, by_mic.app),
            (Verdict::DesktopApp, Some(MeetingApp::SlackHuddle))
        );
        fallback.slack = Some(crate::slack_log::SlackView::log_room(
            crate::slack_log::SlackLineKind::Join,
            "[11/28/26, 13:22:33:760]",
            true,
        ));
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
    // [LOG-005]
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
        assert_eq!(tracker.phase().name(), "fading");
        tracker.tick(None, true, 8_000);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::Zoom));
    }

    // [MTG-055][MTG-003][MTG-052]
    #[test]
    fn desktop_apps_using_mic_are_meetings() {
        let obs = |id: &str| Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(id, true)],
            windows: vec![],
            slack: None,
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
    }

    // [MTG-004]
    #[test]
    fn apps_not_using_mic_now_are_ignored() {
        let obs = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(r"C:\slack\slack.exe", false)],
            windows: vec![],
            slack: None,
        };
        assert_eq!(detect(&obs, None), None);
    }

    // [MTG-002][MTG-003]
    #[test]
    fn browser_meetings_are_detected_by_window_title() {
        let base = |title: &str| Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, true)],
            windows: vec![
                win("explorer.exe", "エクスプローラー"),
                win("chrome.exe", title),
            ],
            slack: None,
        };
        assert_eq!(
            detect(&base("Meet - abc-defg-hij - Google Chrome"), None),
            found(MeetingApp::GoogleMeet, true)
        );
        assert_eq!(
            app(detect(&base("Meet – 週次定例 - Google Chrome"), None)),
            Some(MeetingApp::GoogleMeet)
        );
        assert_eq!(
            app(detect(
                &base("ハドル: #dev - Acme - Slack - Google Chrome"),
                None
            )),
            Some(MeetingApp::SlackHuddle)
        );
        assert_eq!(
            detect(&base("Discord | #雑談 | 開発チーム - Google Chrome"), None),
            found(MeetingApp::Discord, true)
        );
        assert_eq!(
            app(detect(
                &base("#general | Acme - Discord - Google Chrome"),
                None
            )),
            Some(MeetingApp::Discord)
        );
        assert_eq!(
            detect(&base("YouTube - Google Chrome"), None),
            None,
            "会議以外のサイトでのマイク使用は無視"
        );
    }

    // [MTG-004]
    #[test]
    fn browser_title_needs_browser_using_mic() {
        let obs = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, false)],
            windows: vec![win("chrome.exe", "Meet - abc-defg-hij - Google Chrome")],
            slack: None,
        };
        assert_eq!(
            detect(&obs, None),
            None,
            "Meet を開いているだけでは会議中としない"
        );
    }

    // [MTG-005]
    #[test]
    fn own_process_is_excluded() {
        let own = r"C:\Users\me\AppData\Local\Kiroscribe\kiroscribe.exe";
        let obs = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(own, true), mic(CHROME, true)],
            windows: vec![win("chrome.exe", "Gmail - Google Chrome")],
            slack: None,
        };
        assert_eq!(detect(&obs, Some(own)), None);
        let obs = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(own, true), mic(r"C:\slack\slack.exe", true)],
            windows: vec![],
            slack: Some(crate::slack_log::SlackView::microphone(
                crate::slack_log::SlackFallbackReason::NotFound,
            )),
        };
        assert_eq!(
            app(detect(&obs, Some(&own.to_uppercase()))),
            Some(MeetingApp::SlackHuddle)
        );
    }

    // [MTG-009]
    #[test]
    fn browser_meeting_continues_after_switching_tabs() {
        let meet = Detection::in_browser(MeetingApp::GoogleMeet, "chrome.exe");
        // 別のタブ（資料）を見ていても、ブラウザがマイクを使っていれば続いている
        let switched = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, true)],
            windows: vec![win(
                "chrome.exe",
                "企画書 - Google ドキュメント - Google Chrome",
            )],
            slack: None,
        };
        assert_eq!(detect(&switched, None), None);
        assert!(still_active(&switched, &meet, None));
        // 通話を抜けてマイクを放したら終わり
        let left = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, false)],
            windows: switched.windows.clone(),
            slack: None,
        };
        assert!(!still_active(&left, &meet, None));
        // 会議を始めたブラウザがマイクを放したら、別のブラウザがマイクを使っていても終わり
        let other_browser = Observation {
            zoom_meeting_window: false,
            mic_users: vec![
                mic(CHROME, false),
                mic(
                    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                    true,
                ),
            ],
            windows: vec![win("msedge.exe", "音声入力のテスト - Microsoft Edge")],
            slack: None,
        };
        assert!(
            !still_active(&other_browser, &meet, None),
            "別のブラウザのマイクの使用を、会議の続きにしている"
        );
        // 2 つのブラウザが使っているときは、会議を始めたほうが使っているかで決まる
        let both = Observation {
            zoom_meeting_window: false,
            mic_users: vec![
                mic(CHROME, true),
                mic(
                    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                    true,
                ),
            ],
            windows: vec![],
            slack: None,
        };
        assert!(still_active(&both, &meet, None));
        assert!(!still_active(
            &both,
            &Detection::in_browser(MeetingApp::GoogleMeet, "firefox.exe"),
            None
        ));
    }

    // [MTG-009]
    #[test]
    fn desktop_meeting_continues_only_while_that_app_uses_mic() {
        let zoom = Detection::desktop(MeetingApp::Zoom);
        let obs = |zoom_in_use: bool| Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(r"C:\Zoom\bin\Zoom.exe", zoom_in_use), mic(CHROME, true)],
            windows: vec![],
            slack: None,
        };
        assert!(still_active(&obs(true), &zoom, None));
        assert!(
            !still_active(&obs(false), &zoom, None),
            "ブラウザがマイクを使っていても Zoom の会議は終わり"
        );
    }

    // [MTG-007][MTG-008][MTG-009]
    #[test]
    fn tracker_follows_observations_end_to_end() {
        let mut t = MeetingTracker::default();
        let in_meet = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, true)],
            windows: vec![win("chrome.exe", "Meet - abc-defg-hij - Google Chrome")],
            slack: None,
        };
        let other_tab = Observation {
            zoom_meeting_window: false,
            mic_users: vec![mic(CHROME, true)],
            windows: vec![win("chrome.exe", "Slack - Google Chrome")],
            slack: None,
        };
        let left = Observation::default();
        assert_eq!(t.observe(&in_meet, None, 0), None);
        assert_eq!(
            t.observe(&in_meet, None, 4_000),
            Some(MeetingEvent::Started(MeetingApp::GoogleMeet))
        );
        // タブを切り替えて 1 分たっても終わらない
        for s in 1..=30 {
            assert_eq!(t.observe(&other_tab, None, 4_000 + s * 2_000), None);
        }
        assert_eq!(t.observe(&left, None, 70_000), None);
        assert_eq!(
            t.observe(&left, None, 84_000),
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
            Some(MeetingEvent::Started(MeetingApp::GoogleMeet))
        );
        assert_eq!(app(t.active()), Some(MeetingApp::GoogleMeet));
        assert_eq!(t.tick(meet, true, 6_000), None, "開始は一度だけ");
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
            Some(MeetingEvent::Started(MeetingApp::SlackHuddle))
        );
    }

    // [MTG-008]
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

    /// 会議の検出が調べるのは、マイクを使っているアプリの名前、表示中のウィンドウのタイトル、
    /// Slack のログの様子、動いている slack.exe の起動時刻、Zoom の会議の窓のクラス名だけ。
    /// 調べるものを増やすときは、仕様（SEC-013）と一緒に見直す。
    // [SEC-013]
    #[test]
    fn detection_looks_only_at_mic_users_window_titles_slack_log_and_zoom_window_class() {
        let Observation {
            mic_users,
            windows,
            slack,
            zoom_meeting_window,
        } = observe();
        assert!(slack.is_none(), "ログの様子は、監視側が観測へ足す");
        for MicUser { id, in_use } in mic_users {
            let _: (String, bool) = (id, in_use);
        }
        for WindowInfo { exe, title } in windows {
            let _: (String, String) = (exe, title);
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
        ] {
            assert!(
                !code.contains(forbidden),
                "会議の検出が {forbidden} を使っている"
            );
        }
    }

    /// 見えている zoom.exe の会議のクラス名だけを候補にする。題では会議にしない。
    // [MTG-057][MTG-040]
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

        let titled = Observation {
            zoom_meeting_window: false,
            mic_users: vec![],
            windows: vec![win("zoom.exe", "Zoom Meeting")],
            slack: None,
        };
        assert_eq!(detect(&titled, None), None, "窓の題だけでは Zoom にしない");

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
            Some(MeetingEvent::Started(MeetingApp::Zoom))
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

    // [MTG-055]
    #[test]
    fn exe_name_handles_both_separators() {
        assert_eq!(exe_name(r"C:\A\Slack.EXE"), "slack.exe");
        assert_eq!(exe_name("/usr/bin/zoom"), "zoom");
        assert_eq!(exe_name("MSTeams_8wekyb3d8bbwe"), "msteams_8wekyb3d8bbwe");
    }
}
