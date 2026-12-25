//! Windows のマイクの使用状況の記録（ConsentStore）の生の値と、それをデバッグ用のログに書く形。
//!
//! 会議を検出しなかったときに、次を見分けられるようにする:
//! - 記録そのものを開けなかったのか
//! - 会議アプリの記録はあるが、使用の終了の時刻（Stop）が 0 にならない（使用中にならない）のか、
//!   Stop がいつのものか（数秒前か、何日も前か）
//! - マイクを使ったプログラムの名前が、会議アプリの名前に当たらないのか
//!
//! ログには、実行ファイルの名前かパッケージ名と、置き場所の区分（Program Files・AppData など）だけを書く。
//! 利用者の名前を含むフルパスは書かない。
//! この起動の間に Start か Stop が変わった記録と、マイクの許可と、入力デバイスの録音セッションも、同じ形で書く。
//! ログの録音セッションは名前と状態をまとめたもの。判定は、まとめる前の読み取りを使う。

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::meetings::{
    app_name, desktop_app, exe_name, install_location, normalize_path_separators, safe_app_name,
    safe_recorded_app_name, MeetingApp, BROWSERS,
};

/// 記録 1 件の生の値。時刻は Windows の FILETIME（1601-01-01 からの 100 ナノ秒単位）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicEntry {
    /// 実行ファイルのフルパス（NonPackaged）か、パッケージ名
    pub id: String,
    /// `LastUsedTimeStart`（ないときは 0）
    pub last_start: u64,
    /// `LastUsedTimeStop`（ないときは `None`）
    pub last_stop: Option<u64>,
}

impl MicEntry {
    /// 使用中か: 使用を始めていて、終了の時刻が 0 のまま。
    pub fn in_use(&self) -> bool {
        self.last_start > 0 && self.last_stop == Some(0)
    }
}

/// マイクの使用状況の記録を読んだ結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicStore {
    /// 記録（レジストリのキー）を開けたか
    pub opened: bool,
    pub entries: Vec<MicEntry>,
}

/// 会議アプリに見える名前に含まれる語（当たらない名前も、ログで見られるようにする）。
const LOOKS_LIKE: &[&str] = &[
    "slack",
    "teams",
    "zoom",
    "discord",
    "webex",
    "meet",
    "skype",
    "msedgewebview2",
];

/// 名前の分類（ログの `nameKind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NameKind {
    #[serde(rename = "exe")]
    Exe,
    #[serde(rename = "package")]
    Package,
    #[serde(rename = "other")]
    Other,
}

impl NameKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exe => "exe",
            Self::Package => "package",
            Self::Other => "other",
        }
    }
}

/// 置き場所の区分（ログの `location`）。利用者の名前を含まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LocationKind {
    #[serde(rename = "WindowsApps")]
    WindowsApps,
    #[serde(rename = "ProgramFilesX86")]
    ProgramFilesX86,
    #[serde(rename = "ProgramFiles")]
    ProgramFiles,
    #[serde(rename = "AppDataLocal")]
    AppDataLocal,
    #[serde(rename = "AppDataRoaming")]
    AppDataRoaming,
    #[serde(rename = "Windows")]
    Windows,
    #[serde(rename = "UserFolder")]
    UserFolder,
    /// パッケージファミリ名だけで、パスが無い
    #[serde(rename = "package")]
    Package,
    /// パスもパッケージファミリ名も無い
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(rename = "other")]
    Other,
}

impl LocationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WindowsApps => "WindowsApps",
            Self::ProgramFilesX86 => "ProgramFilesX86",
            Self::ProgramFiles => "ProgramFiles",
            Self::AppDataLocal => "AppDataLocal",
            Self::AppDataRoaming => "AppDataRoaming",
            Self::Windows => "Windows",
            Self::UserFolder => "UserFolder",
            Self::Package => "package",
            Self::Unknown => "unknown",
            Self::Other => "other",
        }
    }
}

/// ログに書く、記録 1 件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicEntryReport {
    /// 実行ファイルの名前（小文字）か、パッケージ名
    pub name: String,
    /// 名前の分類: `exe`（実行ファイル）・`package`（パッケージ名）・`other`
    pub name_kind: NameKind,
    /// 置き場所の区分（[`location`]）
    pub location: LocationKind,
    /// 会議アプリとして当たるなら、そのアプリ
    pub app: Option<MeetingApp>,
    /// ブラウザか
    pub browser: bool,
    pub in_use: bool,
    /// `LastUsedTimeStart` の値（FILETIME。JSON の数で表せない大きさなので文字列）
    pub start: String,
    /// `LastUsedTimeStop` の値（ないときは `None`）
    pub stop: Option<String>,
    /// 使用を始めてからの秒数（ログの行にだけ入れる）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_start_sec: Option<i64>,
    /// 使用を終えてからの秒数（使用中・記録がないときは入れない）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_stop_sec: Option<i64>,
}

