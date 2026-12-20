//! 設定の「会議の自動検出」に出す、信号の源ごとの状態。
//!
//! 判定（[`crate::meetings`]）は変えない。画面へ出すための読み取りだけを行う。
//! フルパス、窓やタブの題、Slack のログの本文は、この状態に入れない。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::browser_signals::BrowserView;
use crate::meetings::{desktop_app, MeetingApp, Observation};
use crate::slack_log::{SlackFallbackReason, SlackMode, SlackView};

/// Firefox 系に同梱する、署名済みの拡張機能のファイル名。
pub const SIGNED_XPI_NAME: &str = "kiroscribe-meeting-signals.xpi";

/// 設定に出すブラウザ。実行ファイルの名前は [`NOTICE_BROWSERS`] と同じ順。
const STATUS_BROWSERS: &[(&str, &str, &str)] = &[
    ("chrome", "chrome.exe", "Chrome"),
    ("edge", "msedge.exe", "Edge"),
    ("brave", "brave.exe", "Brave"),
    ("vivaldi", "vivaldi.exe", "Vivaldi"),
    ("opera", "opera.exe", "Opera"),
    ("arc", "arc.exe", "Arc"),
    ("firefox", "firefox.exe", "Firefox"),
    ("zen", "zen.exe", "Zen"),
];

/// マイクの使用の表示順。
const MIC_ORDER: &[MeetingApp] = &[
    MeetingApp::SlackHuddle,
    MeetingApp::Zoom,
    MeetingApp::Teams,
    MeetingApp::Discord,
];

/// ブラウザの拡張機能の接続。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserExtensionState {
    /// いま動いているプロセスから `hello` が届き、版は同梱のもの以上。
    Connected,
    /// `hello` が届いていない。
    Missing,
    /// `hello` の版が、同梱のものより古い。
    Outdated,
}

/// Slack を、ログとマイクのどちらで見ているか。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SlackSignalMode {
    /// ログで判定している。
    Log,
    /// ログが見つからないため、マイクの使用で判定している。
    LogMissing,
    /// 起動時刻を確認できないため、マイクの使用で判定している。
    StartUnavailable,
    /// ログの形が変わったため、マイクの使用で判定している。
    LogShapeChanged,
}

/// ブラウザ 1 つ分の、拡張機能の状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExtensionStatus {
    /// 画面が行を区別する名前（`zen` など）。
    pub id: String,
    /// 画面に出すブラウザの名前。
    pub label: String,
    pub state: BrowserExtensionState,
    /// `hello` の版。接続済みのときだけ入れる。無いときは null。
    pub version: Option<String>,
}

/// 信号の源ごとの状態。`revision` は、画面が古い知らせを捨てるための番号。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingSignalStatus {
    pub revision: u64,
    pub browsers: Vec<BrowserExtensionStatus>,
    pub slack: SlackSignalMode,
    pub zoom_window: bool,
    /// マイクを使っているデスクトップの会議アプリ。表示順は [`MIC_ORDER`]。
    pub microphone: Vec<MeetingApp>,
}

impl Default for MeetingSignalStatus {
    fn default() -> Self {
        Self::from_signals(&Observation::default(), "0.0.0")
    }
}

impl MeetingSignalStatus {
    /// 調べた様子から、画面に出す状態を作る。`bundled` は、同梱の拡張機能の版。
    pub fn from_signals(observation: &Observation, bundled: &str) -> Self {
        let browser = observation.browser.as_ref();
        Self {
            revision: 0,
            browsers: STATUS_BROWSERS
                .iter()
                .map(|(id, exe, label)| browser_status(id, exe, label, browser, bundled))
                .collect(),
            slack: slack_mode(observation.slack.as_ref()),
            zoom_window: observation.zoom_meeting_window,
            microphone: microphone_apps(observation),
        }
    }

    /// 番号以外が同じなら、知らせ直さない。
    pub fn same_view(&self, other: &Self) -> bool {
        self.browsers == other.browsers
            && self.slack == other.slack
            && self.zoom_window == other.zoom_window
            && self.microphone == other.microphone
    }
}

/// 拡張機能のフォルダを開けなかった理由。文にはパスを入れない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenInstallError {
    MissingChromium,
    MissingFirefox,
    OpenFailed,
}

