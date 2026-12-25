//! 拡張機能が Native Messaging のホスト経由で書く、信号のファイル。
//!
//! Kiroscribe は 2 秒ごとに、前回の続きから最後の改行までを読んで閉じる。
//! 起動時は直近 75 秒の行でタブの状態を戻す。
//! `hello` は時刻によらず読み、接続状態にはプロセスごとの最後の版を使う。
//! どちらの読み方も、行の適用は `BrowserSignals::apply_line_at` だけを使う。
//! いま動いているプロセス（プロセス ID と起動時刻が合うもの）の行だけを使う。形の合わない行は捨てる。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// フレームの通知がこの時間届かなければ、そのフレームのマイクの数を 0 とみなす。
pub const STALE_MS: i64 = 75_000;

const MAX_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;
const SIGNALS_FILE: &str = "signals.jsonl";
const ROTATED_FILE: &str = "signals.1.jsonl";

/// 拡張機能が無いときに知らせるブラウザ（実行ファイルの名前と、知らせの文言に使う名前）。
pub const NOTICE_BROWSERS: &[(&str, &str)] = &[
    ("chrome.exe", "Chrome"),
    ("msedge.exe", "Edge"),
    ("brave.exe", "Brave"),
    ("vivaldi.exe", "Vivaldi"),
    ("opera.exe", "Opera"),
    ("arc.exe", "Arc"),
    ("firefox.exe", "Firefox"),
    ("zen.exe", "Zen"),
];

/// いま動いているプロセス。起動時刻は UNIX ミリ秒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcess {
    pub exe: String,
    pub pid: u32,
    pub started_ms: i64,
}

/// マイクの数が 1 以上のタブ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTab {
    pub exe: String,
    pub pid: u32,
    pub started_ms: i64,
    pub tab_id: u64,
    pub host: String,
    pub mic_count: u64,
}

/// 拡張機能が無いブラウザへの知らせ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionNotice {
    pub exe: &'static str,
    pub label: &'static str,
    pub message: String,
}

/// Kiroscribe を起動してから、知らせたブラウザの実行ファイル名。
#[derive(Debug, Default)]
pub struct ExtensionNotices {
    shown: BTreeSet<String>,
}

impl ExtensionNotices {
    /// 知らせてよいときだけ、まだ知らせていないブラウザを 1 つ返す。
    /// `allow` が偽のときは、知らせず、1 回にも数えない。
    pub fn next<S: AsRef<str>>(
        &mut self,
        mic_exes_in_use: &[S],
        browser: &BrowserView,
        allow: impl FnOnce() -> bool,
    ) -> Option<ExtensionNotice> {
        let mut allow = Some(allow);
        for (exe, label) in NOTICE_BROWSERS {
            if self.shown.contains(*exe) {
                continue;
            }
            let using = mic_exes_in_use
                .iter()
                .any(|name| name.as_ref().eq_ignore_ascii_case(exe));
            if !using || extension_connected(browser, exe) {
                continue;
            }
            let permitted = allow.take().is_none_or(|allow| allow());
            if !permitted {
                return None;
            }
            self.shown.insert((*exe).to_string());
            return Some(ExtensionNotice {
                exe,
                label,
                message: format!(
                    "{label} の会議を検出するには、Kiroscribe の拡張機能を入れてください"
                ),
            });
        }
        None
    }
}

/// その実行ファイルの、終わっていないプロセスから `hello` が届いている。
pub fn extension_connected(browser: &BrowserView, exe: &str) -> bool {
    browser.processes.iter().any(|process| {
        !process.ended && process.exe.eq_ignore_ascii_case(exe) && process.hello_version.is_some()
    })
}

/// 記録と再生に使う、拡張機能の通知の様子。欄が無いときは、この信号が無かったものとして読む。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserView {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<BrowserProcessSnap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserProcessSnap {
    pub exe: String,
    pub pid: u32,
    #[serde(rename = "startedAt")]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<BrowserTabSnap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserTabSnap {
    pub tab_id: u64,
    pub frames: Vec<BrowserFrameSnap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserFrameSnap {
    pub frame_id: u64,
    pub host: String,
    pub mic_count: u64,
    pub connection_count: u64,
    pub notified_at_ms: i64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// マイクの数が 1 以上のタブを、ホスト名の順が安定するように返す。
pub fn active_tabs(view: &BrowserView, at_ms: i64) -> Vec<ActiveTab> {
    let mut tabs = Vec::new();
    for process in &view.processes {
        if process.ended {
            continue;
        }
        let Some(started_ms) = parse_time(&process.started_at) else {
            continue;
        };
        for tab in &process.tabs {
            let mic_count: u64 = tab
                .frames
                .iter()
                .map(|frame| effective_mic(frame, at_ms))
                .sum();
            if mic_count < 1 {
                continue;
            }
            let Some(host) = tab_host(tab, at_ms) else {
                continue;
            };
            tabs.push(ActiveTab {
                exe: process.exe.clone(),
                pid: process.pid,
                started_ms,
                tab_id: tab.tab_id,
                host,
                mic_count,
            });
        }
    }
    tabs.sort_by(|left, right| {
        (left.exe.as_str(), left.pid, left.started_ms, left.tab_id).cmp(&(
            right.exe.as_str(),
            right.pid,
            right.started_ms,
            right.tab_id,
        ))
    });
    tabs
}

fn effective_mic(frame: &BrowserFrameSnap, at_ms: i64) -> u64 {
    if at_ms.saturating_sub(frame.notified_at_ms) > STALE_MS {
        0
    } else {
        frame.mic_count
    }
}

/// Zoom のサブドメインをログと記録に残すときの固定値（組織名のサブドメインを残さない）。
pub const ZOOM_SUBDOMAIN_HOST: &str = "*.zoom.us";

/// タブのサイト。最上位のフレーム（フレーム番号 0）のホスト名を優先する。
fn tab_host(tab: &BrowserTabSnap, at_ms: i64) -> Option<String> {
    if let Some(top) = tab.frames.iter().find(|frame| frame.frame_id == 0) {
        if is_recorded_target_host(&top.host) {
            return Some(top.host.clone());
        }
    }
    let mut hosts: Vec<&str> = tab
        .frames
        .iter()
        .filter(|frame| effective_mic(frame, at_ms) > 0 && is_recorded_target_host(&frame.host))
        .map(|frame| frame.host.as_str())
        .collect();
    hosts.sort_unstable();
    hosts.dedup();
    (hosts.len() == 1).then(|| hosts[0].to_string())
}

/// 記録や再生で受け入れる会議サイトのホスト名（Zoom のサブドメインの固定表現 [`ZOOM_SUBDOMAIN_HOST`] を含む）。
pub fn is_recorded_target_host(host: &str) -> bool {
    host == ZOOM_SUBDOMAIN_HOST || is_target_host(host)
}

/// 会議サイトのホスト名を、ログと記録に残す安全な固定値へ変換する。
/// Zoom のサブドメインは [`ZOOM_SUBDOMAIN_HOST`] にまとめ、既知外の値は `"other"` にする。
pub fn safe_host(host: &str) -> &'static str {
    match host {
        "meet.google.com" => "meet.google.com",
        "app.slack.com" => "app.slack.com",
        "discord.com" => "discord.com",
        "teams.microsoft.com" => "teams.microsoft.com",
        "teams.live.com" => "teams.live.com",
        "teams.cloud.microsoft" => "teams.cloud.microsoft",
        ZOOM_SUBDOMAIN_HOST => ZOOM_SUBDOMAIN_HOST,
        other if is_zoom_subdomain(other) => ZOOM_SUBDOMAIN_HOST,
        _ => "other",
    }
}