/// ログに書く、記録の様子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicStoreReport {
    pub opened: bool,
    /// 記録の件数（会議アプリに見えないものも含む）
    pub total: usize,
    /// 会議アプリ・ブラウザに見える記録の件数。一覧を書かない行でも残す
    pub entry_count: usize,
    /// 会議アプリ・ブラウザに見える記録。呼び出し側が省くことがある
    pub entries: Vec<MicEntryReport>,
    /// この起動の間に Start か Stop が変わった記録の件数（一覧を短くしたときも、切る前の数）
    #[serde(skip_serializing_if = "is_zero")]
    pub changed_total: usize,
    /// 変わった記録。会議アプリに見えない名前も含む。無いときは書かない
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<ChangedMic>,
}

/// `meeting.check` に書く、Start か Stop が変わった記録 1 件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedMic {
    /// 実行ファイルの名前（小文字）か、パッケージ名
    pub name: String,
    /// 置き場所の区分（[`location`]）
    pub location: LocationKind,
    /// `LastUsedTimeStart`（FILETIME の十進文字列）
    pub start: String,
    /// `LastUsedTimeStop`。値が無いときは書かない
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
}

/// ログに書く組の上限。件数そのものは [`MicStoreReport::changed_total`] に残す。
const CHANGED_LOG_LIMIT: usize = 8;

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// マイクの許可の値。レジストリの `Value` のうち、Allow と Deny だけをそのまま書く。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsentToken {
    #[serde(rename = "Allow")]
    Allow,
    #[serde(rename = "Deny")]
    Deny,
    /// キーも値も無い
    #[serde(rename = "absent")]
    Absent,
    /// キーを開けない
    #[serde(rename = "unreadable")]
    Unreadable,
    /// Allow でも Deny でもない
    #[serde(rename = "other")]
    Other,
}

impl ConsentToken {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "Allow",
            Self::Deny => "Deny",
            Self::Absent => "absent",
            Self::Unreadable => "unreadable",
            Self::Other => "other",
        }
    }

    /// レジストリの文字列を、ログに書いてよい語にする。
    pub fn parse(raw: &str) -> Self {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("Allow") {
            Self::Allow
        } else if text.eq_ignore_ascii_case("Deny") {
            Self::Deny
        } else {
            Self::Other
        }
    }
}

/// HKCU と HKLM の、マイクの許可。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicConsent {
    pub hkcu: ConsentToken,
    pub hkcu_non_packaged: ConsentToken,
    pub hklm: ConsentToken,
    pub hklm_non_packaged: ConsentToken,
}

/// この起動で見た Start と Stop。最初に開けた記録を基準にし、その後の変化だけを覚える。
#[derive(Debug, Default, Clone)]
pub struct MicChanges {
    seen: HashMap<String, (u64, Option<u64>)>,
    changed: HashSet<String>,
    baseline: bool,
}

impl MicChanges {
    /// 1 回読んだ記録を取り込む。開けなかったときは、基準も変化も変えない。
    pub fn observe(&mut self, store: &MicStore) {
        if !store.opened {
            return;
        }
        if !self.baseline {
            for entry in &store.entries {
                self.seen.insert(entry.id.clone(), stamp(entry));
            }
            self.baseline = true;
            return;
        }
        let mut present = HashSet::new();
        for entry in &store.entries {
            present.insert(entry.id.clone());
            let current = stamp(entry);
            match self.seen.get(&entry.id) {
                Some(previous) if previous != &current => {
                    self.changed.insert(entry.id.clone());
                }
                None => {
                    self.changed.insert(entry.id.clone());
                }
                _ => {}
            }
            self.seen.insert(entry.id.clone(), current);
        }
        for id in self.seen.keys() {
            if !present.contains(id) {
                self.changed.insert(id.clone());
            }
        }
    }

    /// 変わった記録を、ログに書く順（名前、置き場所、Start、Stop）で返す。
    /// 先頭の数は、切る前の件数。
    pub fn changed_entries(&self, store: &MicStore) -> (usize, Vec<ChangedMic>) {
        let mut rows = Vec::new();
        for id in &self.changed {
            let (start, stop) =
                if let Some(entry) = store.entries.iter().find(|entry| entry.id == *id) {
                    stamp(entry)
                } else if let Some(previous) = self.seen.get(id) {
                    *previous
                } else {
                    continue;
                };
            rows.push(ChangedMic::from_id(id, start, stop));
        }
        rows.sort_by(|left, right| {
            (&left.name, left.location.as_str(), &left.start, &left.stop).cmp(&(
                &right.name,
                right.location.as_str(),
                &right.start,
                &right.stop,
            ))
        });
        let total = rows.len();
        rows.truncate(CHANGED_LOG_LIMIT);
        (total, rows)
    }
}

fn stamp(entry: &MicEntry) -> (u64, Option<u64>) {
    (entry.last_start, entry.last_stop)
}