impl OpenInstallError {
    pub fn message(self) -> &'static str {
        match self {
            Self::MissingChromium => "Chromium 系に読み込む拡張機能のフォルダがありません",
            Self::MissingFirefox => "Firefox 系に入れる署名済みの拡張機能がありません",
            Self::OpenFailed => "拡張機能を入れるフォルダを開けませんでした",
        }
    }
}

/// Chromium 系に読み込むフォルダと、Firefox 系の xpi があるフォルダ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallDirs {
    pub chromium: PathBuf,
    pub firefox: PathBuf,
}

/// `root` が、同梱の `browser-extension` フォルダであること。
/// どちらかが無いときは、フォルダを開かない。
pub fn install_dirs(root: &Path) -> Result<InstallDirs, OpenInstallError> {
    if !root.join("manifest.json").is_file() {
        return Err(OpenInstallError::MissingChromium);
    }
    let firefox = root.join("signed");
    if !firefox.join(SIGNED_XPI_NAME).is_file() {
        return Err(OpenInstallError::MissingFirefox);
    }
    Ok(InstallDirs {
        chromium: root.to_path_buf(),
        firefox,
    })
}

/// 2 つのフォルダを開く。片方が失敗しても、もう片方は開く。
/// フォルダが無いときは、開かずに戻る。一時ファイルは作らない。
pub fn open_install_dirs(
    root: &Path,
    mut open: impl FnMut(&Path) -> Result<(), ()>,
) -> Result<(), OpenInstallError> {
    let dirs = install_dirs(root)?;
    let chromium = open(&dirs.chromium);
    let firefox = open(&dirs.firefox);
    if chromium.is_ok() && firefox.is_ok() {
        Ok(())
    } else {
        Err(OpenInstallError::OpenFailed)
    }
}

fn browser_status(
    id: &str,
    exe: &str,
    label: &str,
    browser: Option<&BrowserView>,
    bundled: &str,
) -> BrowserExtensionStatus {
    let versions = browser
        .map(|view| hello_versions(view, exe))
        .unwrap_or_default();
    let (state, version) = extension_state(&versions, bundled);
    BrowserExtensionStatus {
        id: id.to_string(),
        label: label.to_string(),
        state,
        version,
    }
}

/// 終わっていないプロセスの、空でない `hello` の版。
fn hello_versions(view: &BrowserView, exe: &str) -> Vec<String> {
    view.processes
        .iter()
        .filter(|process| !process.ended && process.exe.eq_ignore_ascii_case(exe))
        .filter_map(|process| process.hello_version.as_deref())
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .map(str::to_string)
        .collect()
}

fn extension_state(versions: &[String], bundled: &str) -> (BrowserExtensionState, Option<String>) {
    if versions.is_empty() {
        return (BrowserExtensionState::Missing, None);
    }
    if versions
        .iter()
        .any(|version| version_older(version, bundled))
    {
        return (BrowserExtensionState::Outdated, None);
    }
    let shown = versions
        .iter()
        .min_by(|left, right| version_key(left).cmp(&version_key(right)));
    (BrowserExtensionState::Connected, shown.cloned())
}