/// ブラウザの実行ファイル名を、既知のブラウザ名または `"other"` に変換する。
pub fn safe_browser_exe(name: &str) -> &'static str {
    let base = name.rsplit(['\\', '/']).next().unwrap_or(name);
    for &(exe, _) in NOTICE_BROWSERS {
        if base.eq_ignore_ascii_case(exe) {
            return exe;
        }
    }
    "other"
}

/// 拡張機能の通知のスナップショットから、既知以外のブラウザ名・Zoom サブドメイン・不正な版を取り除く。
pub fn sanitize_browser_view(view: &BrowserView) -> BrowserView {
    BrowserView {
        processes: view
            .processes
            .iter()
            .map(|process| BrowserProcessSnap {
                exe: safe_browser_exe(&process.exe).to_string(),
                pid: process.pid,
                started_at: if parse_time(&process.started_at).is_some() {
                    process.started_at.clone()
                } else {
                    String::new()
                },
                ended: process.ended,
                hello_version: process
                    .hello_version
                    .as_deref()
                    .filter(|version| is_safe_extension_version(version))
                    .map(str::to_string),
                tabs: process
                    .tabs
                    .iter()
                    .map(|tab| BrowserTabSnap {
                        tab_id: tab.tab_id,
                        frames: tab
                            .frames
                            .iter()
                            .map(|frame| BrowserFrameSnap {
                                frame_id: frame.frame_id,
                                host: safe_host(&frame.host).to_string(),
                                mic_count: frame.mic_count,
                                connection_count: frame.connection_count,
                                notified_at_ms: frame.notified_at_ms,
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// 拡張機能の版は数字で始まる ASCII 64 文字以内とし、点のない版も許可する。
pub(crate) fn is_safe_extension_version(version: &str) -> bool {
    version.len() <= 64
        && version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

pub(crate) fn parse_extension_version(text: &str) -> Option<Vec<u64>> {
    if text.is_empty() || text.starts_with('.') || text.ends_with('.') || text.contains("..") {
        return None;
    }
    if !text.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    text.split('.').map(|part| part.parse().ok()).collect()
}

/// 対象のサイトのホスト名か。`zoom.us` そのものは対象にしない。
pub fn is_target_host(host: &str) -> bool {
    matches!(
        host,
        "meet.google.com"
            | "app.slack.com"
            | "discord.com"
            | "teams.microsoft.com"
            | "teams.live.com"
            | "teams.cloud.microsoft"
    ) || is_zoom_subdomain(host)
}

fn is_zoom_subdomain(host: &str) -> bool {
    let Some(prefix) = host.strip_suffix(".zoom.us") else {
        return false;
    };
    if prefix.is_empty() || prefix.ends_with('.') {
        return false;
    }
    prefix.split('.').all(valid_label)
}

fn valid_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// 届いた行をタブの状態に足していく。
#[derive(Debug, Default)]
pub struct BrowserSignals {
    processes: BTreeMap<(u32, i64), ProcessState>,
}

#[derive(Debug, Clone)]
struct ProcessState {
    exe: String,
    started_at: String,
    hello_version: Option<String>,
    // 入れ直す前から開いているページや別のプロファイルに古い版が残る。
    legacy_seen: bool,
    tabs: BTreeMap<u64, BTreeMap<u64, FrameState>>,
}

#[derive(Debug, Clone)]
struct FrameState {
    host: String,
    mic_count: u64,
    connection_count: u64,
    notified_at_ms: i64,
    expires_at: Option<Instant>,
}

#[derive(Clone, Copy)]
struct PollTime {
    wall_ms: i64,
    instant: Instant,
}

impl PollTime {
    fn deadline(self) -> Instant {
        // 起動時も追記時も、時計の一時的な進みで期限を短くしない。
        self.instant + Duration::from_millis(STALE_MS as u64)
    }
}

impl FrameState {
    fn snapshot_mic(&self, now: PollTime) -> u64 {
        // PC の時計で失効する分は effective_mic が判定する。
        // 単調時計だけで期限を超えた場合は、今回の記録でマイク数を 0 にする。
        if now.wall_ms.saturating_sub(self.notified_at_ms) <= STALE_MS
            && self
                .expires_at
                .is_some_and(|deadline| now.instant > deadline)
        {
            0
        } else {
            self.mic_count
        }
    }
}

struct ParsedLine {
    received_at_ms: i64,
    exe: String,
    pid: u32,
    started_ms: i64,
    started_at: String,
    message: ParsedMessage,
}

enum ParsedMessage {
    Hello {
        version: String,
    },
    PageStart {
        tab_id: u64,
        frame_id: u64,
        host: String,
    },
    Mics {
        tab_id: u64,
        frame_id: u64,
        host: String,
        mic_count: u64,
        connection_count: u64,
    },
    TabLeft {
        tab_id: u64,
    },
    TabClosed {
        tab_id: u64,
    },
}

impl BrowserSignals {
    /// 1 行を適用する。形が合わない行、動いていないプロセスの行は捨てる。
    /// `startup` のときは、`hello` 以外で受け取った時刻が直近 75 秒より前の行も捨てる。
    pub fn apply_line(
        &mut self,
        line: &str,
        now_ms: i64,
        running: &[RunningProcess],
        startup: bool,
    ) {
        self.apply_line_at(
            line,
            PollTime {
                wall_ms: now_ms,
                instant: Instant::now(),
            },
            running,
            startup,
        );
    }

    fn apply_line_at(
        &mut self,
        line: &str,
        now: PollTime,
        running: &[RunningProcess],
        startup: bool,
    ) {
        let Some(parsed) = parse_line(line) else {
            return;
        };
        if !is_running(running, parsed.pid, parsed.started_ms) {
            return;
        }
        let hello = matches!(parsed.message, ParsedMessage::Hello { .. });
        if startup && !hello && now.wall_ms.saturating_sub(parsed.received_at_ms) > STALE_MS {
            return;
        }
        self.apply_parsed(parsed, now);
    }

    fn apply_parsed(&mut self, parsed: ParsedLine, now: PollTime) {
        let key = (parsed.pid, parsed.started_ms);
        let process = self.processes.entry(key).or_insert_with(|| ProcessState {
            exe: parsed.exe.clone(),
            started_at: parsed.started_at.clone(),
            hello_version: None,
            legacy_seen: false,
            tabs: BTreeMap::new(),
        });
        process.exe = parsed.exe;
        process.started_at = parsed.started_at;
        match parsed.message {
            ParsedMessage::Hello { version } => {
                process.legacy_seen |= parse_extension_version(&version)
                    .is_none_or(|parts| parts.as_slice() < &[0, 5, 2]);
                process.hello_version = Some(version);
            }
            ParsedMessage::PageStart {
                tab_id,
                frame_id,
                host,
            } => {
                let frames = process.tabs.entry(tab_id).or_default();
                if frame_id == 0 {
                    frames.clear();
                }
                frames.insert(
                    frame_id,
                    FrameState {
                        host,
                        mic_count: 0,
                        connection_count: 0,
                        notified_at_ms: parsed.received_at_ms,
                        expires_at: None,
                    },
                );
            }
            ParsedMessage::Mics {
                tab_id,
                frame_id,
                host,
                mic_count,
                connection_count,
            } => {
                // 再接続後の hello で、受信済みの通知の期限を変えない。
                let monotonic = process.hello_version.is_some() && !process.legacy_seen;
                process.tabs.entry(tab_id).or_default().insert(
                    frame_id,
                    FrameState {
                        host,
                        mic_count,
                        connection_count,
                        notified_at_ms: parsed.received_at_ms,
                        expires_at: monotonic.then(|| now.deadline()),
                    },
                );
            }
            ParsedMessage::TabLeft { tab_id } | ParsedMessage::TabClosed { tab_id } => {
                process.tabs.remove(&tab_id);
            }
        }
    }

    /// 動いていないプロセスのタブを消し、終わったことだけを残して状態から外す。
    pub fn sweep(&mut self, running: &[RunningProcess]) -> Vec<BrowserProcessSnap> {
        let mut ended = Vec::new();
        self.processes.retain(|&(pid, started_ms), process| {
            if is_running(running, pid, started_ms) {
                return true;
            }
            ended.push(BrowserProcessSnap {
                exe: process.exe.clone(),
                pid,
                started_at: process.started_at.clone(),
                ended: true,
                hello_version: process.hello_version.clone(),
                tabs: Vec::new(),
            });
            false
        });
        ended
    }

    pub fn view(&self, ended: &[BrowserProcessSnap]) -> BrowserView {
        self.view_at(
            ended,
            PollTime {
                wall_ms: chrono::Utc::now().timestamp_millis(),
                instant: Instant::now(),
            },
        )
    }

    fn view_at(&self, ended: &[BrowserProcessSnap], now: PollTime) -> BrowserView {
        let mut processes: Vec<BrowserProcessSnap> = self
            .processes
            .iter()
            .map(|(&(pid, _), process)| process.snap(pid, now))
            .collect();
        processes.extend(ended.iter().cloned());
        processes.sort_by(|left, right| {
            (&left.exe, left.pid, &left.started_at).cmp(&(&right.exe, right.pid, &right.started_at))
        });
        BrowserView { processes }
    }
}

impl ProcessState {
    fn snap(&self, pid: u32, now: PollTime) -> BrowserProcessSnap {
        let mut tabs: Vec<BrowserTabSnap> = self
            .tabs
            .iter()
            .map(|(&tab_id, frames)| {
                let mut frames: Vec<BrowserFrameSnap> = frames
                    .iter()
                    .map(|(&frame_id, frame)| BrowserFrameSnap {
                        frame_id,
                        host: frame.host.clone(),
                        mic_count: frame.snapshot_mic(now),
                        connection_count: frame.connection_count,
                        notified_at_ms: frame.notified_at_ms,
                    })
                    .collect();
                frames.sort_by_key(|frame| frame.frame_id);
                BrowserTabSnap { tab_id, frames }
            })
            .collect();
        tabs.sort_by_key(|tab| tab.tab_id);
        BrowserProcessSnap {
            exe: self.exe.clone(),
            pid,
            started_at: self.started_at.clone(),
            ended: false,
            hello_version: self.hello_version.clone(),
            tabs,
        }
    }
}

fn is_running(running: &[RunningProcess], pid: u32, started_ms: i64) -> bool {
    running
        .iter()
        .any(|process| process.pid == pid && process.started_ms == started_ms)
}

fn parse_line(line: &str) -> Option<ParsedLine> {
    let value: Value = serde_json::from_str(line).ok()?;
    let object = value.as_object()?;
    exact_keys(object, &["receivedAt", "browser", "message"])?;
    let received_at = object.get("receivedAt")?.as_str()?;
    let received_at_ms = parse_time(received_at)?;
    let browser = object.get("browser")?.as_object()?;
    exact_keys(browser, &["exe", "pid", "startedAt"])?;
    let exe = browser_exe(browser.get("exe")?.as_str()?)?;
    let pid = u32_id(browser.get("pid")?)?;
    let started_at = browser.get("startedAt")?.as_str()?.to_string();
    let started_ms = parse_time(&started_at)?;
    let message = parse_message(object.get("message")?)?;
    Some(ParsedLine {
        received_at_ms,
        exe,
        pid,
        started_ms,
        started_at,
        message,
    })
}

fn parse_message(value: &Value) -> Option<ParsedMessage> {
    let object = value.as_object()?;
    let kind = object.get("kind")?.as_str()?;
    match kind {
        "hello" => {
            exact_keys(object, &["kind", "version"])?;
            let version = object.get("version")?.as_str()?;
            is_safe_extension_version(version).then(|| ParsedMessage::Hello {
                version: version.to_string(),
            })
        }
        "page-start" => {
            exact_keys(object, &["kind", "tabId", "frameId", "host"])?;
            Some(ParsedMessage::PageStart {
                tab_id: id(object, "tabId")?,
                frame_id: id(object, "frameId")?,
                host: host_name(object)?,
            })
        }
        "mics" => {
            exact_keys(
                object,
                &[
                    "kind",
                    "tabId",
                    "frameId",
                    "host",
                    "micCount",
                    "connectionCount",
                ],
            )?;
            Some(ParsedMessage::Mics {
                tab_id: id(object, "tabId")?,
                frame_id: id(object, "frameId")?,
                host: host_name(object)?,
                mic_count: id(object, "micCount")?,
                connection_count: id(object, "connectionCount")?,
            })
        }
        "tab-left" => {
            exact_keys(object, &["kind", "tabId", "host"])?;
            host_name(object)?;
            Some(ParsedMessage::TabLeft {
                tab_id: id(object, "tabId")?,
            })
        }
        "tab-closed" => {
            exact_keys(object, &["kind", "tabId", "host"])?;
            host_name(object)?;
            Some(ParsedMessage::TabClosed {
                tab_id: id(object, "tabId")?,
            })
        }
        _ => None,
    }
}

fn exact_keys(object: &Map<String, Value>, keys: &[&str]) -> Option<()> {
    (object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))).then_some(())
}

fn id(object: &Map<String, Value>, key: &str) -> Option<u64> {
    let number = object.get(key)?.as_u64()?;
    (number <= MAX_SAFE_INTEGER).then_some(number)
}

fn u32_id(value: &Value) -> Option<u32> {
    let number = value.as_u64()?;
    u32::try_from(number).ok()
}

fn host_name(object: &Map<String, Value>) -> Option<String> {
    let host = object.get("host")?.as_str()?;
    is_target_host(host).then(|| host.to_string())
}

fn browser_exe(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > 260
        || name.contains(['\\', '/', '\n', '\r'])
        || name == "."
        || name == ".."
    {
        return None;
    }
    Some(name.to_lowercase())
}

pub fn parse_time(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// 信号のファイルを、前回の続きから読む。
pub struct BrowserSignalWatcher {
    dir: PathBuf,
    identity: Option<FileId>,
    offset: u64,
    caught_up: bool,
    signals: BrowserSignals,
}

impl BrowserSignalWatcher {
    /// `%LOCALAPPDATA%\dev.kiroscribe.desktop\browser-signals` を読む。
    pub fn system() -> Self {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default();
        Self::with_dir(base.join("dev.kiroscribe.desktop").join("browser-signals"))
    }

    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            identity: None,
            offset: 0,
            caught_up: false,
            signals: BrowserSignals::default(),
        }
    }

    /// 1 回読む。読めなかったときはファイルを閉じ、位置を進めずに、前の状態のまま次の回にやり直す。
    pub fn poll(&mut self, now_ms: i64, running: &[RunningProcess]) -> BrowserView {
        self.poll_at(now_ms, running, Instant::now)
    }

    fn poll_at(
        &mut self,
        now_ms: i64,
        running: &[RunningProcess],
        clock: impl Fn() -> Instant,
    ) -> BrowserView {
        let time = || PollTime {
            wall_ms: now_ms,
            instant: clock(),
        };
        // 期限の判定は調査開始時、通知の期限の起点は読み取り時とする。
        let now = time();
        if !self.caught_up {
            if self.catch_up(&time, running).is_ok() {
                self.caught_up = true;
            }
        } else {
            let _ = self.read_incremental(&time, running);
        }
        let ended = self.signals.sweep(running);
        self.signals.view_at(&ended, now)
    }

    fn catch_up(
        &mut self,
        time: &dyn Fn() -> PollTime,
        running: &[RunningProcess],
    ) -> io::Result<()> {
        let rotated = self.dir.join(ROTATED_FILE);
        if rotated.is_file() {
            if let Ok(file) = open_shared(&rotated) {
                let chunk = read_until_last_newline(&file, 0)?;
                drop(file);
                self.apply_chunk(&chunk.text, time(), running, true);
            }
        }
        let path = self.dir.join(SIGNALS_FILE);
        if !path.is_file() {
            self.identity = None;
            self.offset = 0;
            return Ok(());
        }
        let file = open_shared(&path)?;
        let id = file_identity(&file)?;
        let chunk = read_until_last_newline(&file, 0)?;
        drop(file);
        self.identity = Some(id);
        self.offset = chunk.next_offset;
        self.apply_chunk(&chunk.text, time(), running, true);
        Ok(())
    }

    fn read_incremental(
        &mut self,
        time: &dyn Fn() -> PollTime,
        running: &[RunningProcess],
    ) -> io::Result<()> {
        let path = self.dir.join(SIGNALS_FILE);
        if !path.is_file() {
            return Ok(());
        }
        let file = open_shared(&path)?;
        let id = file_identity(&file)?;
        let len = file.metadata()?.len();
        if self.identity.is_none() {
            let chunk = read_until_last_newline(&file, 0)?;
            drop(file);
            self.identity = Some(id);
            self.offset = chunk.next_offset;
            self.apply_chunk(&chunk.text, time(), running, false);
            return Ok(());
        }
        let rotated = self
            .identity
            .is_some_and(|old| old != id || len < self.offset);
        if rotated {
            if let Some(old) = self.identity {
                let previous = self.dir.join(ROTATED_FILE);
                if let Ok(previous_file) = open_shared(&previous) {
                    if file_identity(&previous_file).ok() == Some(old) {
                        let (rest, next_offset) = read_to_end(&previous_file, self.offset)?;
                        drop(previous_file);
                        self.offset = next_offset;
                        self.apply_chunk(&rest, time(), running, false);
                    }
                }
            }
            let chunk = read_until_last_newline(&file, 0)?;
            drop(file);
            self.identity = Some(id);
            self.offset = chunk.next_offset;
            self.apply_chunk(&chunk.text, time(), running, false);
            return Ok(());
        }
        let chunk = read_until_last_newline(&file, self.offset)?;
        drop(file);
        self.identity = Some(id);
        self.offset = chunk.next_offset;
        self.apply_chunk(&chunk.text, time(), running, false);
        Ok(())
    }

    fn apply_chunk(
        &mut self,
        text: &str,
        now: PollTime,
        running: &[RunningProcess],
        startup: bool,
    ) {
        for line in text.split('\n') {
            let line = line.trim_end_matches('\r');
            if !line.is_empty() {
                self.signals.apply_line_at(line, now, running, startup);
            }
        }
    }
}

struct Chunk {
    text: String,
    next_offset: u64,
}

fn read_until_last_newline(file: &File, offset: u64) -> io::Result<Chunk> {
    let bytes = read_bytes(file, offset)?;
    match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(pos) => Ok(Chunk {
            text: String::from_utf8_lossy(&bytes[..=pos]).into_owned(),
            next_offset: offset + pos as u64 + 1,
        }),
        None => Ok(Chunk {
            text: String::new(),
            next_offset: offset,
        }),
    }
}

fn read_to_end(file: &File, offset: u64) -> io::Result<(String, u64)> {
    let bytes = read_bytes(file, offset)?;
    let next_offset = offset + bytes.len() as u64;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), next_offset))
}

fn read_bytes(file: &File, offset: u64) -> io::Result<Vec<u8>> {
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn open_shared(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    options.open(path)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    volume: u64,
    index: u128,
}

fn file_identity(file: &File) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let index = (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow);
        Ok(FileId {
            volume: u64::from(info.dwVolumeSerialNumber),
            index,
        })
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(FileId {
            volume: meta.dev(),
            index: u128::from(meta.ino()),
        })
    }
}

/// いま動いているプロセス。Windows 以外では空（会議は検出しない）。
pub fn list_running_processes() -> Vec<RunningProcess> {
    #[cfg(windows)]
    {
        windows_processes::list()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
mod windows_processes {
    use std::collections::HashMap;

    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::RunningProcess;
    use crate::mic_store::filetime_to_unix_ms;

    struct Snapshot(HANDLE);

    impl Drop for Snapshot {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct Opened(HANDLE);

    impl Drop for Opened {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    pub fn list() -> Vec<RunningProcess> {
        let Ok(names) = snapshot() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (pid, exe) in names {
            let Some(started_ms) = started_ms(pid) else {
                continue;
            };
            found.push(RunningProcess {
                exe,
                pid,
                started_ms,
            });
        }
        found
    }

    fn snapshot() -> std::io::Result<HashMap<u32, String>> {
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let _guard = Snapshot(handle);
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut map = HashMap::new();
        unsafe {
            if Process32FirstW(handle, &mut entry) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            loop {
                let exe = utf16_name(&entry.szExeFile).to_lowercase();
                if !exe.is_empty() {
                    map.insert(entry.th32ProcessID, exe);
                }
                if Process32NextW(handle, &mut entry) == 0 {
                    break;
                }
            }
        }
        Ok(map)
    }

    fn utf16_name(buf: &[u16]) -> String {
        let end = buf.iter().position(|unit| *unit == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn started_ms(pid: u32) -> Option<i64> {
        unsafe {
            let opened = Opened(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
            if opened.0.is_null() {
                return None;
            }
            let mut created = FILETIME::default();
            let mut exit_time = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            if GetProcessTimes(
                opened.0,
                &mut created,
                &mut exit_time,
                &mut kernel,
                &mut user,
            ) == 0
            {
                return None;
            }
            let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
            Some(filetime_to_unix_ms(ticks))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STARTED: &str = "2026-11-29T00:00:00.000Z";

    fn running(pid: u32) -> RunningProcess {
        RunningProcess {
            exe: "zen.exe".into(),
            pid,
            started_ms: parse_time(STARTED).unwrap(),
        }
    }

    fn line(at: &str, message: &str) -> String {
        process_line(STARTED, at, message)
    }

    fn process_line(started: &str, at: &str, message: &str) -> String {
        format!(
            r#"{{"receivedAt":"{at}","browser":{{"exe":"zen.exe","pid":7,"startedAt":"{started}"}},"message":{message}}}"#
        )
    }

    fn at_ms(offset_ms: i64) -> String {
        let ms = parse_time(STARTED).unwrap() + offset_ms;
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn apply(signals: &mut BrowserSignals, text: &str, now_ms: i64, startup: bool) {
        let running = [running(7)];
        for raw in text.lines() {
            signals.apply_line(raw, now_ms, &running, startup);
        }
    }

    fn meet(signals: &BrowserSignals, now_ms: i64) -> Vec<ActiveTab> {
        active_tabs(&signals.view(&[]), now_ms)
    }

    /// 参加前の画面でも、フレームのマイクの合計が 1 以上なら候補にし、0・移動・閉じる・再読み込み・75 秒で消す。
    // [MTG-046][MTG-193][MTG-194]
    #[test]
    fn a_tab_is_active_while_its_frames_hold_a_microphone() {
        let start = parse_time(STARTED).unwrap();
        let now = start + 10_000;
        let mut signals = BrowserSignals::default();
        let hello = line(&at_ms(0), r#"{"kind":"hello","version":"0.4.3"}"#);
        let preview = line(
            &at_ms(1_000),
            r#"{"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":1}"#,
        );
        apply(&mut signals, &hello, now, false);
        apply(&mut signals, &preview, now, false);
        let tabs = meet(&signals, now);
        assert_eq!(tabs.len(), 1, "参加前の画面でもマイクがあれば候補");
        assert_eq!(tabs[0].host, "meet.google.com");
        assert_eq!(tabs[0].mic_count, 1);
        assert!(extension_connected(&signals.view(&[]), "zen.exe"));

        let iframe = line(
            &at_ms(2_000),
            r#"{"kind":"mics","tabId":3,"frameId":2,"host":"meet.google.com","micCount":1,"connectionCount":0}"#,
        );
        apply(&mut signals, &iframe, now, false);
        assert_eq!(meet(&signals, now)[0].mic_count, 2, "フレームの合計");

        let reload = line(
            &at_ms(3_000),
            r#"{"kind":"page-start","tabId":3,"frameId":0,"host":"meet.google.com"}"#,
        );
        apply(&mut signals, &reload, now, false);
        assert!(
            meet(&signals, now).is_empty(),
            "最上位のフレームの再読み込みで消す"
        );

        apply(&mut signals, &preview, now, false);
        let left = line(
            &at_ms(4_000),
            r#"{"kind":"tab-left","tabId":3,"host":"meet.google.com"}"#,
        );
        apply(&mut signals, &left, now, false);
        assert!(
            meet(&signals, now).is_empty(),
            "タブが対象のサイトから移ったら消す"
        );

        apply(&mut signals, &preview, now, false);
        let closed = line(
            &at_ms(5_000),
            r#"{"kind":"tab-closed","tabId":3,"host":"meet.google.com"}"#,
        );
        apply(&mut signals, &closed, now, false);
        assert!(meet(&signals, now).is_empty(), "タブを閉じたら消す");

        apply(&mut signals, &preview, now, false);
        let notified = start + 1_000;
        assert_eq!(meet(&signals, notified + STALE_MS).len(), 1);
        assert!(
            meet(&signals, notified + STALE_MS + 1).is_empty(),
            "75 秒届かなければマイクの数を 0 にする"
        );

        let zero = line(
            &at_ms(6_000),
            r#"{"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":0,"connectionCount":0}"#,
        );
        apply(&mut signals, &zero, now, false);
        assert!(
            meet(&signals, now).is_empty(),
            "マイクの合計が 0 なら候補にしない"
        );
    }

    // [MTG-201][LOG-005]
    #[test]
    fn hello_versions_survive_startup_and_incremental_reads() {
        for len in std::iter::once(1).chain(33..=64) {
            let version = "1".repeat(len);
            let message = serde_json::json!({"kind": "hello", "version": version});
            let hello = line(&at_ms(0), &message.to_string());
            for startup in [true, false] {
                let mut signals = BrowserSignals::default();
                apply(&mut signals, &hello, parse_time(STARTED).unwrap(), startup);
                let view = sanitize_browser_view(&signals.view(&[]));
                assert_eq!(view.processes[0].hello_version.as_ref(), Some(&version));
            }
        }
        for invalid in ["", "sk-example", "1/2", "1 2", "1.あ", &"1".repeat(65)] {
            assert!(!is_safe_extension_version(invalid));
        }
    }

    /// 起動時の復元と、続きからの読みは、同じ行の適用で同じタブの状態になる。
    /// 古い行は起動時だけ捨て、`hello` は時刻によらず戻す。形の合わない行と、動いていないプロセスは捨てる。
    // [MTG-047][MTG-199][MTG-201][MTG-202]
    #[test]
    fn startup_and_incremental_reads_apply_the_same_lines() {
        let start = parse_time(STARTED).unwrap();
        let now = start + 120_000;
        let recent = at_ms(60_000);
        let old = at_ms(0);
        let body = format!(
            "{}\n{}\nnot json\n{}\n{}\n",
            line(&old, r#"{"kind":"hello","version":"0.4.3"}"#),
            line(
                &old,
                r#"{"kind":"mics","tabId":1,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0}"#
            ),
            line(
                &recent,
                r#"{"kind":"mics","tabId":9,"frameId":0,"host":"discord.com","micCount":1,"connectionCount":0}"#
            ),
            line(
                &recent,
                r#"{"kind":"mics","tabId":9,"frameId":0,"host":"discord.com","micCount":1,"connectionCount":0,"extra":1}"#
            ),
        );
        let running = [running(7)];
        let mut from_startup = BrowserSignals::default();
        for raw in body.lines() {
            from_startup.apply_line(raw, now, &running, true);
        }
        let mut from_live = BrowserSignals::default();
        for raw in body.lines() {
            if raw.contains("\"tabId\":1") {
                continue;
            }
            from_live.apply_line(raw, now, &running, false);
        }
        let startup_tabs = active_tabs(&from_startup.view(&[]), now);
        let live_tabs = active_tabs(&from_live.view(&[]), now);
        assert_eq!(startup_tabs, live_tabs);
        assert_eq!(startup_tabs.len(), 1);
        assert_eq!(startup_tabs[0].tab_id, 9);
        assert_eq!(
            from_startup.view(&[]).processes[0].hello_version.as_deref(),
            Some("0.4.3"),
            "古い hello も戻す"
        );
        assert!(
            from_startup.view(&[]).processes[0]
                .tabs
                .iter()
                .all(|tab| tab.tab_id != 1),
            "75 秒より前のマイクは戻さない"
        );

        let mut dead = BrowserSignals::default();
        dead.apply_line(body.lines().next().unwrap(), now, &[], true);
        assert!(
            dead.view(&[]).processes.is_empty(),
            "動いていないプロセスは捨てる"
        );
    }

    /// ファイルは続きから読み、回したファイルの残りを読んでから新しいファイルに移る。
    /// 末尾の未完成の行は、次の回まで残す。読めなくてもファイルは閉じ、位置は進めない。
    // [MTG-047]
    #[test]
    fn the_watcher_reads_incrementally_and_across_rotation() {
        let dir = std::env::temp_dir().join(format!("kiroscribe-signals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SIGNALS_FILE);
        let start = parse_time(STARTED).unwrap();
        let now = start + 30_000;
        let running = [running(7)];
        let first = line(
            &at_ms(1_000),
            r#"{"kind":"mics","tabId":4,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0}"#,
        );
        std::fs::write(&path, format!("{first}\npartial")).unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(&dir);
        let view = watcher.poll(now, &running);
        assert_eq!(active_tabs(&view, now).len(), 1);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "読み取りではファイルを増やさない"
        );

        let second = line(
            &at_ms(2_000),
            r#"{"kind":"mics","tabId":5,"frameId":0,"host":"app.slack.com","micCount":1,"connectionCount":0}"#,
        );
        std::fs::write(&path, format!("{first}\n{second}\n")).unwrap();
        let view = watcher.poll(now, &running);
        let hosts: Vec<_> = active_tabs(&view, now)
            .into_iter()
            .map(|tab| tab.host)
            .collect();
        assert_eq!(
            hosts,
            vec!["meet.google.com".to_string(), "app.slack.com".to_string()]
        );

        let rotated = dir.join(ROTATED_FILE);
        std::fs::rename(&path, &rotated).unwrap();
        let third = line(
            &at_ms(3_000),
            r#"{"kind":"mics","tabId":6,"frameId":0,"host":"teams.microsoft.com","micCount":1,"connectionCount":0}"#,
        );
        std::fs::write(&path, format!("{third}\n")).unwrap();
        let view = watcher.poll(now, &running);
        let hosts: Vec<_> = active_tabs(&view, now)
            .into_iter()
            .map(|tab| tab.tab_id)
            .collect();
        assert_eq!(
            hosts,
            vec![4, 5, 6],
            "回したファイルの残りと、新しいファイルの両方"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// プロセスが終わったら、そのタブの候補を消す。
    // [MTG-193]
    #[test]
    fn a_tab_ends_when_its_browser_process_ends() {
        let start = parse_time(STARTED).unwrap();
        let now = start + 5_000;
        let mut signals = BrowserSignals::default();
        let row = line(
            &at_ms(1_000),
            r#"{"kind":"mics","tabId":1,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0}"#,
        );
        signals.apply_line(&row, now, &[running(7)], false);
        assert_eq!(meet(&signals, now).len(), 1);
        let ended = signals.sweep(&[]);
        assert!(ended[0].ended);
        assert!(ended[0].tabs.is_empty());
        assert!(active_tabs(&signals.view(&ended), now).is_empty());
    }

    /// 拡張機能の `hello` が無いブラウザがマイクを使ったら、起動してからブラウザごとに 1 回だけ知らせる。
    /// 知らせない条件のあいだは、1 回に数えない。
    // [MTG-203]
    #[test]
    fn a_browser_without_the_extension_is_announced_once() {
        let mut notices = ExtensionNotices::default();
        let connected = BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: "chrome.exe".into(),
                pid: 1,
                started_at: STARTED.into(),
                ended: false,
                hello_version: Some("0.4.3".into()),
                tabs: Vec::new(),
            }],
        };
        assert!(notices.next(&["chrome.exe"], &connected, || true).is_none());
        let empty = BrowserView::default();
        assert!(notices.next(&["chrome.exe"], &empty, || false).is_none());
        let first = notices.next(&["chrome.exe"], &empty, || true).unwrap();
        assert_eq!(
            first.message,
            "Chrome の会議を検出するには、Kiroscribe の拡張機能を入れてください"
        );
        assert!(
            notices.next(&["chrome.exe"], &empty, || true).is_none(),
            "1 回だけ"
        );
        let zen = notices.next(&["ZEN.EXE"], &empty, || true).unwrap();
        assert_eq!(
            zen.message,
            "Zen の会議を検出するには、Kiroscribe の拡張機能を入れてください"
        );
        assert!(notices.next(&["notepad.exe"], &empty, || true).is_none());
    }

    const MIC: &str = r#"{"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":1}"#;

    fn write_signal(dir: &Path, offset: i64, message: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join(SIGNALS_FILE))
            .unwrap();
        writeln!(file, "{}", line(&at_ms(offset), message)).unwrap();
    }

    fn hello(dir: &Path, version: &str) {
        write_signal(
            dir,
            0,
            &format!(r#"{{"kind":"hello","version":"{version}"}}"#),
        );
    }

    fn instant(elapsed_ms: i64) -> Instant {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *START.get_or_init(Instant::now) + Duration::from_millis(elapsed_ms.try_into().unwrap())
    }

    fn poll_mic(watcher: &mut BrowserSignalWatcher, offset: i64, elapsed_ms: i64) -> bool {
        let now = parse_time(STARTED).unwrap() + offset;
        !active_tabs(
            &watcher.poll_at(now, &[running(7)], || instant(elapsed_ms)),
            now,
        )
        .is_empty()
    }

    // [MTG-195][MTG-196][MTG-200]
    #[test]
    fn rollback_preserves_notification_age_for_monotonic_heartbeats() {
        for version in ["0.5.2", "0.5.10", "1.0.0"] {
            for rollback in [1_000, 30_000, 600_000, 3_600_000] {
                let dir = tempfile::tempdir().unwrap();
                hello(dir.path(), version);
                write_signal(dir.path(), 0, MIC);
                let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
                assert!(poll_mic(&mut watcher, 0, 0));
                assert!(poll_mic(&mut watcher, 50_000, 50_000));
                assert!(poll_mic(&mut watcher, 50_000 - rollback, 50_000));
                assert!(poll_mic(&mut watcher, 75_000 - rollback, 75_000));
                assert!(!poll_mic(&mut watcher, 75_001 - rollback, 75_001));
                assert!(!poll_mic(&mut watcher, -2 * rollback, 75_002));
            }
        }
    }

    // [MTG-197]
    #[test]
    fn rollback_keeps_legacy_and_unknown_senders_active_until_their_next_heartbeat() {
        for version in [None, Some("0.5.1"), Some("0.5.2-beta"), Some("0.4.99")] {
            for rollback in [30_000, 600_000] {
                let dir = tempfile::tempdir().unwrap();
                if let Some(version) = version {
                    hello(dir.path(), version);
                }
                write_signal(dir.path(), 0, MIC);
                let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
                assert!(poll_mic(&mut watcher, 2_000, 2_000));
                hello(dir.path(), "0.5.2");
                for offset in (2_000 - rollback..5_000).step_by(2_000) {
                    assert!(poll_mic(&mut watcher, offset, offset + rollback));
                }
                assert!(poll_mic(&mut watcher, 75_000, 75_000 + rollback));
                assert!(!poll_mic(&mut watcher, 75_001, 75_001 + rollback));
            }
        }
    }

    // [MTG-195][MTG-196][MTG-200]
    #[test]
    fn rollback_gives_a_new_notification_its_full_lifetime() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        assert!(poll_mic(&mut watcher, 60_000, 60_000));
        write_signal(dir.path(), -540_000, MIC);
        assert!(poll_mic(&mut watcher, -540_000, 60_000));
        assert!(poll_mic(&mut watcher, -465_000, 135_000));
        for offset in (-465_000..=-385_000).step_by(5_000) {
            write_signal(dir.path(), offset, MIC);
            assert!(poll_mic(&mut watcher, offset, offset + 600_000));
        }
        assert!(poll_mic(&mut watcher, -310_000, 290_000));
        assert!(!poll_mic(&mut watcher, -309_999, 290_001));
    }

    // [MTG-200]
    #[test]
    fn rollback_limits_future_timestamps_but_allows_concurrent_writes() {
        // 調査中の追記は受信時刻以降に読み、時計が戻る前の通知は調査開始時に読む。
        for (received, read_at, deadline) in [(300, 300, 75_300), (600_000, 0, 75_000)] {
            let dir = tempfile::tempdir().unwrap();
            hello(dir.path(), "0.5.2");
            write_signal(dir.path(), received, MIC);
            let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
            let start = parse_time(STARTED).unwrap();
            let elapsed = std::cell::Cell::new(0);
            let view = watcher.poll_at(start, &[running(7)], || instant(elapsed.replace(read_at)));
            assert!(!active_tabs(&view, start).is_empty());
            assert!(poll_mic(&mut watcher, 2_000, 2_000));
            assert!(poll_mic(&mut watcher, deadline, deadline));
            let view = watcher.poll_at(
                parse_time(STARTED).unwrap() + deadline + 1,
                &[running(7)],
                || instant(deadline + 1),
            );
            let frame = &view.processes[0].tabs[0].frames[0];
            assert_eq!(
                frame.notified_at_ms,
                parse_time(STARTED).unwrap() + received
            );
            assert!(active_tabs(&view, parse_time(STARTED).unwrap() + deadline + 1).is_empty());
        }
    }

    // [MTG-195]
    #[test]
    fn rollback_preserves_age_across_reconnects_and_multiple_clock_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        assert!(poll_mic(&mut watcher, 0, 0));
        assert!(poll_mic(&mut watcher, 20_000, 20_000));
        hello(dir.path(), "0.5.1");
        assert!(poll_mic(&mut watcher, -10_000, 20_000));
        assert!(poll_mic(&mut watcher, 10_000, 40_000));
        assert!(poll_mic(&mut watcher, -590_000, 40_000));
        assert!(poll_mic(&mut watcher, -555_000, 75_000));
        assert!(!poll_mic(&mut watcher, -554_999, 75_001));
    }

    // [MTG-197]
    #[test]
    fn rollback_keeps_legacy_pages_after_reinstall() {
        for (first, second) in [
            ("0.5.1", "0.5.2"),
            ("0.5.2", "0.5.1"),
            ("0.5.2-beta", "0.5.2"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
            hello(dir.path(), first);
            assert!(!poll_mic(&mut watcher, 0, 0));
            hello(dir.path(), second);
            write_signal(dir.path(), 0, MIC);
            assert!(poll_mic(&mut watcher, 0, 0));
            assert!(poll_mic(&mut watcher, -600_000, 0));
            assert!(
                poll_mic(&mut watcher, -500_000, 100_000),
                "{first} → {second}"
            );
        }
    }

    // [MTG-196]
    #[test]
    fn rollback_then_restore_keeps_a_recent_notification() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        assert!(poll_mic(&mut watcher, 10_000, 10_000));
        assert!(poll_mic(&mut watcher, -588_000, 12_000));
        assert!(poll_mic(&mut watcher, 14_000, 14_000));
    }

    // [MTG-196]
    #[test]
    fn rollback_after_a_forward_jump_restores_a_recent_notification() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        assert!(poll_mic(&mut watcher, 0, 0));
        assert!(!poll_mic(&mut watcher, 602_000, 2_000));
        assert!(poll_mic(&mut watcher, 4_000, 4_000));
    }

    // [MTG-196][MTG-200]
    #[test]
    fn rollback_during_a_poll_keeps_the_concurrent_notification() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.2");
        assert!(!poll_mic(&mut watcher, 0, 0));
        // 調査開始の 100 ミリ秒後に、時計が戻った直後の通知が届く。
        write_signal(dir.path(), -597_900, MIC);
        assert_concurrent_notification(&mut watcher);
    }

    fn assert_concurrent_notification(watcher: &mut BrowserSignalWatcher) {
        let start = parse_time(STARTED).unwrap() + 2_000;
        let elapsed = std::cell::Cell::new(2_000);
        let view = watcher.poll_at(start, &[running(7)], || instant(elapsed.replace(2_100)));
        assert!(active_tabs(&view, start).is_empty());
        assert!(poll_mic(watcher, -596_000, 4_000));
        assert!(poll_mic(watcher, -522_900, 77_100));
        assert!(!poll_mic(watcher, -522_899, 77_101));
    }

    const WAITING_ROOM: &str = r#"{"kind":"mics","tabId":3,"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0}"#;

    // [MTG-200]
    #[test]
    fn startup_with_a_fast_clock_keeps_the_meeting_when_the_clock_recovers() {
        use crate::meetings::{MeetingEvent, MeetingTracker, Observation};

        let mut events = Vec::new();
        for recovery in [112_000, 104_000] {
            let dir = tempfile::tempdir().unwrap();
            let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
            let mut tracker = MeetingTracker::default();
            hello(dir.path(), "0.5.2");
            // 待機画面からの通知は 60 秒ごと。起動時だけ時計が 60 秒進んでいる。
            let mut next = 30_000;
            for elapsed in (100_000..=400_000).step_by(2_000) {
                while next <= elapsed {
                    write_signal(dir.path(), next, WAITING_ROOM);
                    next += 60_000;
                }
                let ahead = if elapsed < recovery { 60_000 } else { 0 };
                let now = parse_time(STARTED).unwrap() + elapsed + ahead;
                let observation = Observation {
                    at_ms: now,
                    browser: Some(watcher.poll_at(now, &[running(7)], || instant(elapsed))),
                    ..Default::default()
                };
                match tracker.observe(&observation, None, now) {
                    Some(MeetingEvent::Started { .. }) => events.push((recovery, "開始", elapsed)),
                    Some(MeetingEvent::Ended(_)) => events.push((recovery, "終了", elapsed)),
                    _ => {}
                }
            }
        }
        assert_eq!(
            events,
            [(112_000, "開始", 104_000), (104_000, "開始", 106_000)]
        );
    }

    // [MTG-199][MTG-200]
    #[test]
    fn startup_after_receipt_limits_waiting_room_lifetime_after_rollback() {
        let dir = tempfile::tempdir().unwrap();
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, WAITING_ROOM);
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        assert!(poll_mic(&mut watcher, 30_000, 0));
        assert!(poll_mic(&mut watcher, -570_000, 0));
        assert!(poll_mic(&mut watcher, -495_000, 75_000));
        assert!(!poll_mic(&mut watcher, -494_999, 75_001));
    }

    // [MTG-196][MTG-199]
    #[test]
    fn startup_after_receipt_preserves_wall_clock_expiry() {
        let dir = tempfile::tempdir().unwrap();
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        assert!(poll_mic(&mut watcher, 30_000, 30_000));
        assert!(poll_mic(&mut watcher, 75_000, 75_000));
        assert!(!poll_mic(&mut watcher, 75_001, 75_001));
    }

    fn rotate_signals(dir: &Path) {
        std::fs::rename(dir.join(SIGNALS_FILE), dir.join(ROTATED_FILE)).unwrap();
        hello(dir, "0.5.2");
    }

    fn assert_legacy_lifetime(watcher: &mut BrowserSignalWatcher) {
        assert!(poll_mic(watcher, 0, 0));
        assert!(poll_mic(watcher, -600_000, 0));
        assert!(poll_mic(watcher, -500_000, 100_000));
    }

    // [MTG-197][MTG-201]
    #[test]
    fn startup_after_reinstall_keeps_legacy_pages() {
        let dir = tempfile::tempdir().unwrap();
        hello(dir.path(), "0.5.1");
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        assert_legacy_lifetime(&mut BrowserSignalWatcher::with_dir(dir.path()));
    }

    // [MTG-197][MTG-201]
    #[test]
    fn startup_after_rotation_uses_legacy_hello_from_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        hello(dir.path(), "0.5.1");
        hello(dir.path(), "0.5.2");
        rotate_signals(dir.path());
        write_signal(dir.path(), 0, MIC);
        assert_legacy_lifetime(&mut BrowserSignalWatcher::with_dir(dir.path()));
    }

    // [MTG-197]
    #[test]
    fn rotation_after_reinstall_keeps_legacy_pages() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.1");
        assert!(!poll_mic(&mut watcher, 0, 0));
        hello(dir.path(), "0.5.2");
        assert!(!poll_mic(&mut watcher, 0, 0));
        rotate_signals(dir.path());
        write_signal(dir.path(), 0, MIC);
        assert_legacy_lifetime(&mut watcher);
    }

    // [MTG-195][MTG-198][MTG-202]
    #[test]
    fn browser_restart_with_the_same_pid_clears_legacy_version() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.1");
        hello(dir.path(), "0.5.2");
        assert!(!poll_mic(&mut watcher, 0, 0));

        let restarted = at_ms(1_000);
        let process = RunningProcess {
            started_ms: parse_time(&restarted).unwrap(),
            ..running(7)
        };
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(SIGNALS_FILE))
            .unwrap();
        for message in [r#"{"kind":"hello","version":"0.5.2"}"#, MIC] {
            let row = process_line(&restarted, &at_ms(2_000), message);
            writeln!(file, "{row}").unwrap();
        }
        drop(file);

        let mut active = |offset: i64, elapsed| {
            let now = parse_time(STARTED).unwrap() + offset;
            let view = watcher.poll_at(now, std::slice::from_ref(&process), || instant(elapsed));
            !active_tabs(&view, now).is_empty()
        };
        assert!(active(2_000, 2_000));
        assert!(active(-598_000, 2_000));
        assert!(active(-523_000, 77_000));
        assert!(!active(-522_999, 77_001));
    }

    // [MTG-201]
    #[test]
    fn startup_after_reinstall_displays_the_last_version() {
        let dir = tempfile::tempdir().unwrap();
        hello(dir.path(), "0.5.1");
        hello(dir.path(), "0.5.2");
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        let view = watcher.poll_at(parse_time(STARTED).unwrap(), &[running(7)], || instant(0));
        assert_eq!(view.processes[0].hello_version.as_deref(), Some("0.5.2"));
    }

    // [MTG-200]
    #[test]
    fn rollback_during_file_creation_keeps_the_first_notification() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        assert!(!poll_mic(&mut watcher, 0, 0));
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), -597_900, MIC);
        assert_concurrent_notification(&mut watcher);
    }

    // [MTG-047][MTG-200]
    #[test]
    fn rollback_during_rotation_keeps_notifications_in_either_file() {
        for in_previous in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
            hello(dir.path(), "0.5.2");
            assert!(!poll_mic(&mut watcher, 0, 0));
            if in_previous {
                write_signal(dir.path(), -597_900, MIC);
                rotate_signals(dir.path());
            } else {
                rotate_signals(dir.path());
                write_signal(dir.path(), -597_900, MIC);
            }
            assert_concurrent_notification(&mut watcher);
        }
    }

    // [MTG-196]
    #[test]
    fn rollback_checks_expiry_at_the_start_of_the_poll() {
        let dir = tempfile::tempdir().unwrap();
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        assert!(poll_mic(&mut watcher, 0, 0));
        let now = parse_time(STARTED).unwrap() - 525_000;
        let elapsed = std::cell::Cell::new(75_000);
        let view = watcher.poll_at(now, &[running(7)], || instant(elapsed.replace(75_100)));
        assert_eq!(active_tabs(&view, now).len(), 1);
        assert!(!poll_mic(&mut watcher, -524_899, 75_101));
    }

    // [MTG-194][MTG-197]
    #[test]
    fn legacy_extension_signals_preserve_meeting_start_and_end() {
        use crate::meetings::{MeetingEvent, MeetingTracker, Observation};

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Case {
            rollback_ms: i64,
            // マイクの使用開始からのミリ秒、マイク数、接続数。
            signals: Vec<(i64, u64, u64)>,
        }

        let cases: Vec<Case> = serde_json::from_str(include_str!(
            "../../../scripts/fixtures/meeting-extension-0.5.1/signals.json"
        ))
        .unwrap();
        assert_eq!(
            cases
                .iter()
                .map(|case| case.rollback_ms)
                .collect::<Vec<_>>(),
            [0, 30_000, 600_000]
        );
        for case in cases {
            for stopped in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
                let mut tracker = MeetingTracker::default();
                let mut events = Vec::new();
                let mut pending = case.signals.iter().copied().peekable();
                let wall = |t| t - if t >= 30_000 { case.rollback_ms } else { 0 };
                hello(dir.path(), "0.5.1");
                for elapsed in (0..=780_000).step_by(2_000) {
                    while pending.peek().is_some_and(|&(at, _, _)| at <= elapsed) {
                        let (at, mic, connections) = pending.next().unwrap();
                        if stopped && at > 20_000 {
                            continue;
                        }
                        let message = serde_json::json!({
                            "kind": "mics", "tabId": 3, "frameId": 0, "host": "meet.google.com",
                            "micCount": mic, "connectionCount": connections
                        });
                        write_signal(dir.path(), wall(at), &message.to_string());
                    }
                    let now = parse_time(STARTED).unwrap() + wall(elapsed);
                    let observation = Observation {
                        at_ms: now,
                        browser: Some(watcher.poll_at(now, &[running(7)], || instant(elapsed))),
                        ..Default::default()
                    };
                    match tracker.observe(&observation, None, now) {
                        Some(MeetingEvent::Started { .. }) => events.push(("開始", elapsed)),
                        Some(MeetingEvent::Ended(_)) => events.push(("終了", elapsed)),
                        _ => {}
                    }
                }
                let end = if stopped {
                    114_000 + case.rollback_ms
                } else {
                    758_000
                };
                assert_eq!(
                    events,
                    [("開始", 4_000), ("終了", end)],
                    "戻り {} ms、送信停止 {stopped}",
                    case.rollback_ms
                );
            }
        }
    }

    fn tabs_after_rollback(versions: &[(u32, &str)], frames: &[(u32, u64, u64)]) -> Vec<u64> {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let mut file = File::create(dir.path().join(SIGNALS_FILE)).unwrap();
        let mut send = |pid, message| {
            let exe = if pid == 7 { "zen.exe" } else { "brave.exe" };
            let row = serde_json::json!({
                "receivedAt": STARTED, "browser": {"exe": exe, "pid": pid, "startedAt": STARTED},
                "message": message
            });
            writeln!(file, "{row}").unwrap();
        };
        for &(pid, version) in versions {
            send(
                pid,
                serde_json::json!({"kind": "hello", "version": version}),
            );
        }
        for &(pid, tab, frame) in frames {
            send(
                pid,
                serde_json::json!({
                    "kind": "mics", "tabId": tab, "frameId": frame, "host": "meet.google.com",
                    "micCount": 1, "connectionCount": 1
                }),
            );
        }
        drop(file);
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        let browsers = [
            running(7),
            RunningProcess {
                exe: "brave.exe".into(),
                ..running(8)
            },
        ];
        let start = parse_time(STARTED).unwrap();
        let view = watcher.poll_at(start, &browsers, || instant(0));
        let mics: u64 = active_tabs(&view, start)
            .iter()
            .map(|tab| tab.mic_count)
            .sum();
        assert_eq!(mics, frames.len() as u64);
        watcher.poll_at(start - 600_000, &browsers, || instant(0));
        let now = start - 500_000;
        active_tabs(&watcher.poll_at(now, &browsers, || instant(100_000)), now)
            .iter()
            .map(|tab| tab.tab_id)
            .collect()
    }

    // [MTG-195][MTG-196]
    #[test]
    fn rollback_expires_every_frame_in_every_tab() {
        assert!(
            tabs_after_rollback(&[(7, "0.5.2")], &[(7, 3, 0), (7, 3, 1), (7, 4, 0)]).is_empty()
        );
    }

    // [MTG-197]
    #[test]
    fn rollback_keeps_only_the_legacy_browser_active() {
        assert_eq!(
            tabs_after_rollback(&[(7, "0.5.2"), (8, "0.5.1")], &[(7, 3, 0), (8, 4, 0)]),
            [4]
        );
    }

    // [MTG-195]
    #[test]
    fn rollback_expires_both_updated_browsers() {
        assert!(
            tabs_after_rollback(&[(7, "0.5.2"), (8, "0.5.2")], &[(7, 3, 0), (8, 4, 0)]).is_empty()
        );
    }

    // [MTG-047][MTG-196][MTG-200]
    #[test]
    fn rollback_during_rotation_keeps_each_notification_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = BrowserSignalWatcher::with_dir(dir.path());
        hello(dir.path(), "0.5.2");
        write_signal(dir.path(), 0, MIC);
        assert!(poll_mic(&mut watcher, 0, 0));
        assert!(poll_mic(&mut watcher, 10_000, 10_000));
        std::fs::rename(dir.path().join(SIGNALS_FILE), dir.path().join(ROTATED_FILE)).unwrap();
        hello(dir.path(), "0.5.2");
        assert!(poll_mic(&mut watcher, -590_000, 10_000));
        assert!(!poll_mic(&mut watcher, -524_999, 75_001));
        write_signal(dir.path(), -524_000, MIC);
        assert!(poll_mic(&mut watcher, -524_000, 76_000));
        assert!(poll_mic(&mut watcher, -1_049_000, 151_000));
        assert!(!poll_mic(&mut watcher, -1_048_999, 151_001));
    }
}