impl ChangedMic {
    fn from_id(id: &str, start: u64, stop: Option<u64>) -> Self {
        Self {
            name: app_name(id),
            location: location(id),
            start: start.to_string(),
            stop: stop.map(|value| value.to_string()),
        }
    }
}

/// 録音セッションを 1 件読んだ値。プロセスの表示名は持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSample {
    /// 実行ファイルのパスか名前。空なら名前が取れなかった
    pub process: String,
    /// プロセス ID。`Some(0)` はシステムのセッション。`None` は ID が取れなかった
    pub pid: Option<u32>,
    /// `AudioSessionState`（0 inactive、1 active、2 expired）
    pub state: i32,
}

/// ログに書く、録音セッションのまとまり。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSession {
    pub name: String,
    pub state: String,
    pub count: u32,
}

/// ログに書く、入力デバイスの録音セッション。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureReport {
    pub opened: bool,
    /// 列挙できなかったときの種類（`com` か `endpoints`）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
    /// 読んだセッションの件数
    pub total: usize,
    /// 上限で読み切った
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// デバイスかセッションの読み取りに失敗した、または上限で打ち切った。
    /// 読み切れたときは書かない。
    #[serde(skip_serializing_if = "is_false")]
    pub incomplete: bool,
    pub sessions: Vec<CaptureSession>,
}

/// ログに書く組の上限。`active` を先にし、次に既知の会議アプリを先に残す。
const CAPTURE_GROUP_LIMIT: usize = 8;

/// 状態の番号を、ログの語にする。
pub fn session_state_name(state: i32) -> &'static str {
    match state {
        0 => "inactive",
        1 => "active",
        2 => "expired",
        _ => "other",
    }
}

/// 録音セッションのプロセス名を、許可対象のアプリ名・`system`・`unknown`・`other` に正規化する。
pub fn safe_capture_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("system") {
        "system".to_string()
    } else if name.eq_ignore_ascii_case("unknown") {
        "unknown".to_string()
    } else {
        safe_app_name(name)
    }
}

/// 発生源で置き場所を検証済みの録音セッション名（`v: 2` のログ行や `MeetingRecord`）を再検証する。
pub fn safe_recorded_capture_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("system") {
        "system".to_string()
    } else if name.eq_ignore_ascii_case("unknown") {
        "unknown".to_string()
    } else {
        safe_recorded_app_name(name)
    }
}

pub(crate) fn capture_process_name_raw(sample: &CaptureSample) -> String {
    match sample.pid {
        Some(0) => "system".to_string(),
        Some(_) => {
            if exe_name(&sample.process).trim().is_empty() {
                "unknown".to_string()
            } else {
                sample.process.clone()
            }
        }
        None => "unknown".to_string(),
    }
}

pub(crate) fn capture_process_name(sample: &CaptureSample) -> String {
    safe_capture_name(&capture_process_name_raw(sample))
}

/// 読んだセッションを、名前と状態ごとにまとめてログの形にする。
pub fn capture_report(
    samples: &[CaptureSample],
    truncated: bool,
    incomplete: bool,
) -> CaptureReport {
    let mut groups: Vec<CaptureSession> = Vec::new();
    for sample in samples {
        let name = capture_process_name(sample);
        let state = session_state_name(sample.state).to_string();
        if let Some(existing) = groups
            .iter_mut()
            .find(|row| row.name == name && row.state == state)
        {
            existing.count += 1;
        } else {
            groups.push(CaptureSession {
                name,
                state,
                count: 1,
            });
        }
    }
    groups.sort_by(|left, right| {
        let state_rank = |state: &str| if state == "active" { 0 } else { 1 };
        let app_rank = |name: &str| if desktop_app(name).is_some() { 0 } else { 1 };
        (
            state_rank(&left.state),
            app_rank(&left.name),
            &left.name,
            &left.state,
        )
            .cmp(&(
                state_rank(&right.state),
                app_rank(&right.name),
                &right.name,
                &right.state,
            ))
    });
    groups.truncate(CAPTURE_GROUP_LIMIT);
    CaptureReport {
        opened: true,
        error: None,
        total: samples.len(),
        truncated,
        incomplete,
        sessions: groups,
    }
}

/// 録音セッションを列挙できなかったときのログ。
pub fn capture_unavailable(error: &'static str) -> CaptureReport {
    CaptureReport {
        opened: false,
        error: Some(error),
        total: 0,
        truncated: false,
        incomplete: false,
        sessions: Vec::new(),
    }
}

/// `meeting.check` に足す、マイク使用の欄。
pub struct UsageLog<'a> {
    pub store: Option<&'a MicStore>,
    pub now_ms: Option<i64>,
    pub changed: &'a [ChangedMic],
    pub changed_total: usize,
    pub consent: Option<&'a MicConsent>,
    pub capture: Option<&'a CaptureReport>,
}