/// 同梱の `manifest.json` から、拡張機能の版を読む。空や JSON でないときは `None`。
pub fn manifest_version(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let version = value.get("version")?.as_str()?.trim();
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

/// `hello` の版が同梱より古いか。数字と点以外の版は、古いとはみなさない。
fn version_older(hello: &str, bundled: &str) -> bool {
    let Some(hello) = parse_version(hello) else {
        return false;
    };
    let Some(bundled) = parse_version(bundled) else {
        return false;
    };
    let len = hello.len().max(bundled.len());
    for index in 0..len {
        let left = hello.get(index).copied().unwrap_or(0);
        let right = bundled.get(index).copied().unwrap_or(0);
        if left != right {
            return left < right;
        }
    }
    false
}

fn parse_version(text: &str) -> Option<Vec<u64>> {
    if text.is_empty() || text.starts_with('.') || text.ends_with('.') || text.contains("..") {
        return None;
    }
    if !text.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    text.split('.').map(|part| part.parse().ok()).collect()
}

/// 解析できる版を先に、小さい順に並べる。
fn version_key(text: &str) -> (u8, Vec<u64>, &str) {
    match parse_version(text) {
        Some(parts) => (0, parts, ""),
        None => (1, Vec::new(), text),
    }
}

fn slack_mode(slack: Option<&SlackView>) -> SlackSignalMode {
    match slack.map(|view| (view.mode, view.reason)) {
        None | Some((SlackMode::Log, _)) => SlackSignalMode::Log,
        Some((SlackMode::Microphone, Some(SlackFallbackReason::NotFound))) => {
            SlackSignalMode::LogMissing
        }
        Some((SlackMode::Microphone, Some(SlackFallbackReason::StartUnavailable))) => {
            SlackSignalMode::StartUnavailable
        }
        Some((SlackMode::Microphone, _)) => SlackSignalMode::LogShapeChanged,
    }
}

fn microphone_apps(observation: &Observation) -> Vec<MeetingApp> {
    let mut apps = Vec::new();
    for user in &observation.mic_users {
        if !user.in_use {
            continue;
        }
        push_mic_app(&mut apps, desktop_app(&user.id));
    }
    if let Some(capture) = observation
        .capture
        .as_ref()
        .filter(|capture| capture.opened)
    {
        for snap in &capture.sessions {
            if snap.state != "active" {
                continue;
            }
            let Some(app) = desktop_app(&snap.name) else {
                continue;
            };
            // Slack は録音セッションだけではハドルにしない。
            if app == MeetingApp::SlackHuddle {
                continue;
            }
            push_mic_app(&mut apps, Some(app));
        }
    }
    apps.sort_by_key(|app| {
        MIC_ORDER
            .iter()
            .position(|item| item == app)
            .unwrap_or(usize::MAX)
    });
    apps
}

fn push_mic_app(apps: &mut Vec<MeetingApp>, app: Option<MeetingApp>) {
    let Some(app) = app else {
        return;
    };
    if MIC_ORDER.contains(&app) && !apps.contains(&app) {
        apps.push(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_signals::{BrowserProcessSnap, NOTICE_BROWSERS};
    use crate::meetings::{CaptureSignal, CaptureSnap, MicUser};
    use crate::slack_log::SlackFallbackReason;
    use std::fs;

    // [MTG-062][IPC-004]
    #[test]
    fn slack_start_unavailable_has_a_distinct_status() {
        let view = SlackView::microphone(SlackFallbackReason::StartUnavailable);
        assert_eq!(
            serde_json::to_value(slack_mode(Some(&view))).unwrap(),
            "startUnavailable"
        );
    }

    fn process(exe: &str, version: Option<&str>, ended: bool) -> BrowserProcessSnap {
        BrowserProcessSnap {
            exe: exe.to_string(),
            pid: 10,
            started_at: "2026-11-29T00:00:00Z".to_string(),
            ended,
            hello_version: version.map(str::to_string),
            tabs: Vec::new(),
        }
    }

    const BUNDLED: &str = "0.4.3";

    fn view(processes: Vec<BrowserProcessSnap>) -> Observation {
        Observation {
            browser: Some(BrowserView { processes }),
            ..Observation::default()
        }
    }

    // [MTG-062]
    #[test]
    fn extension_status_is_connected_missing_or_outdated_per_browser() {
        assert_eq!(STATUS_BROWSERS.len(), NOTICE_BROWSERS.len());
        for (status, notice) in STATUS_BROWSERS.iter().zip(NOTICE_BROWSERS) {
            assert_eq!(status.1, notice.0);
            assert_eq!(status.2, notice.1);
        }

        let idle = MeetingSignalStatus::from_signals(&Observation::default(), BUNDLED);
        assert!(idle
            .browsers
            .iter()
            .all(|row| row.state == BrowserExtensionState::Missing));
        assert!(idle.browsers.iter().all(|row| row.version.is_none()));
        assert_eq!(idle.slack, SlackSignalMode::Log);
        assert!(!idle.zoom_window);
        assert!(idle.microphone.is_empty());

        let mixed = view(vec![
            process("zen.exe", Some("0.4.3"), false),
            process("brave.exe", Some("0.4.2"), false),
            process("firefox.exe", Some("0.4.4"), false),
            process("chrome.exe", Some("0.10.0"), false),
            process("msedge.exe", Some("0.4.3"), true),
            process("opera.exe", Some("  "), false),
            process("vivaldi.exe", Some("beta"), false),
        ]);
        let status = MeetingSignalStatus::from_signals(&mixed, BUNDLED);
        let row = |id: &str| status.browsers.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row("zen").state, BrowserExtensionState::Connected);
        assert_eq!(row("zen").version.as_deref(), Some("0.4.3"));
        assert_eq!(row("brave").state, BrowserExtensionState::Outdated);
        assert!(row("brave").version.is_none());
        assert_eq!(row("firefox").state, BrowserExtensionState::Connected);
        assert_eq!(row("firefox").version.as_deref(), Some("0.4.4"));
        assert_eq!(
            row("chrome").state,
            BrowserExtensionState::Connected,
            "桁の比較は数値"
        );
        assert_eq!(row("chrome").version.as_deref(), Some("0.10.0"));
        assert_eq!(
            row("edge").state,
            BrowserExtensionState::Missing,
            "終わったプロセスの hello は数えない"
        );
        assert_eq!(
            row("opera").state,
            BrowserExtensionState::Missing,
            "空の版は hello が届いていない"
        );
        assert_eq!(row("vivaldi").state, BrowserExtensionState::Connected);
        assert_eq!(row("vivaldi").version.as_deref(), Some("beta"));
        assert_eq!(row("arc").state, BrowserExtensionState::Missing);

        let both = view(vec![
            process("zen.exe", Some("0.4.2"), false),
            process("Zen.exe", Some("0.4.3"), false),
        ]);
        let zen = MeetingSignalStatus::from_signals(&both, BUNDLED);
        assert_eq!(
            zen.browsers
                .iter()
                .find(|row| row.id == "zen")
                .unwrap()
                .state,
            BrowserExtensionState::Outdated,
            "1 つでも古ければ入れ直す"
        );
    }

    // [MTG-062]
    #[test]
    fn slack_zoom_and_microphone_are_separate_signal_sources() {
        let missing = Observation {
            slack: Some(SlackView::microphone(SlackFallbackReason::NotFound)),
            ..Observation::default()
        };
        assert_eq!(
            MeetingSignalStatus::from_signals(&missing, BUNDLED).slack,
            SlackSignalMode::LogMissing
        );
        for reason in [
            SlackFallbackReason::BadTimestamp,
            SlackFallbackReason::MicWhileIdle,
        ] {
            let changed = Observation {
                slack: Some(SlackView::microphone(reason)),
                ..Observation::default()
            };
            assert_eq!(
                MeetingSignalStatus::from_signals(&changed, BUNDLED).slack,
                SlackSignalMode::LogShapeChanged
            );
        }
        let log = Observation {
            slack: Some(SlackView {
                mode: SlackMode::Log,
                reason: None,
                room: None,
                last_line: None,
                huddle_state: None,
                slack_running_before_join: false,
                removed_huddle: false,
            }),
            zoom_meeting_window: true,
            mic_users: vec![
                MicUser {
                    id: r"C:\Users\owner\Teams\ms-teams.exe".into(),
                    in_use: true,
                },
                MicUser {
                    id: "MSTeams_8wekyb3d8bbwe".into(),
                    in_use: true,
                },
                MicUser {
                    id: r"C:\Program Files\Zoom\cpthost.exe".into(),
                    in_use: false,
                },
                MicUser {
                    id: r"C:\chrome\chrome.exe".into(),
                    in_use: true,
                },
                MicUser {
                    id: "discord.exe".into(),
                    in_use: true,
                },
            ],
            ..Observation::default()
        };
        let status = MeetingSignalStatus::from_signals(&log, BUNDLED);
        assert_eq!(status.slack, SlackSignalMode::Log);
        assert!(status.zoom_window);
        assert_eq!(
            status.microphone,
            vec![MeetingApp::Teams, MeetingApp::Discord],
            "使用中の会議アプリだけを、決めた順で 1 つにまとめる"
        );
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("Users"), "フルパスを状態に入れない");
        assert!(
            !json.contains("ms-teams"),
            "実行ファイルのパスを状態に入れない"
        );
        assert!(!json.contains("MSTeams_"), "パッケージ名を状態に入れない");
        assert!(!json.contains('\\'));
    }

    /// 録音セッションが Active の Zoom・Teams・Discord も、マイクを使っている表示にする。
    /// Slack の録音セッションだけでは表示しない。
    // [MTG-062][MTG-064]
    #[test]
    fn an_active_capture_session_shows_the_desktop_meeting_app() {
        let discord = Observation {
            mic_users: vec![MicUser {
                id: "discord.exe".into(),
                in_use: false,
            }],
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![
                    CaptureSnap {
                        name: "discord.exe".into(),
                        state: "active".into(),
                    },
                    CaptureSnap {
                        name: "slack.exe".into(),
                        state: "active".into(),
                    },
                ],
            }),
            ..Observation::default()
        };
        assert_eq!(
            MeetingSignalStatus::from_signals(&discord, BUNDLED).microphone,
            vec![MeetingApp::Discord]
        );
    }

    // [MTG-062]
    #[test]
    fn manifest_version_reads_the_bundled_extension() {
        assert_eq!(
            manifest_version(r#"{"version":"0.5.1"}"#).as_deref(),
            Some("0.5.1")
        );
        assert_eq!(
            manifest_version(r#"{"version":" 0.5.1 "}"#).as_deref(),
            Some("0.5.1")
        );
        assert_eq!(manifest_version(r#"{"version":"  "}"#), None);
        assert_eq!(manifest_version("not json"), None);
    }

    // [MTG-062]
    #[test]
    fn version_compare_uses_numbers_and_ignores_unparsed_text() {
        assert!(version_older("0.4.2", "0.4.3"));
        assert!(version_older("0.5.0", "0.5.1"));
        assert!(!version_older("0.5.1", "0.5.1"));
        assert!(!version_older("0.4.3", "0.4.3"));
        assert!(!version_older("0.4.10", "0.4.3"));
        assert!(version_older("0.4", "0.4.3"));
        assert!(!version_older("0.4.3", "0.4"));
        assert!(!version_older("v0.4.2", "0.4.3"));
        assert!(!version_older("0.4.2", "latest"));
    }

    // [MTG-063]
    #[test]
    fn opening_install_folders_tries_both_and_leaves_no_files() {
        let root = std::env::temp_dir().join(format!("kiroscribe-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("signed")).unwrap();

        let mut called = false;
        let missing = open_install_dirs(&root, |_| {
            called = true;
            Ok(())
        });
        assert_eq!(missing, Err(OpenInstallError::MissingChromium));
        assert!(!called, "フォルダが無いときは開かない");

        fs::write(root.join("manifest.json"), "{}").unwrap();
        let missing_xpi = open_install_dirs(&root, |_| {
            called = true;
            Ok(())
        });
        assert_eq!(missing_xpi, Err(OpenInstallError::MissingFirefox));
        assert!(!called);

        fs::write(root.join("signed").join(SIGNED_XPI_NAME), "xpi").unwrap();
        let mut opened = Vec::new();
        let failed = open_install_dirs(&root, |path| {
            opened.push(path.to_path_buf());
            Err(())
        });
        assert_eq!(failed, Err(OpenInstallError::OpenFailed));
        assert_eq!(opened.len(), 2, "片方が失敗しても、もう片方を開く");
        assert_eq!(opened[0], root);
        assert_eq!(opened[1], root.join("signed"));

        let listing = || {
            let mut names = Vec::new();
            for entry in fs::read_dir(&root).unwrap() {
                names.push(entry.unwrap().file_name());
            }
            names.sort();
            names
        };
        let before_open = listing();
        opened.clear();
        open_install_dirs(&root, |path| {
            opened.push(path.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(opened.len(), 2);
        assert_eq!(listing(), before_open, "開く処理はファイルを残さない");
        for err in [
            OpenInstallError::MissingChromium,
            OpenInstallError::MissingFirefox,
            OpenInstallError::OpenFailed,
        ] {
            let message = err.message();
            assert!(
                !message.contains('\\') && !message.contains('/'),
                "{message}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }
}