/// マイクの使用状況、許可、録音セッションを、ログの値にする。
pub fn usage_fields(log: UsageLog<'_>) -> Value {
    json!({
        "micStore": log.store.map(|store| report_with(store, log.now_ms, log.changed, log.changed_total)),
        "micConsent": log.consent,
        "captureSessions": log.capture,
    })
}

/// 名前の分類。
pub fn name_kind(id: &str) -> NameKind {
    let normalized = normalize_path_separators(id);
    let lower = normalized.to_lowercase();
    if lower.contains(['\\', '/']) {
        if lower.ends_with(".exe") {
            NameKind::Exe
        } else {
            NameKind::Other
        }
    } else if lower.ends_with(".exe") {
        NameKind::Exe
    } else if lower.contains('_') {
        // パッケージファミリ名（<名前>_<発行元の ID>）
        NameKind::Package
    } else {
        NameKind::Other
    }
}

/// 置き場所の区分（利用者の名前を含まない）。
pub fn location(id: &str) -> LocationKind {
    let normalized = normalize_path_separators(id);
    let lower = normalized.to_lowercase().replace('/', "\\");
    if !lower.contains('\\') {
        return if name_kind(id) == NameKind::Package {
            LocationKind::Package
        } else {
            LocationKind::Unknown
        };
    }
    if let Some(installed) = install_location(id) {
        return installed;
    }
    if lower.contains("\\appdata\\local\\") {
        LocationKind::AppDataLocal
    } else if lower.contains("\\appdata\\roaming\\") {
        LocationKind::AppDataRoaming
    } else if lower.contains(":\\windows\\") {
        LocationKind::Windows
    } else if lower.contains("\\users\\") {
        LocationKind::UserFolder
    } else {
        LocationKind::Other
    }
}

/// FILETIME（100 ナノ秒単位）を UNIX ミリ秒にする。
pub fn filetime_to_unix_ms(filetime: u64) -> i64 {
    (filetime / 10_000) as i64 - 11_644_473_600_000
}

fn age_sec(filetime: u64, now_ms: i64) -> Option<i64> {
    (filetime > 0).then(|| (now_ms - filetime_to_unix_ms(filetime)) / 1000)
}

fn looks_like_meeting(id: &str) -> bool {
    let name = exe_name(id);
    desktop_app(id).is_some()
        || BROWSERS.contains(&name.as_str())
        || LOOKS_LIKE.iter().any(|word| name.contains(word))
}

/// 記録の様子をログに書く形にする。`now_ms` を渡すと、経過の秒数も入れる
/// （経過の秒数は調べるたびに変わるので、様子が変わったかを比べるときは `None` で作る）。
pub fn report(store: &MicStore, now_ms: Option<i64>) -> MicStoreReport {
    report_with(store, now_ms, &[], 0)
}

fn report_with(
    store: &MicStore,
    now_ms: Option<i64>,
    changed: &[ChangedMic],
    changed_total: usize,
) -> MicStoreReport {
    let mut entries: Vec<MicEntryReport> = store
        .entries
        .iter()
        .filter(|entry| looks_like_meeting(&entry.id))
        .map(|entry| MicEntryReport {
            name: app_name(&entry.id),
            name_kind: name_kind(&entry.id),
            location: location(&entry.id),
            app: desktop_app(&entry.id),
            browser: BROWSERS.contains(&exe_name(&entry.id).as_str()),
            in_use: entry.in_use(),
            start: entry.last_start.to_string(),
            stop: entry.last_stop.map(|stop| stop.to_string()),
            since_start_sec: now_ms.and_then(|now| age_sec(entry.last_start, now)),
            since_stop_sec: now_ms
                .and_then(|now| entry.last_stop.and_then(|stop| age_sec(stop, now))),
        })
        .collect();
    entries.sort_by(|a, b| (&a.name, a.location.as_str()).cmp(&(&b.name, b.location.as_str())));
    let entry_count = entries.len();
    MicStoreReport {
        opened: store.opened,
        total: store.entries.len(),
        entry_count,
        entries,
        changed_total: changed_total.max(changed.len()),
        changed: changed.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-27 10:00:00 UTC の FILETIME
    const NOW_FT: u64 = 134_402_472_000_000_000;

    fn now_ms() -> i64 {
        filetime_to_unix_ms(NOW_FT)
    }

    /// 会議アプリに見える記録ごとに、名前の分類・置き場所の区分・Stop の値と経過秒を書く。
    /// 利用者の名前を含むフルパスと、会議アプリに見えない記録は書かない。
    // [LOG-029][LOG-030][LOG-031]
    #[test]
    fn report_shows_meeting_like_entries_without_user_names() {
        let store = MicStore {
            opened: true,
            entries: vec![
                MicEntry {
                    id: r"C:\Users\山田 太郎\AppData\Local\slack\app-4.53.292\slack.exe".into(),
                    last_start: NOW_FT - 3 * 86_400 * 10_000_000,
                    last_stop: Some(NOW_FT - 2 * 86_400 * 10_000_000),
                },
                MicEntry {
                    id: "com.tinyspeck.slackdesktop_8yrtsj140pw4g".into(),
                    last_start: NOW_FT - 30 * 10_000_000,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application\msedgewebview2.exe".into(),
                    last_start: NOW_FT - 10 * 10_000_000,
                    last_stop: None,
                },
                MicEntry {
                    id: r"C:\Users\山田 太郎\Apps\Audacity\Audacity.exe".into(),
                    last_start: NOW_FT,
                    last_stop: Some(0),
                },
            ],
        };
        let report = report(&store, Some(now_ms()));
        assert!(report.opened);
        assert_eq!(report.total, 4);
        let names: Vec<&str> = report.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "com.tinyspeck.slackdesktop_package",
                "msedgewebview2.exe",
                "slack.exe"
            ]
        );

        let slack = &report.entries[2];
        assert_eq!(
            (slack.name_kind.as_str(), slack.location.as_str()),
            ("exe", "AppDataLocal")
        );
        assert_eq!(slack.app, Some(MeetingApp::SlackHuddle));
        assert!(!slack.in_use);
        assert_eq!(
            slack.stop.as_deref(),
            Some((NOW_FT - 2 * 86_400 * 10_000_000).to_string().as_str())
        );
        assert_eq!(slack.since_stop_sec, Some(2 * 86_400));
        assert_eq!(slack.since_start_sec, Some(3 * 86_400));

        let msix = &report.entries[0];
        assert_eq!(
            (msix.name_kind.as_str(), msix.location.as_str()),
            ("package", "package")
        );
        assert!(msix.in_use);
        assert_eq!(
            msix.since_stop_sec, None,
            "使用中は、終了からの秒数を入れない"
        );
        assert_eq!(msix.since_start_sec, Some(30));

        let webview = &report.entries[1];
        assert_eq!(
            (webview.location.as_str(), webview.app, webview.stop.clone()),
            ("ProgramFilesX86", None, None)
        );
        assert!(!webview.in_use, "Stop がない記録は使用中にしない");

        let json = serde_json::to_string(&report).unwrap();
        assert!(
            !json.contains("山田") && !json.contains("Audacity"),
            "{json}"
        );

        // 経過の秒数なしで作ると、比べるための形になる（調べるたびに変わる値を入れない）
        let stable = super::report(&store, None);
        assert!(stable
            .entries
            .iter()
            .all(|e| e.since_start_sec.is_none() && e.since_stop_sec.is_none()));
        assert!(!serde_json::to_string(&stable).unwrap().contains("since"));

        assert!(
            !super::report(&MicStore::default(), None).opened,
            "開けなかったことが分かる"
        );
    }

    /// 一覧の行には、会議アプリとして当たるかと、ブラウザとして当たるかを、別の欄に書く。
    // [LOG-031]
    #[test]
    fn report_tells_browsers_from_meeting_apps() {
        let store = MicStore {
            opened: true,
            entries: vec![
                entry(
                    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                    1,
                    Some(0),
                ),
                entry(
                    r"C:\Users\x\AppData\Local\slack\app-4.53.292\slack.exe",
                    1,
                    Some(0),
                ),
            ],
        };
        let report = report(&store, None);
        let rows: Vec<_> = report
            .entries
            .iter()
            .map(|row| (row.name.as_str(), row.browser, row.app))
            .collect();
        assert_eq!(
            rows,
            [
                ("chrome.exe", true, None),
                ("slack.exe", false, Some(MeetingApp::SlackHuddle)),
            ]
        );
    }

    /// 一覧の行の名前は、記録に残す範囲の外なら `other` にする。
    // [LOG-031]
    #[test]
    fn report_hides_names_outside_the_allowed_range() {
        let store = MicStore {
            opened: true,
            entries: vec![entry(r"C:\Users\x\Apps\my-zoom-tool.exe", 1, Some(0))],
        };
        let names: Vec<_> = report(&store, None)
            .entries
            .into_iter()
            .map(|row| row.name)
            .collect();
        assert_eq!(names, ["other"]);
    }

    #[test]
    fn locations_and_name_kinds() {
        let location = |id: &str| super::location(id).as_str();
        let name_kind = |id: &str| super::name_kind(id).as_str();
        assert_eq!(
            location(
                r"C:\Program Files\WindowsApps\com.tinyspeck.slackdesktop_4.53.0.0_x64__8yrtsj140pw4g\app\Slack.exe"
            ),
            "WindowsApps"
        );
        assert_eq!(
            location(r"C:\Program Files\Zoom\bin\Zoom.exe"),
            "ProgramFiles"
        );
        assert_eq!(
            location(r"C:\Users\x\AppData\Roaming\Zoom\bin\Zoom.exe"),
            "AppDataRoaming"
        );
        assert_eq!(location(r"C:\Windows\System32\svchost.exe"), "Windows");
        assert_eq!(location(r"C:\Users\x\Desktop\tool.exe"), "UserFolder");
        assert_eq!(location(r"D:\tools\tool.exe"), "other");
        assert_eq!(location(r"D:\Program Files\Vendor\tool.exe"), "other");
        assert_eq!(location(r"C:\WindowsApps\x\tool.exe"), "other");
        assert_eq!(location("MSTeams_8wekyb3d8bbwe"), "package");
        assert_eq!(name_kind("slack.exe"), "exe");
        assert_eq!(name_kind(r"C:\x\runner"), "other");
    }

    /// ログに書く文字列は、値ごとに決まっている。読み取りでは、この一覧に無い文字列を受け付けない。
    // [LOG-031]
    #[test]
    fn name_kind_and_location_strings_are_fixed() {
        for (kind, text) in [
            (NameKind::Exe, "exe"),
            (NameKind::Package, "package"),
            (NameKind::Other, "other"),
        ] {
            assert_eq!(kind.as_str(), text);
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(text));
            assert_eq!(
                serde_json::from_value::<NameKind>(json!(text)).unwrap(),
                kind
            );
        }
        for (location, text) in [
            (LocationKind::WindowsApps, "WindowsApps"),
            (LocationKind::ProgramFilesX86, "ProgramFilesX86"),
            (LocationKind::ProgramFiles, "ProgramFiles"),
            (LocationKind::AppDataLocal, "AppDataLocal"),
            (LocationKind::AppDataRoaming, "AppDataRoaming"),
            (LocationKind::Windows, "Windows"),
            (LocationKind::UserFolder, "UserFolder"),
            (LocationKind::Package, "package"),
            (LocationKind::Unknown, "unknown"),
            (LocationKind::Other, "other"),
        ] {
            assert_eq!(location.as_str(), text);
            assert_eq!(serde_json::to_value(location).unwrap(), json!(text));
            assert_eq!(
                serde_json::from_value::<LocationKind>(json!(text)).unwrap(),
                location
            );
        }
        assert!(serde_json::from_value::<NameKind>(json!("Exe")).is_err());
        assert!(serde_json::from_value::<LocationKind>(json!("Package")).is_err());
    }

    fn entry(id: &str, start: u64, stop: Option<u64>) -> MicEntry {
        MicEntry {
            id: id.into(),
            last_start: start,
            last_stop: stop,
        }
    }

    /// 差し替えた ConsentStore と録音中のプロセスから、ログの項目が出る。
    /// 会議アプリに見えない名前は、この起動で Start か Stop が変わったときだけ書く。
    /// フルパスと、許可の値のそれ以外の文字列は書かない。最初に読んだ値は、変化にしない。
    // [LOG-030][LOG-034][LOG-035][LOG-036][LOG-037][LOG-039]
    #[test]
    fn usage_fields_show_changed_entries_consent_and_capture_sessions() {
        let slack = r"C:\Users\山田 太郎\AppData\Local\slack\app-4.53.292\slack.exe";
        let voice = r"C:\Users\山田 太郎\AppData\Local\VoiceHost\voicehost.exe";
        let discord = r"C:\Program Files\Discord\Discord.exe";
        let baseline = MicStore {
            opened: true,
            entries: vec![
                entry(slack, 10, Some(20)),
                entry(voice, 10, Some(20)),
                entry(discord, 10, Some(20)),
            ],
        };
        let current = MicStore {
            opened: true,
            entries: vec![
                entry(slack, 10, Some(20)),
                entry(voice, 30, Some(40)),
                entry(discord, 50, Some(0)),
            ],
        };
        let mut changes = MicChanges::default();
        changes.observe(&baseline);
        let (before, rows) = changes.changed_entries(&baseline);
        assert_eq!(
            (before, rows.len()),
            (0, 0),
            "最初に読んだ記録は、変化にしない"
        );
        changes.observe(&MicStore::default());
        assert_eq!(
            changes.changed_entries(&current).0,
            0,
            "開けなかった読みは、基準を消さない"
        );
        changes.observe(&current);
        let (changed_total, changed) = changes.changed_entries(&current);
        assert_eq!(changed_total, 2);

        let capture = capture_report(
            &[
                CaptureSample {
                    process: r"C:\Users\山田 太郎\AppData\Local\Discord\app-1.0.9\Discord.exe"
                        .into(),
                    pid: Some(4242),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Program Files\Discord\Discord.exe".into(),
                    pid: Some(4243),
                    state: 1,
                },
                CaptureSample {
                    process: String::new(),
                    pid: Some(0),
                    state: 0,
                },
                CaptureSample {
                    process: String::new(),
                    pid: None,
                    state: 9,
                },
            ],
            false,
            false,
        );
        let consent = MicConsent {
            hkcu: ConsentToken::Allow,
            hkcu_non_packaged: ConsentToken::Deny,
            hklm: ConsentToken::Absent,
            hklm_non_packaged: ConsentToken::parse(r"C:\Users\山田 太郎\secret"),
        };
        assert_eq!(consent.hklm_non_packaged, ConsentToken::Other);

        let fields = usage_fields(UsageLog {
            store: Some(&current),
            now_ms: None,
            changed: &changed,
            changed_total,
            consent: Some(&consent),
            capture: Some(&capture),
        });
        let names: Vec<&str> = fields["micStore"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["discord.exe", "slack.exe"]);
        assert_eq!(fields["micStore"]["entryCount"], names.len());
        assert_eq!(fields["micStore"]["total"], 3);
        assert_eq!(fields["micStore"]["changedTotal"], 2);
        assert_eq!(
            fields["micStore"]["changed"],
            json!([
                { "name": "discord.exe", "location": "ProgramFiles", "start": "50", "stop": "0" },
                { "name": "other", "location": "AppDataLocal", "start": "30", "stop": "40" },
            ])
        );
        assert_eq!(
            fields["micConsent"],
            json!({
                "hkcu": "Allow",
                "hkcuNonPackaged": "Deny",
                "hklm": "absent",
                "hklmNonPackaged": "other",
            })
        );
        assert_eq!(fields["captureSessions"]["opened"], true);
        assert_eq!(fields["captureSessions"]["total"], 4);
        assert!(
            fields["captureSessions"].get("incomplete").is_none(),
            "読み切れたときは incomplete を書かない"
        );
        assert_eq!(
            fields["captureSessions"]["sessions"],
            json!([
                { "name": "discord.exe", "state": "active", "count": 2 },
                { "name": "system", "state": "inactive", "count": 1 },
                { "name": "unknown", "state": "other", "count": 1 },
            ])
        );
        let text = fields.to_string();
        assert!(
            !text.contains("山田") && !text.contains("app-1.0.9") && !text.contains("Users"),
            "{text}"
        );

        let nine: Vec<MicEntry> = (0..9)
            .map(|index| {
                entry(
                    &format!(r"C:\Program Files\Tool{index}\tool{index}.exe"),
                    index,
                    Some(1),
                )
            })
            .collect();
        let mut many = MicChanges::default();
        many.observe(&MicStore {
            opened: true,
            entries: vec![],
        });
        many.observe(&MicStore {
            opened: true,
            entries: nine,
        });
        let (total, listed) = many.changed_entries(&MicStore {
            opened: true,
            entries: vec![],
        });
        assert_eq!(total, 9);
        assert_eq!((listed.len(), CHANGED_LOG_LIMIT), (8, 8));

        let failed = capture_unavailable("com");
        assert_eq!((failed.opened, failed.error), (false, Some("com")));

        let partial = capture_report(&[], false, true);
        let partial_json = serde_json::to_value(&partial).unwrap();
        assert_eq!(partial_json["incomplete"], true);
        assert!(partial_json.get("truncated").is_none());
    }

    /// 録音セッションと ConsentStore の変化・一覧で、インストール先の `.exe` で終わる ASCII 名とストアアプリのパッケージ名を残し、
    /// 利用者のフォルダ配下や空白・日本語を含む名前は `other` にまとめる。
    // [LOG-031][LOG-034][LOG-037][LOG-038][LOG-060]
    #[test]
    fn installed_apps_and_store_packages_are_kept_in_mic_store_and_capture_sessions() {
        let capture = capture_report(
            &[
                CaptureSample {
                    process: r"C:\Program Files\NewMeet\NewMeet.exe".into(),
                    pid: Some(11),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Program Files (x86)\Vendor\Meet-Helper_2.exe".into(),
                    pid: Some(12),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Program Files\WindowsApps\Vendor.App_1.0.0.0_x64__8wekyb3d8bbwe\app\MeetProc.exe".into(),
                    pid: Some(13),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Users\山田 太郎\Apps\PrivateTool.exe".into(),
                    pid: Some(14),
                    state: 0,
                },
                CaptureSample {
                    process: r"C:\Program Files\Vendor\会議 アプリ.exe".into(),
                    pid: Some(15),
                    state: 0,
                },
                CaptureSample {
                    process: "audacity.exe".into(),
                    pid: Some(16),
                    state: 0,
                },
                CaptureSample {
                    process: r"D:\Program Files\AcmeCustomer\custom-tool.exe".into(),
                    pid: Some(17),
                    state: 0,
                },
                CaptureSample {
                    process: r"C:\WindowsApps\x\local-tool.exe".into(),
                    pid: Some(18),
                    state: 0,
                },
            ],
            false,
            false,
        );
        assert_eq!(
            serde_json::to_value(&capture.sessions).unwrap(),
            json!([
                { "name": "meet-helper_2.exe", "state": "active", "count": 1 },
                { "name": "meetproc.exe", "state": "active", "count": 1 },
                { "name": "newmeet.exe", "state": "active", "count": 1 },
                { "name": "other", "state": "inactive", "count": 5 },
            ])
        );
        let capture_text = serde_json::to_string(&capture).unwrap();
        for forbidden in [
            "山田",
            "PrivateTool",
            "会議",
            "audacity",
            "custom-tool",
            "local-tool",
            "Program Files",
            "WindowsApps",
        ] {
            assert!(!capture_text.contains(forbidden), "{capture_text}");
        }

        let current = MicStore {
            opened: true,
            entries: vec![
                entry(r"C:#Program Files#TeamsNext#teams-next.exe", 10, Some(0)),
                entry("com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g", 20, Some(0)),
                entry("DevSample.MeetApp_9x8y7z6w5v4u3", 25, Some(0)),
                entry(
                    r"C:\Users\山田 太郎\Program Files\spoof-teams.exe",
                    30,
                    Some(0),
                ),
                entry(r"C:\Program Files\Vendor\会議 teams.exe", 40, Some(0)),
                entry(r"D:\Program Files\Vendor\second-teams.exe", 50, Some(0)),
                entry(r"C:\WindowsApps\x\root-teams.exe", 60, Some(0)),
            ],
        };
        let mut changes = MicChanges::default();
        changes.observe(&MicStore {
            opened: true,
            entries: vec![],
        });
        changes.observe(&current);
        let (changed_total, changed) = changes.changed_entries(&current);
        assert_eq!(changed_total, 7);
        assert_eq!(
            serde_json::to_value(&changed).unwrap(),
            json!([
                {
                    "name": "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
                    "location": "package",
                    "start": "20",
                    "stop": "0",
                },
                {
                    "name": "devsample.meetapp_publisher",
                    "location": "package",
                    "start": "25",
                    "stop": "0",
                },
                {
                    "name": "other",
                    "location": "ProgramFiles",
                    "start": "40",
                    "stop": "0",
                },
                {
                    "name": "other",
                    "location": "UserFolder",
                    "start": "30",
                    "stop": "0",
                },
                {
                    "name": "other",
                    "location": "other",
                    "start": "50",
                    "stop": "0",
                },
                {
                    "name": "other",
                    "location": "other",
                    "start": "60",
                    "stop": "0",
                },
                {
                    "name": "teams-next.exe",
                    "location": "ProgramFiles",
                    "start": "10",
                    "stop": "0",
                },
            ])
        );

        let reported = report(&current, None);
        let entry_names: Vec<(&str, &str)> = reported
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.location.as_str()))
            .collect();
        assert_eq!(
            entry_names,
            vec![
                ("com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g", "package"),
                ("devsample.meetapp_publisher", "package"),
                ("other", "ProgramFiles"),
                ("other", "UserFolder"),
                ("other", "other"),
                ("other", "other"),
                ("teams-next.exe", "ProgramFiles"),
            ]
        );
        let report_text = serde_json::to_string(&reported).unwrap();
        for forbidden in [
            "山田",
            "spoof-teams",
            "second-teams",
            "root-teams",
            "9x8y7z6w5v4u3",
            "会議",
            r"C:\",
            "C:#",
        ] {
            assert!(!report_text.contains(forbidden), "{report_text}");
        }
    }

    /// 8 組の上限を超えるとき、active の次に既知の会議アプリの行を優先して残す。
    // [LOG-037]
    #[test]
    fn capture_report_keeps_known_meeting_apps_within_group_limit() {
        let mut samples: Vec<CaptureSample> = (b'a'..=b'h')
            .enumerate()
            .map(|(i, letter)| CaptureSample {
                process: format!(r"C:\Program Files\Sample\app-{}.exe", letter as char),
                pid: Some(100 + i as u32),
                state: 0,
            })
            .collect();
        samples.push(CaptureSample {
            process: r"C:\Users\sample\AppData\Local\slack\slack.exe".into(),
            pid: Some(200),
            state: 0,
        });
        samples.push(CaptureSample {
            process: r"C:\Users\sample\AppData\Roaming\Zoom\bin\Zoom.exe".into(),
            pid: Some(201),
            state: 0,
        });
        samples.push(CaptureSample {
            process: r"C:\Program Files\Sample\active-app.exe".into(),
            pid: Some(202),
            state: 1,
        });

        let reported = capture_report(&samples, false, false);
        assert_eq!((reported.sessions.len(), CAPTURE_GROUP_LIMIT), (8, 8));
        let names: Vec<(&str, &str)> = reported
            .sessions
            .iter()
            .map(|s| (s.name.as_str(), s.state.as_str()))
            .collect();
        assert_eq!(names[0], ("active-app.exe", "active"));
        assert_eq!(names[1], ("slack.exe", "inactive"));
        assert_eq!(names[2], ("zoom.exe", "inactive"));
        assert_eq!(names[3], ("app-a.exe", "inactive"));
    }
}
