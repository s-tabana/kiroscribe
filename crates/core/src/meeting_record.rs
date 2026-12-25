//! 会議の検出の記録。利用者が書き出して、検出がうまくいかなかったときに調べる材料と、回帰テストの材料にする。
//!
//! 様子の変化や出来事の確定時に、検出に使う情報だけを残す。
//! 調査を再開したときや時計が戻ったときも記録する。
//! 拡張機能の通知の時刻だけが変わったときは、行を足さずに最後の行の時刻を置き換える（条件は [`MeetingRecorder::record_parts`]）。
//! - マイクを使ったアプリは、実行ファイルの名前か、ストアアプリのパッケージ名と、Start と Stop の生の値（フルパスは残さない）
//! - 拡張機能の通知は、タブとフレームの番号、ホスト名、マイクの数、接続中の数、ブラウザのプロセスだけ
//! - Slack のログからは、判定の仕方、読んだ行の種類と時刻、`huddleState` の状態の名前、参加前から slack.exe が動いていたか、参加中の専用ログを外したかだけ
//! - Zoom の会議の窓は、あるかないかだけを残す。クラス名と題は残さない。欄の無い記録は、窓が無かったものとして読む
//! - 録音セッションは、列挙できたか、読み切ったか、実行ファイルの名前と状態だけを残す。表示名とフルパスは残さない
//! - 記録はメモリーにだけ置き（新しいものから [`CAPACITY`] 件）、利用者が書き出すまでディスクには書かない
//!
//! 書き出したファイル（[`MeetingRecord`]）は、[`replay`] で製品と同じ判定で再生できる。
//! 形が違う記録と、知らない源の欄がある記録は、再生しない。欄の無い源は、信号が無かったものとして再生する。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::browser_signals::{safe_browser_exe, sanitize_browser_view, BrowserView, STALE_MS};
use crate::meetings::{
    meeting_candidates, safe_app_name, safe_own_exe, safe_recorded_app_name, CaptureSignal,
    CaptureSnap, MeetingApp, MeetingCandidate, MeetingEvent, MeetingIdentity, MeetingTracker,
    MicUser, Observation, SafeCaptureName, SignalSource,
};
use crate::mic_store::{safe_recorded_capture_name, MicStore};
use crate::slack_log::{SlackFallbackReason, SlackKept, SlackLineKind, SlackMode, SlackView};

/// 書き出すファイルの形式の名前。
pub const FORMAT: &str = "kiroscribe-meeting-signals/1";
/// メモリーに残す件数（古いものから捨てる）。
pub const CAPACITY: usize = 300;
/// 製品の調査の待ち時間（ミリ秒）。再生時はこの間隔を基準にする。
pub const POLL_MS: i64 = 2_000;
/// 通常の遅れを許容し、間隔が 2,500 ミリ秒を超えた行に直前の調査時刻を残す。
const DELAYED_POLL_MS: i64 = 2_500;
/// 300 件の記録を短い遅れで埋めないよう、10 秒を超えたときだけ中断の行を足す。
const POLL_GAP_MS: i64 = 10_000;

/// 再生できない記録。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    /// `format` が [`FORMAT`] でない。
    Format,
    /// 知らない源の欄がある。
    UnknownSource,
    /// 中身が読めない。
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedMicUser {
    /// 実行ファイルの名前（小文字）か、ストアアプリのパッケージ名
    pub app: String,
    pub in_use: bool,
    /// `LastUsedTimeStart`（FILETIME の十進文字列）。記録が無いときは書かない
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// `LastUsedTimeStop`。値が無いときと、この欄の無い記録では書かない。使用中は `"0"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedMicrophone {
    pub users: Vec<RecordedMicUser>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedSlack {
    /// `log` または `microphone`。
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 最後の参加または退出（`join` または `leave`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_at: Option<String>,
    #[serde(default)]
    pub slack_running_before_join: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed_huddle: bool,
    /// 直近に残した行の種類（`join`・`leave`・`huddleState`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub huddle_state: Option<String>,
}

fn sanitize_session_state(state: &str) -> &'static str {
    match state {
        "active" => "active",
        "inactive" => "inactive",
        "expired" => "expired",
        _ => "other",
    }
}

fn sanitize_slack_timestamp(text: &str) -> Option<String> {
    let valid_bracket = text.len() == 24
        && text.starts_with('[')
        && text.ends_with(']')
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'[' | b']' | b'/' | b',' | b' ' | b':'));
    if valid_bracket || chrono::DateTime::parse_from_rfc3339(text).is_ok() {
        Some(text.to_string())
    } else {
        None
    }
}

fn sanitize_slack_huddle_state(state: &str) -> Option<String> {
    let valid = !state.is_empty()
        && state.len() <= 64
        && state
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then(|| state.to_string())
}

impl RecordedSlack {
    fn from_view(view: &SlackView) -> Self {
        Self {
            mode: view.mode_name().to_string(),
            reason: view.reason_name().map(str::to_string),
            room: view.room.as_ref().map(|line| line.kind.name().to_string()),
            room_at: view
                .room
                .as_ref()
                .and_then(|line| line.at_text.as_deref())
                .and_then(sanitize_slack_timestamp),
            slack_running_before_join: view.slack_running_before_join,
            removed_huddle: view.removed_huddle,
            line_kind: view
                .last_line
                .as_ref()
                .map(|line| line.kind.name().to_string()),
            line_at: view
                .last_line
                .as_ref()
                .and_then(|line| line.at_text.as_deref())
                .and_then(sanitize_slack_timestamp),
            huddle_state: view
                .huddle_state
                .as_deref()
                .and_then(sanitize_slack_huddle_state),
        }
    }

    fn redacted(&self) -> Self {
        Self {
            mode: SlackMode::parse(&self.mode)
                .map(|mode| mode.name().to_string())
                .unwrap_or_else(|| "log".to_string()),
            reason: self
                .reason
                .as_deref()
                .and_then(SlackFallbackReason::parse)
                .map(|reason| reason.name().to_string()),
            room: self
                .room
                .as_deref()
                .and_then(SlackLineKind::parse)
                .map(|kind| kind.name().to_string()),
            room_at: self.room_at.as_deref().and_then(sanitize_slack_timestamp),
            slack_running_before_join: self.slack_running_before_join,
            removed_huddle: self.removed_huddle,
            line_kind: self
                .line_kind
                .as_deref()
                .and_then(SlackLineKind::parse)
                .map(|kind| kind.name().to_string()),
            line_at: self.line_at.as_deref().and_then(sanitize_slack_timestamp),
            huddle_state: self
                .huddle_state
                .as_deref()
                .and_then(sanitize_slack_huddle_state),
        }
    }

    fn to_view(&self) -> Result<SlackView, ReplayError> {
        let mode = SlackMode::parse(&self.mode).ok_or(ReplayError::Invalid)?;
        let reason = match &self.reason {
            Some(name) => Some(SlackFallbackReason::parse(name).ok_or(ReplayError::Invalid)?),
            None => None,
        };
        if mode == SlackMode::Microphone && reason.is_none() {
            return Err(ReplayError::Invalid);
        }
        Ok(SlackView {
            mode,
            reason,
            room: kept(self.room.as_deref(), self.room_at.clone())?,
            last_line: kept(self.line_kind.as_deref(), self.line_at.clone())?,
            huddle_state: self.huddle_state.clone(),
            slack_running_before_join: self.slack_running_before_join,
            removed_huddle: self.removed_huddle,
        })
    }
}

fn kept(kind: Option<&str>, at_text: Option<String>) -> Result<Option<SlackKept>, ReplayError> {
    let Some(kind) = kind else {
        return Ok(None);
    };
    let kind = SlackLineKind::parse(kind).ok_or(ReplayError::Invalid)?;
    Ok(Some(SlackKept { kind, at_text }))
}

/// 記録に残す、1 回分の信号。欄が無い源は、信号が無かったものとして読む。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedSignals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<RecordedMicrophone>,
    /// 拡張機能の通知。欄が無いときは、この信号が無かったものとして読む。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<RecordedSlack>,
    /// Zoom の会議の窓があるか。欄が無いときは、無かったものとして読む。
    #[serde(default, skip_serializing_if = "is_false")]
    pub zoom_meeting_window: bool,
    /// 入力デバイスの録音セッション。欄が無いときは、この信号が無かったものとして読む。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_sessions: Option<RecordedCapture>,
}

fn default_complete() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// 記録に残す録音セッション。表示名、デバイスの ID、フルパスは持たない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedCapture {
    pub opened: bool,
    /// 上限まで読めたか。省略したときは、読めたものとする。
    #[serde(default = "default_complete", skip_serializing_if = "is_true")]
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<RecordedCaptureSession>,
}

/// 記録に残す録音セッション 1 件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedCaptureSession {
    pub name: String,
    pub state: String,
}

impl RecordedCapture {
    fn from_signal(signal: &CaptureSignal) -> Self {
        Self {
            opened: signal.opened,
            complete: signal.complete,
            sessions: signal
                .sessions
                .iter()
                .map(|snap| RecordedCaptureSession {
                    name: snap.name.as_str().to_string(),
                    state: sanitize_session_state(&snap.state).to_string(),
                })
                .collect(),
        }
    }

    fn redacted(&self) -> Self {
        Self {
            opened: self.opened,
            complete: self.complete,
            sessions: self
                .sessions
                .iter()
                .map(|row| RecordedCaptureSession {
                    name: safe_recorded_capture_name(&row.name),
                    state: sanitize_session_state(&row.state).to_string(),
                })
                .collect(),
        }
    }

    fn to_signal(&self) -> CaptureSignal {
        CaptureSignal {
            opened: self.opened,
            complete: self.complete,
            sessions: self
                .sessions
                .iter()
                .map(|row| CaptureSnap {
                    name: SafeCaptureName::from_recorded(&row.name),
                    state: row.state.clone(),
                })
                .collect(),
        }
    }
}

impl RecordedSignals {
    /// 調べた様子から、検出に使うものだけを残す。
    pub fn from_observation(observation: &Observation) -> Self {
        Self::from_observation_with_store(observation, None)
    }

    /// [`from_observation`] に、マイクの使用状況の生の値を足す。判定は `in_use` のまま。
    /// マイクを使うアプリの並び順は、元の観測と同じ初出順を保つ。
    pub fn from_observation_with_store(
        observation: &Observation,
        store: Option<&MicStore>,
    ) -> Self {
        let mut users: Vec<RecordedMicUser> = Vec::new();
        for user in &observation.mic_users {
            let matched =
                store.and_then(|store| store.entries.iter().find(|entry| entry.id == user.id));
            let item = RecordedMicUser {
                app: app_name(&user.id),
                in_use: user.in_use,
                start: matched.map(|entry| entry.last_start.to_string()),
                stop: matched.and_then(|entry| entry.last_stop.map(|stop| stop.to_string())),
            };
            if !users.contains(&item) {
                users.push(item);
            }
        }
        Self {
            microphone: Some(RecordedMicrophone { users }),
            browser: observation.browser.as_ref().map(sanitize_browser_view),
            slack: observation.slack.as_ref().map(RecordedSlack::from_view),
            zoom_meeting_window: observation.zoom_meeting_window,
            capture_sessions: observation
                .capture
                .as_ref()
                .map(RecordedCapture::from_signal),
        }
    }

    fn redacted(&self) -> Self {
        let microphone = self.microphone.as_ref().map(|mic| {
            let mut users: Vec<RecordedMicUser> = Vec::new();
            for user in &mic.users {
                let item = RecordedMicUser {
                    app: safe_recorded_app_name(&user.app),
                    in_use: user.in_use,
                    start: user
                        .start
                        .as_deref()
                        .filter(|s| {
                            !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
                        })
                        .map(str::to_string),
                    stop: user
                        .stop
                        .as_deref()
                        .filter(|s| {
                            !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
                        })
                        .map(str::to_string),
                };
                if !users.contains(&item) {
                    users.push(item);
                }
            }
            RecordedMicrophone { users }
        });
        Self {
            microphone,
            browser: self.browser.as_ref().map(sanitize_browser_view),
            slack: self.slack.as_ref().map(RecordedSlack::redacted),
            zoom_meeting_window: self.zoom_meeting_window,
            capture_sessions: self
                .capture_sessions
                .as_ref()
                .map(RecordedCapture::redacted),
        }
    }

    /// 再生のために、判定が読む形に戻す。`at_ms` は、その記録を調べた時刻。
    /// Start と Stop は戻さない。判定は記録した `in_use` を使う。
    pub fn to_observation(&self, at_ms: i64) -> Result<Observation, ReplayError> {
        let mut mic_users = Vec::new();
        for user in self
            .microphone
            .iter()
            .flat_map(|microphone| microphone.users.iter())
        {
            let next = MicUser {
                id: user.app.clone(),
                in_use: user.in_use,
            };
            // 同じアプリの Start と Stop が複数あっても、判定に渡す使用中かは初出の 1 件にする。
            if !mic_users.contains(&next) {
                mic_users.push(next);
            }
        }
        Ok(Observation {
            mic_users,
            slack: self
                .slack
                .as_ref()
                .map(RecordedSlack::to_view)
                .transpose()?,
            zoom_meeting_window: self.zoom_meeting_window,
            browser: self.browser.clone(),
            at_ms,
            capture: self
                .capture_sessions
                .as_ref()
                .map(RecordedCapture::to_signal),
        })
    }
}

fn app_name(id: &str) -> String {
    safe_app_name(id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedCandidate {
    pub service: String,
    pub source: String,
    pub identity: String,
}

fn recorded_candidates(observation: &Observation) -> Vec<RecordedCandidate> {
    meeting_candidates(observation, None)
        .into_iter()
        .map(|candidate| recorded_candidate(candidate, observation))
        .collect()
}

fn recorded_candidate(candidate: MeetingCandidate, observation: &Observation) -> RecordedCandidate {
    let source = match candidate.source {
        SignalSource::Microphone => "microphone",
        SignalSource::Capture => "capture",
        SignalSource::Browser => "browser",
        SignalSource::SlackLog => "slackLog",
        SignalSource::ZoomWindow => "zoomWindow",
    };
    let identity = match candidate.identity {
        MeetingIdentity::Desktop(app) => app_token(app),
        MeetingIdentity::Tab(tab) => {
            let exe = observation
                .browser
                .as_ref()
                .and_then(|browser| {
                    browser.processes.iter().find(|process| {
                        process.pid == tab.pid
                            && crate::browser_signals::parse_time(&process.started_at)
                                == Some(tab.started_ms)
                    })
                })
                .map(|process| safe_browser_exe(&process.exe))
                .unwrap_or("other");
            format!("tab:{exe}:{}:{}:{}", tab.pid, tab.started_ms, tab.tab_id)
        }
    };
    RecordedCandidate {
        service: app_token(candidate.service),
        source: source.to_string(),
        identity,
    }
}

fn app_token(app: MeetingApp) -> String {
    serde_json::to_value(app)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordEntry {
    /// 調べた時刻（UNIX ミリ秒）
    pub at: i64,
    /// 調査の遅れや時計の戻りがあった行に残す直前の調査時刻（UNIX ミリ秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_at: Option<i64>,
    pub signals: RecordedSignals,
    /// そのときに出ていた会議の候補
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<RecordedCandidate>,
    /// そのときに確定した出来事（[`event_name`] の形）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// 自動検出で録音中の会議アプリ（既知の列挙値だけ）。欄が無い記録は録音していないものとする。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<MeetingApp>,
}

/// 書き出すファイルの中身。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MeetingRecord {
    pub format: String,
    pub app_version: String,
    /// 自分自身（Kiroscribe）の実行ファイルの名前。録音中の自分は、判定に入れない。欄が無ければ、除外しない。
    #[serde(default)]
    pub own_exe: Option<String>,
    pub entries: Vec<RecordEntry>,
    /// 回帰テストで、再生したときに起きるはずの出来事（[`event_name`] の形）。書き出したときは空
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected: Vec<String>,
    /// 回帰テストの説明（書き出したときは空）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

fn is_known_service_token(token: &str) -> bool {
    matches!(
        token,
        "googleMeet" | "slackHuddle" | "zoom" | "teams" | "discord"
    )
}

fn is_known_source_token(token: &str) -> bool {
    matches!(
        token,
        "microphone" | "capture" | "browser" | "slackLog" | "zoomWindow"
    )
}

fn is_known_event_token(token: &str) -> bool {
    let Some((kind, app)) = token.split_once(':') else {
        return false;
    };
    matches!(kind, "started" | "captureOnlyCleared" | "ended") && is_known_service_token(app)
}

fn sanitize_candidate_identity(identity: &str) -> String {
    if is_known_service_token(identity) {
        return identity.to_string();
    }
    if let Some(rest) = identity.strip_prefix("tab:") {
        let mut parts = rest.splitn(4, ':');
        if let (Some(exe), Some(pid), Some(started), Some(tab_id)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            if pid.parse::<u32>().is_ok()
                && started.parse::<i64>().is_ok()
                && tab_id.parse::<u64>().is_ok()
            {
                return format!("tab:{}:{pid}:{started}:{tab_id}", safe_browser_exe(exe));
            }
        }
    }
    "other".to_string()
}

impl MeetingRecord {
    /// 外に出す形にする。許可対象のアプリ名・ブラウザ区分だけを残し、対象外の名前や Zoom サブドメインを正規化する。
    pub fn redacted(&self) -> Self {
        let app_version = if crate::debug_log::is_safe_version(&self.app_version) {
            self.app_version.clone()
        } else {
            "unknown".to_string()
        };
        Self {
            format: FORMAT.to_string(),
            app_version,
            own_exe: self
                .own_exe
                .as_deref()
                .map(safe_own_exe)
                .map(str::to_string),
            entries: self
                .entries
                .iter()
                .map(|entry| RecordEntry {
                    at: entry.at,
                    previous_at: entry.previous_at,
                    signals: entry.signals.redacted(),
                    candidates: entry
                        .candidates
                        .iter()
                        .map(|candidate| RecordedCandidate {
                            service: if is_known_service_token(&candidate.service) {
                                candidate.service.clone()
                            } else {
                                "other".to_string()
                            },
                            source: if is_known_source_token(&candidate.source) {
                                candidate.source.clone()
                            } else {
                                "other".to_string()
                            },
                            identity: sanitize_candidate_identity(&candidate.identity),
                        })
                        .collect(),
                    event: entry
                        .event
                        .as_deref()
                        .filter(|ev| is_known_event_token(ev))
                        .map(str::to_string),
                    recording: entry.recording,
                })
                .collect(),
            expected: self
                .expected
                .iter()
                .filter(|ev| is_known_event_token(ev))
                .cloned()
                .collect(),
            description: String::new(),
        }
    }
}

/// JSON を記録として読む。形が違うときと、知らない源の欄があるときはエラーにし、再生しない。
pub fn load_record(text: &str) -> Result<MeetingRecord, ReplayError> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| ReplayError::Invalid)?;
    let format = value
        .get("format")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    if format != FORMAT {
        return Err(ReplayError::Format);
    }
    serde_json::from_value(value).map_err(|err| {
        if err.to_string().contains("unknown field") {
            ReplayError::UnknownSource
        } else {
            ReplayError::Invalid
        }
    })
}

/// 出来事の名前。例: `started:googleMeet`・`captureOnlyCleared:discord`・`ended:zoom`
pub fn event_name(event: MeetingEvent) -> String {
    let (kind, app) = match event {
        MeetingEvent::Started { app, .. } => ("started", app),
        MeetingEvent::CaptureOnlyCleared(app) => ("captureOnlyCleared", app),
        MeetingEvent::Ended(app) => ("ended", app),
    };
    format!("{kind}:{}", app_token(app))
}

/// 会議の検出の記録（メモリーの中だけ）。
#[derive(Debug, Default)]
pub struct MeetingRecorder {
    entries: VecDeque<RecordEntry>,
    last_poll_at: Option<i64>,
}

impl MeetingRecorder {
    /// 1 回分の様子を記録する。
    /// 変化がなくても、調査を再開したときや時計が戻ったときは記録する。
    pub fn record(&mut self, at: i64, observation: &Observation, event: Option<MeetingEvent>) {
        self.record_with_store(at, observation, event, None);
    }

    /// [`record`] に、同じ調査で読んだマイクの使用状況を足す。
    pub fn record_with_store(
        &mut self,
        at: i64,
        observation: &Observation,
        event: Option<MeetingEvent>,
        store: Option<&MicStore>,
    ) {
        self.record_parts(at, observation, observation, event, store, None);
    }

    /// 信号は調べたままを残し、候補は判定に使った様子から残す。
    ///
    /// 読み取りに失敗した回は、信号には失敗が残り、候補には維持した判定が残る。
    /// `recording` はその時点で自動検出により録音中の会議アプリ。信号、会議の候補、`recording` の
    /// いずれかが変わったとき、出来事があるとき、調査の再開時、または時計が戻ったときに記録を残す。
    /// 違いが拡張機能の通知の時刻だけで、会議の候補が最後の行と同じで、調査間隔が 2,500 ミリ秒以下で、
    /// 時刻が変わったフレームの前後の時刻がどちらも期限内（[`STALE_MS`]）のときは、
    /// 行を足さずに最後の行の時刻を置き換える。
    pub fn record_parts(
        &mut self,
        at: i64,
        signals_from: &Observation,
        candidates_from: &Observation,
        event: Option<MeetingEvent>,
        store: Option<&MicStore>,
        recording: Option<MeetingApp>,
    ) {
        let signals = RecordedSignals::from_observation_with_store(signals_from, store);
        let unchanged = self
            .entries
            .back()
            .is_some_and(|last| last.signals == signals && last.recording == recording);
        let candidates = recorded_candidates(candidates_from);
        let same_candidates = self
            .entries
            .back()
            .is_some_and(|last| last.candidates == candidates);
        let last_poll_at = self.last_poll_at.replace(at);
        let interval = last_poll_at.map_or(0, |last| at.saturating_sub(last));
        if unchanged && same_candidates && event.is_none() && (0..=POLL_GAP_MS).contains(&interval)
        {
            return;
        }
        if !unchanged && event.is_none() && (0..=DELAYED_POLL_MS).contains(&interval) {
            if let Some(last) = self.entries.back_mut() {
                // 候補が減った時刻が行に残らないと、再生で終了の確定に届かないことがある。
                if last.recording == recording
                    && last.candidates == candidates
                    && only_notification_times_changed(&last.signals, &signals, at)
                {
                    last.signals = signals;
                    return;
                }
            }
        }
        let previous_at = last_poll_at.filter(|_| !(0..=DELAYED_POLL_MS).contains(&interval));
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(RecordEntry {
            at,
            previous_at,
            signals,
            candidates,
            event: event.map(event_name),
            recording,
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 書き出す中身。`own_exe` は自分自身の実行ファイルのパス（安全な固定名だけを残す）。
    pub fn export(&self, app_version: &str, own_exe: Option<&str>) -> MeetingRecord {
        MeetingRecord {
            format: FORMAT.to_string(),
            app_version: app_version.to_string(),
            own_exe: own_exe.map(safe_own_exe).map(str::to_string),
            entries: self.entries.iter().cloned().collect(),
            expected: Vec::new(),
            description: String::new(),
        }
    }
}

/// 違いが拡張機能の通知の時刻だけで、時刻が変わったすべてのフレームの前後の時刻が、
/// 調査の時刻 `at` で期限内かを返す。
///
/// 再生は行の通知の時刻で期限を判定するので、途中で期限が切れた通知の時刻を置き換えると、
/// 実行中にあった会議の終了が再生に出なくなる。
fn only_notification_times_changed(
    last: &RecordedSignals,
    next: &RecordedSignals,
    at: i64,
) -> bool {
    let fresh = |notified_at_ms: i64| at.saturating_sub(notified_at_ms) <= STALE_MS;
    // 最後の行の様子の時刻だけを新しい値にしたものが、今回の様子と等しいかを比べる。
    let mut patched = last.clone();
    let patched_frames = patched
        .browser
        .iter_mut()
        .flat_map(|browser| browser.processes.iter_mut())
        .flat_map(|process| process.tabs.iter_mut())
        .flat_map(|tab| tab.frames.iter_mut());
    let next_frames = next
        .browser
        .iter()
        .flat_map(|browser| browser.processes.iter())
        .flat_map(|process| process.tabs.iter())
        .flat_map(|tab| tab.frames.iter());
    for (old, new) in patched_frames.zip(next_frames) {
        if old.notified_at_ms == new.notified_at_ms {
            continue;
        }
        if !fresh(old.notified_at_ms) || !fresh(new.notified_at_ms) {
            return false;
        }
        old.notified_at_ms = new.notified_at_ms;
    }
    patched == *next
}

fn replay_interval(start: i64, until: i64, mut observe: impl FnMut(i64)) {
    // 時刻の差が大きくても、補う調査は両端の 10 分ずつに限る。
    // 会議中は終了猶予と一覧の保持の起点が調査ごとに進むため、区間の末尾も調べる。
    const WINDOW_MS: u64 = 10 * 60_000;
    let first_end = start.saturating_add_unsigned(WINDOW_MS);
    // 中間を飛ばしても、前の行から 2 秒ごとに調べる場合と時刻をそろえる。
    let remainder = until.abs_diff(start) % POLL_MS as u64;
    let last_start = until.saturating_sub_unsigned(WINDOW_MS + remainder);
    let mut now = start;
    while now < until {
        // 次の実測時刻まで 2 秒未満になる調査は補わない。
        now = if until.saturating_sub(now) < POLL_MS * 2 {
            until
        } else if now >= first_end && now < last_start {
            last_start
        } else {
            now.saturating_add(POLL_MS)
        };
        observe(now);
    }
}

/// 記録を製品と同じ判定（[`MeetingTracker`] の既定の待ち時間）で再生し、
/// 確定した出来事を順に返す。記録のあいだの時刻は、直前の記録の様子と録音中の会議アプリが続いていたものとして扱う。
/// 最後の記録のあとも、会議の終わりの猶予がたつまで同じ様子のまま進める。
/// 各記録の `recording` を [`MeetingTracker::set_recording_app`] に渡し、欄が無い記録は録音していないもの（20 秒の猶予）として再生する。
pub fn replay(record: &MeetingRecord) -> Result<Vec<String>, ReplayError> {
    if record.format != FORMAT {
        return Err(ReplayError::Format);
    }
    let mut tracker = MeetingTracker::default();
    let own_exe = record.own_exe.as_deref();
    let mut events = Vec::new();
    // 時計が戻っても、記録順に各行の時刻で判定する。
    for (index, entry) in record.entries.iter().enumerate() {
        let mut current = entry.signals.to_observation(entry.at)?;
        let mut observe = |tracker: &mut MeetingTracker, now| {
            // ブラウザ拡張機能の通知の期限（75 秒）も調査ごとに判定する。
            current.at_ms = now;
            tracker.set_recording_app(entry.recording);
            events.extend(tracker.observe(&current, own_exe, now).map(event_name));
        };
        observe(&mut tracker, entry.at);

        let Some(next) = record.entries.get(index + 1) else {
            // 最後の行に到達してから、会議の終了猶予まで進める。
            let mut elapsed = 0;
            while elapsed < tracker.active_end_grace_ms() + POLL_MS * 2 {
                elapsed += POLL_MS;
                let Some(now) = entry.at.checked_add(elapsed) else {
                    break;
                };
                observe(&mut tracker, now);
            }
            break;
        };
        if let Some(previous) = next
            .previous_at
            .filter(|&at| at > next.at && at >= entry.at)
        {
            // 時計が戻る直前の調査まで、前の行の様子が続く。
            replay_interval(entry.at, previous, |now| observe(&mut tracker, now));
            continue;
        }
        if next.at < entry.at {
            // 時計が戻った後も会議が続いた場合、最後に確認した時刻も戻す。
            // 直前の調査時刻が不明なら、次の行の 2 秒前とみなす。
            if tracker.active().is_some() {
                let previous = next
                    .previous_at
                    .filter(|&at| next.at.checked_sub(at).is_some_and(|gap| gap > 0))
                    .unwrap_or_else(|| next.at.saturating_sub(POLL_MS));
                tracker.restart_legacy_replay_timers(previous);
                observe(&mut tracker, previous);
            } else {
                tracker.restart_legacy_replay_timers(next.at);
            }
            continue;
        }

        let until = next
            .previous_at
            .filter(|&at| next.at.checked_sub(at).is_some())
            .unwrap_or(next.at);
        replay_interval(entry.at, until, |now| {
            if now < next.at {
                observe(&mut tracker, now);
            }
        });
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slack_log::{SlackFallbackReason, SlackLineKind, SlackView};

    fn poll_times(range: std::ops::Range<i64>) -> impl Iterator<Item = i64> {
        range.step_by(POLL_MS as usize)
    }

    fn observation(mic: &[(&str, bool)], _windows: &[(&str, &str)]) -> Observation {
        Observation {
            mic_users: mic
                .iter()
                .map(|(id, in_use)| MicUser {
                    id: (*id).into(),
                    in_use: *in_use,
                })
                .collect(),
            ..Observation::default()
        }
    }

    fn with_tab(mut seen: Observation, host: &str, mic_count: u64, at_ms: i64) -> Observation {
        use crate::browser_signals::{
            BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView,
        };
        seen.at_ms = at_ms;
        seen.browser = Some(BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: "zen.exe".into(),
                pid: 7,
                started_at: "2026-11-29T00:00:00.000Z".into(),
                ended: false,
                hello_version: Some("0.4.3".into()),
                tabs: vec![BrowserTabSnap {
                    tab_id: 3,
                    frames: vec![BrowserFrameSnap {
                        frame_id: 0,
                        host: host.into(),
                        mic_count,
                        connection_count: 1,
                        notified_at_ms: at_ms,
                    }],
                }],
            }],
        });
        seen
    }

    /// 記録には、フルパス（利用者の名前を含む）や、窓やタブの題を残さない。
    /// 拡張機能の通知は、ホスト名とマイクの数だけを残す。
    /// Slack のログからは、行の種類と時刻と状態の名前だけを残す。
    // [MTG-053][MTG-155][MTG-157][MTG-158][MTG-161]
    #[test]
    fn the_record_keeps_only_what_detection_uses() {
        let mut seen = observation(
            &[
                (
                    r"C:\Users\山田 太郎\AppData\Local\Google\Chrome\Application\chrome.exe",
                    true,
                ),
                (
                    r"C:\Users\山田 太郎\AppData\Roaming\Zoom\bin\Zoom.exe",
                    false,
                ),
                ("MSTeams_8wekyb3d8bbwe", false),
            ],
            &[
                ("chrome.exe", "Meet - abc-defg-hij - Google Chrome"),
                (
                    "msedge.exe",
                    "受信トレイ (3) - yamada@example.com - Outlook",
                ),
                ("explorer.exe", "山田 太郎のドキュメント"),
            ],
        );
        seen.slack = Some(SlackView::log_room(
            SlackLineKind::Join,
            "[11/28/26, 13:22:33:760]",
            true,
        ));
        seen = with_tab(seen, "meet.google.com", 1, 1_000);
        let recorded = RecordedSignals::from_observation(&seen);
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(!json.contains("山田"), "{json}");
        assert!(!json.contains("example.com"), "{json}");
        assert!(!json.contains("channelId"), "{json}");
        assert!(!json.contains("windowTitles"), "{json}");
        assert!(json.contains("meet.google.com"), "{json}");
        assert_eq!(
            recorded.microphone.unwrap().users,
            vec![
                RecordedMicUser {
                    app: "chrome.exe".into(),
                    in_use: true,
                    start: None,
                    stop: None,
                },
                RecordedMicUser {
                    app: "zoom.exe".into(),
                    in_use: false,
                    start: None,
                    stop: None,
                },
                RecordedMicUser {
                    app: "msteams_package".into(),
                    in_use: false,
                    start: None,
                    stop: None,
                },
            ]
        );
        let frame = &recorded.browser.unwrap().processes[0].tabs[0].frames[0];
        assert_eq!(frame.host, "meet.google.com");
        assert_eq!(frame.mic_count, 1);
        let slack = recorded.slack.unwrap();
        assert_eq!(slack.mode, "log");
        assert_eq!(slack.room.as_deref(), Some("join"));
        assert_eq!(slack.room_at.as_deref(), Some("[11/28/26, 13:22:33:760]"));
        assert!(slack.slack_running_before_join);
    }

    /// Zoom の会議の窓は、あるかないかだけを残す。欄の無い記録は、窓が無かったものとして再生する。
    // [MTG-159][MTG-161][MTG-167][MTG-169]
    #[test]
    fn a_zoom_meeting_window_is_recorded_as_a_flag_and_replays() {
        let mut seen = observation(&[], &[]);
        seen.zoom_meeting_window = true;
        let recorded = RecordedSignals::from_observation(&seen);
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(json.contains("zoomMeetingWindow"));
        assert!(!json.contains("ZPContentViewWndClass"));
        assert!(!json.contains("ConfMultiTabContentWndClass"));
        let missing: RecordedSignals =
            serde_json::from_str(r#"{"microphone":{"users":[]}}"#).unwrap();
        assert!(!missing.zoom_meeting_window);
        assert!(!missing.to_observation(0).unwrap().zoom_meeting_window);
        assert!(
            missing.browser.is_none(),
            "欄の無い拡張機能の通知は、信号が無かったもの"
        );

        let mut recorder = MeetingRecorder::default();
        for at in poll_times(0..30_000) {
            recorder.record(at, &seen, None);
        }
        seen.zoom_meeting_window = false;
        recorder.record(30_000, &seen, None);
        assert_eq!(
            replay(&recorder.export("0.0.0", None)).unwrap(),
            vec!["started:zoom".to_string(), "ended:zoom".to_string()]
        );
    }

    /// 録音セッションは、名前と状態だけを残す。フルパスは残さない。
    /// 欄の無い記録は、この信号が無かったものとして再生する。
    // [MTG-160][MTG-161][MTG-169]
    #[test]
    fn a_capture_session_is_recorded_without_a_path() {
        let mut seen = observation(&[("discord.exe", false)], &[]);
        seen.capture = Some(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![
                CaptureSnap {
                    name: "discord.exe".into(),
                    state: "active".into(),
                },
                CaptureSnap {
                    name: "secret-tool.exe".into(),
                    state: "inactive".into(),
                },
            ],
        });
        let recorded = RecordedSignals::from_observation(&seen);
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(json.contains("discord.exe"), "{json}");
        assert!(
            !json.contains("secret-tool.exe"),
            "未検査の単体名は other になる: {json}"
        );
        assert!(!json.contains('\\'), "{json}");
        assert!(
            !json.contains("complete"),
            "読み切ったときは complete を書かない"
        );
        assert_eq!(recorded.to_observation(0).unwrap().capture, seen.capture);

        let missing: RecordedSignals =
            serde_json::from_str(r#"{"microphone":{"users":[]}}"#).unwrap();
        assert!(missing.capture_sessions.is_none());
        assert!(missing.to_observation(0).unwrap().capture.is_none());
    }

    /// 録音セッションの記録の欄は、列挙の結果と、区分名と状態だけ。表示名とデバイスの ID の欄は無い。
    // [MTG-160][MTG-161]
    #[test]
    fn a_capture_record_has_only_the_result_name_and_state() {
        let seen = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: false,
                sessions: vec![CaptureSnap {
                    name: "discord.exe".into(),
                    state: "active".into(),
                }],
            }),
            ..Observation::default()
        };
        let json = serde_json::to_value(RecordedSignals::from_observation(&seen)).unwrap();
        assert_eq!(
            json["captureSessions"],
            serde_json::json!({
                "opened": true,
                "complete": false,
                "sessions": [{"name": "discord.exe", "state": "active"}],
            })
        );
    }

    /// 読み取りに失敗した回は、信号には失敗を残し、候補には判定に使った会議を残す。
    // [MTG-154][MTG-160]
    #[test]
    fn a_failed_read_records_the_failure_and_the_judged_candidate() {
        let raw = Observation {
            capture: Some(CaptureSignal::failed()),
            ..observation(&[], &[])
        };
        let judged = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![CaptureSnap {
                    name: "discord.exe".into(),
                    state: "active".into(),
                }],
            }),
            ..observation(&[], &[])
        };
        let mut recorder = MeetingRecorder::default();
        recorder.record_parts(0, &raw, &judged, None, None, None);
        let entry = &recorder.export("0.0.0", None).entries[0];
        assert!(!entry.signals.capture_sessions.as_ref().unwrap().opened);
        assert_eq!(entry.candidates[0].service, "discord");
        assert_eq!(entry.candidates[0].source, "capture");
    }

    /// 様子が変わったときと、出来事があったときだけ残し、古いものから捨てる。
    // [MTG-058][MTG-153][MTG-154]
    #[test]
    fn only_changes_and_events_are_kept_up_to_the_capacity() {
        let mut recorder = MeetingRecorder::default();
        let idle = observation(&[(r"C:\x\zoom.exe", false)], &[]);
        let busy = observation(&[(r"C:\x\zoom.exe", true)], &[]);
        recorder.record(0, &idle, None);
        recorder.record(2_000, &idle, None);
        recorder.record(4_000, &busy, None);
        recorder.record(8_000, &busy, Some(MeetingEvent::started(MeetingApp::Zoom)));
        let record = recorder.export(
            "0.4.0",
            Some(r"C:\Users\someone\AppData\Local\Kiroscribe\kiroscribe.exe"),
        );
        assert_eq!(record.format, FORMAT);
        assert_eq!(record.own_exe.as_deref(), Some("kiroscribe.exe"));
        assert_eq!(
            record
                .entries
                .iter()
                .map(|entry| entry.at)
                .collect::<Vec<_>>(),
            vec![0, 4_000, 8_000]
        );
        assert_eq!(record.entries[2].event.as_deref(), Some("started:zoom"));
        assert_eq!(record.entries[2].candidates[0].service, "zoom");
        assert_eq!(record.entries[2].candidates[0].source, "microphone");

        for i in 0..(CAPACITY as i64 + 10) {
            let flip = observation(&[(r"C:\x\zoom.exe", i % 2 == 0)], &[]);
            recorder.record(10_000 + i * 2_000, &flip, None);
        }
        assert_eq!(recorder.len(), CAPACITY);
    }

    /// 書き出した記録を再生すると、製品と同じ判定で、同じ出来事が起きる。
    /// 欄の無い源は、信号が無かったものとして再生する。
    // [MTG-167][MTG-169]
    #[test]
    fn a_record_replays_with_the_product_timing() {
        let mut recorder = MeetingRecorder::default();
        let quiet = observation(&[(r"C:\b\chrome.exe", false)], &[]);
        let meeting = with_tab(
            observation(&[(r"C:\b\chrome.exe", true)], &[]),
            "meet.google.com",
            1,
            10_000,
        );
        let other_tab = observation(&[(r"C:\b\chrome.exe", true)], &[]);
        recorder.record(0, &quiet, None);
        for at in poll_times(10_000..30_000) {
            recorder.record(at, &meeting, None);
        }
        for at in poll_times(30_000..60_000) {
            recorder.record(at, &other_tab, None);
        }
        recorder.record(60_000, &quiet, None);
        let record = recorder.export("0.4.0", None);
        let json = serde_json::to_string_pretty(&record).unwrap();
        let read = load_record(&json).unwrap();
        assert_eq!(
            replay(&read).unwrap(),
            vec![
                "started:googleMeet".to_string(),
                "ended:googleMeet".to_string()
            ]
        );

        let mut without_slack = read.clone();
        for entry in &mut without_slack.entries {
            entry.signals.slack = None;
        }
        assert_eq!(
            replay(&without_slack).unwrap(),
            replay(&read).unwrap(),
            "Slack の欄が無くても、ほかの信号は同じ"
        );
    }

    /// Slack のログの参加と退出は、マイクを使っていなくても再生できる。ログが無いときのマイク使用も再生できる。
    // [MTG-050][MTG-092][MTG-167]
    #[test]
    fn slack_log_and_microphone_fallback_replay() {
        let mut recorder = MeetingRecorder::default();
        let mut joined = observation(&[], &[]);
        joined.slack = Some(
            SlackView::log_room(SlackLineKind::Join, "[11/28/26, 13:22:33:760]", true)
                .with_huddle_state("STARTED"),
        );
        let mut left = observation(&[], &[]);
        left.slack = Some(SlackView::log_room(
            SlackLineKind::Leave,
            "[11/28/26, 13:40:26:408]",
            false,
        ));
        for at in poll_times(0..30_000) {
            recorder.record(at, &joined, None);
        }
        recorder.record(30_000, &left, None);
        assert_eq!(
            replay(&recorder.export("0.4.0", None)).unwrap(),
            vec![
                "started:slackHuddle".to_string(),
                "ended:slackHuddle".to_string()
            ]
        );

        let mut fallback = MeetingRecorder::default();
        let mut quiet = observation(&[("91750D7E.Slack_publisher", false)], &[]);
        quiet.slack = Some(SlackView::microphone(SlackFallbackReason::NotFound));
        let mut busy = observation(&[("91750D7E.Slack_publisher", true)], &[]);
        busy.slack = Some(SlackView::microphone(SlackFallbackReason::NotFound));
        fallback.record(0, &quiet, None);
        for at in poll_times(10_000..40_000) {
            fallback.record(at, &busy, None);
        }
        fallback.record(40_000, &quiet, None);
        assert_eq!(
            replay(&fallback.export("0.4.0", None)).unwrap(),
            vec![
                "started:slackHuddle".to_string(),
                "ended:slackHuddle".to_string()
            ]
        );
    }

    /// 形が違う記録と、知らない源の欄がある記録は、再生しない。
    // [MTG-168]
    #[test]
    fn a_different_format_or_an_unknown_source_is_not_replayed() {
        let old = r#"{"format":"kiroscribe-meeting-record/1","appVersion":"0.3.0","entries":[]}"#;
        assert_eq!(load_record(old), Err(ReplayError::Format));
        let unknown = r#"{"format":"kiroscribe-meeting-signals/1","appVersion":"0.4.0","ownExe":null,"entries":[{"at":0,"signals":{"browserExtension":{"open":true}}}]}"#;
        assert_eq!(load_record(unknown), Err(ReplayError::UnknownSource));
        let mut recorder = MeetingRecorder::default();
        recorder.record(0, &observation(&[(r"C:\x\zoom.exe", true)], &[]), None);
        let mut record = recorder.export("0.4.0", None);
        record.format = "kiroscribe-meeting-record/1".into();
        assert_eq!(replay(&record), Err(ReplayError::Format));
    }

    /// 書き出す記録には、窓やタブの題を入れない。伏せる前とあとの再生は同じ。
    // [MTG-172][MTG-174]
    #[test]
    fn a_redacted_record_has_no_window_titles_and_replays_the_same() {
        let mut recorder = MeetingRecorder::default();
        let chrome = r"C:\b\chrome.exe";
        let quiet = observation(&[(chrome, false)], &[]);
        let meet = with_tab(
            observation(&[(chrome, true)], &[]),
            "meet.google.com",
            1,
            10_000,
        );
        let discord = with_tab(
            observation(&[(chrome, true)], &[]),
            "discord.com",
            1,
            120_000,
        );
        recorder.record(0, &quiet, None);
        for at in poll_times(10_000..40_000) {
            recorder.record(at, &meet, None);
        }
        for at in poll_times(40_000..120_000) {
            recorder.record(at, &quiet, None);
        }
        for at in poll_times(120_000..150_000) {
            recorder.record(at, &discord, None);
        }
        recorder.record(150_000, &quiet, None);
        let record = recorder.export("0.4.3", None);
        let redacted = record.redacted();
        let json = serde_json::to_string(&redacted).unwrap();
        assert!(!json.contains("windowTitles"), "{json}");
        assert!(!json.contains("title"), "{json}");
        assert_eq!(redacted, record);
        let expected = vec![
            "started:googleMeet",
            "ended:googleMeet",
            "started:discord",
            "ended:discord",
        ];
        assert_eq!(replay(&record).unwrap(), expected);
        assert_eq!(replay(&redacted).unwrap(), expected);
    }

    /// 各アプリの Start と Stop を残す。再生の判定は in_use のまま。フルパスは残さない。
    /// 欄の無い記録も読める。
    // [MTG-155][MTG-156][MTG-161][MTG-166][LOG-005]
    #[test]
    fn the_record_keeps_raw_start_and_stop_without_changing_replay() {
        use crate::mic_store::{MicEntry, MicStore};

        let path = r"C:\Users\山田 太郎\AppData\Local\Zoom\bin\Zoom.exe";
        let other = r"C:\Program Files\Zoom\bin\Zoom.exe";
        let quiet = observation(&[(path, false)], &[]);
        let busy = observation(&[(path, true), (other, true)], &[]);
        let store_quiet = MicStore {
            opened: true,
            entries: vec![MicEntry {
                id: path.into(),
                last_start: 50,
                last_stop: Some(80),
            }],
        };
        let store_busy = MicStore {
            opened: true,
            entries: vec![
                MicEntry {
                    id: path.into(),
                    last_start: 50,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: other.into(),
                    last_start: 60,
                    last_stop: Some(0),
                },
            ],
        };

        let mut plain = MeetingRecorder::default();
        let mut stamped = MeetingRecorder::default();
        plain.record(0, &quiet, None);
        stamped.record_with_store(0, &quiet, None, Some(&store_quiet));
        for at in poll_times(10_000..40_000) {
            plain.record(at, &busy, None);
            stamped.record_with_store(at, &busy, None, Some(&store_busy));
        }
        plain.record(40_000, &quiet, None);
        stamped.record_with_store(40_000, &quiet, None, Some(&store_quiet));

        let plain_record = plain.export("0.5.1", None);
        let stamped_record = stamped.export("0.5.1", None);
        let events = vec!["started:zoom".to_string(), "ended:zoom".to_string()];
        assert_eq!(replay(&plain_record).unwrap(), events);
        assert_eq!(replay(&stamped_record).unwrap(), events);

        let users = &stamped_record.entries[1]
            .signals
            .microphone
            .as_ref()
            .unwrap()
            .users;
        assert_eq!(users.len(), 2, "Start が違う同じアプリは、記録には両方残す");
        assert!(users
            .iter()
            .all(|user| user.app == "zoom.exe" && user.in_use));
        assert_eq!(
            users
                .iter()
                .map(|user| user.start.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("50"), Some("60")]
        );
        assert!(users.iter().all(|user| user.stop.as_deref() == Some("0")));
        let observed = stamped_record.entries[1]
            .signals
            .to_observation(10_000)
            .unwrap();
        assert_eq!(
            observed.mic_users.len(),
            1,
            "再生の判定には、同じアプリを 1 件だけ渡す"
        );
        assert_eq!(observed.mic_users[0].id, "zoom.exe");
        assert!(observed.mic_users[0].in_use);

        let json = serde_json::to_string(&stamped_record).unwrap();
        assert!(!json.contains("山田") && !json.contains("Users"), "{json}");

        let old: RecordedSignals =
            serde_json::from_str(r#"{"microphone":{"users":[{"app":"zoom.exe","inUse":true}]}}"#)
                .unwrap();
        assert!(old.microphone.as_ref().unwrap().users[0].start.is_none());
        assert_eq!(old.to_observation(0).unwrap().mic_users[0].in_use, true);
    }

    /// 終了の値が無いアプリには、Stop の欄を書かない。
    // [MTG-156]
    #[test]
    fn the_record_omits_stop_when_there_is_no_stop_value() {
        use crate::mic_store::{MicEntry, MicStore};

        let store = MicStore {
            opened: true,
            entries: vec![MicEntry {
                id: "zoom.exe".into(),
                last_start: 50,
                last_stop: None,
            }],
        };
        let mut recorder = MeetingRecorder::default();
        recorder.record_with_store(
            0,
            &observation(&[("zoom.exe", true)], &[]),
            None,
            Some(&store),
        );
        let json = serde_json::to_value(recorder.export("0.5.1", None)).unwrap();
        let user = json["entries"][0]["signals"]["microphone"]["users"][0]
            .as_object()
            .unwrap();
        assert_eq!(user["start"], "50");
        assert!(!user.contains_key("stop"), "{user:?}");
    }

    /// 記録の部品は、ファイルを読み書きしない。
    // [MTG-153]
    #[test]
    fn the_recorder_does_not_touch_the_disk() {
        let source = include_str!("meeting_record.rs").replace("\r\n", "\n");
        let code = &source[..source
            .find("\n#[cfg(test)]\nmod tests")
            .expect("テストの手前まで")];
        for forbidden in ["std::fs", "fs::", "File::", "OpenOptions", "std::io"] {
            assert!(
                !code.contains(forbidden),
                "会議の検出の記録が {forbidden} を使っている"
            );
        }
    }

    /// 未知のアプリ名・ブラウザ名は other、Zoom サブドメインは *.zoom.us に正規化され、再生結果が変わらない。
    // [LOG-009][MTG-155][MTG-157][MTG-161][MTG-172][MTG-174]
    #[test]
    fn unknown_names_and_zoom_subdomains_are_normalized_and_replay_identically() {
        let mut recorder = MeetingRecorder::default();
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        let internal = r"C:\Users\山田太郎\Tools\corp-internal-recorder.exe";
        let quiet = observation(&[(chrome, false), (internal, true)], &[]);
        let zoom_tab = with_tab(
            observation(&[(chrome, true), (internal, true)], &[]),
            "sakura-shoji.zoom.us",
            1,
            10_000,
        );
        recorder.record(0, &quiet, None);
        for at in poll_times(10_000..40_000) {
            recorder.record(at, &zoom_tab, None);
        }
        recorder.record(40_000, &quiet, None);

        let record = recorder.export("0.5.0", Some("kiroscribe.exe"));
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("sakura-shoji"), "{json}");
        assert!(!json.contains("corp-internal-recorder"), "{json}");
        assert!(!json.contains("山田"), "{json}");
        assert!(json.contains("*.zoom.us"), "{json}");
        assert!(json.contains("\"other\""), "{json}");

        let expected = vec!["started:zoom".to_string(), "ended:zoom".to_string()];
        assert_eq!(replay(&record).unwrap(), expected);
        assert_eq!(replay(&record.redacted()).unwrap(), expected);
    }

    /// 録音セッションだけを根拠にした記録では、録音中の会議アプリ（`recording`）を記録して再生に反映する。
    /// 録音中なら 5 分の終了猶予で再生し、録音していない記録（`recording` 無し）は 20 秒の終了猶予で再生する。
    /// 未知のプロセス名やフルパスは正規化され、伏せる前と同じに再生できる。
    // [MTG-058][MTG-154][MTG-166][MTG-171][MTG-172][MTG-174]
    #[test]
    fn capture_only_record_normalizes_unknown_sessions_and_replays_with_five_minute_grace() {
        let with_sessions = |state: &str| Observation {
            mic_users: vec![MicUser {
                id: r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe".into(),
                in_use: false,
            }],
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![
                    CaptureSnap {
                        name: r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe".into(),
                        state: state.into(),
                    },
                    CaptureSnap {
                        name: r"C:\Users\山田 太郎\Tools\corp-internal-audio.exe".into(),
                        state: "active".into(),
                    },
                ],
            }),
            ..Observation::default()
        };

        let active = with_sessions("active");
        let inactive = with_sessions("inactive");

        // 録音中の記録: 信号が変わらなくても recording の変化（None -> Some）を記録し、4 分の Inactive をまたいで 1 会議として再生する
        let mut recorded = MeetingRecorder::default();
        for at in poll_times(0..6_000) {
            recorded.record_parts(at, &active, &active, None, None, None);
        }
        recorded.record_parts(
            6_000,
            &active,
            &active,
            None,
            None,
            Some(MeetingApp::Discord),
        );
        for at in poll_times(10_000..250_000) {
            recorded.record_parts(
                at,
                &inactive,
                &inactive,
                None,
                None,
                Some(MeetingApp::Discord),
            );
        }
        recorded.record_parts(
            250_000,
            &active,
            &active,
            None,
            None,
            Some(MeetingApp::Discord),
        );
        recorded.record_parts(
            260_000,
            &inactive,
            &inactive,
            None,
            None,
            Some(MeetingApp::Discord),
        );

        let record = recorded.export("0.5.0", Some("kiroscribe.exe"));
        assert_eq!(record.entries.len(), 5, "recording の変化も記録する");
        assert_eq!(record.entries[0].recording, None);
        assert_eq!(record.entries[1].recording, Some(MeetingApp::Discord));
        let redacted = record.redacted();
        let json = serde_json::to_string(&redacted).unwrap();
        assert!(!json.contains("山田"), "{json}");
        assert!(!json.contains("corp-internal-audio"), "{json}");
        assert!(json.contains("discord.exe"), "{json}");
        assert!(json.contains("\"other\""), "{json}");
        assert!(json.contains("\"recording\":\"discord\""), "{json}");

        let expected = vec!["started:discord".to_string(), "ended:discord".to_string()];
        assert_eq!(replay(&record).unwrap(), expected);
        assert_eq!(replay(&redacted).unwrap(), expected);

        // 録音していない記録（recording 欄無し）: 20 秒で終了し、その後の Active は別の会議として再生する
        let mut unrecorded = MeetingRecorder::default();
        for at in poll_times(0..10_000) {
            unrecorded.record(at, &active, None);
        }
        for at in poll_times(10_000..250_000) {
            unrecorded.record(at, &inactive, None);
        }
        for at in poll_times(250_000..260_000) {
            unrecorded.record(at, &active, None);
        }
        unrecorded.record(260_000, &inactive, None);
        let unrecorded_record = unrecorded.export("0.5.0", Some("kiroscribe.exe"));
        let unrecorded_json = serde_json::to_string(&unrecorded_record).unwrap();
        assert!(
            !unrecorded_json.contains("\"recording\""),
            "録音していない記録には recording 欄を書かない: {unrecorded_json}"
        );
        let two_meetings = vec![
            "started:discord".to_string(),
            "ended:discord".to_string(),
            "started:discord".to_string(),
            "ended:discord".to_string(),
        ];
        assert_eq!(replay(&unrecorded_record).unwrap(), two_meetings);
        assert_eq!(replay(&unrecorded_record.redacted()).unwrap(), two_meetings);

        // 録音途中で手動停止して recording が Some -> None に変わった場合も記録され、20 秒の猶予へ戻る
        let mut stopped_midway = MeetingRecorder::default();
        for at in poll_times(0..6_000) {
            stopped_midway.record_parts(at, &active, &active, None, None, None);
        }
        stopped_midway.record_parts(
            6_000,
            &active,
            &active,
            None,
            None,
            Some(MeetingApp::Discord),
        );
        for at in poll_times(10_000..40_000) {
            stopped_midway.record_parts(
                at,
                &inactive,
                &inactive,
                None,
                None,
                Some(MeetingApp::Discord),
            );
        }
        for at in poll_times(40_000..70_000) {
            stopped_midway.record_parts(at, &inactive, &inactive, None, None, None);
        }
        for at in poll_times(70_000..80_000) {
            stopped_midway.record_parts(at, &active, &active, None, None, None);
        }
        stopped_midway.record_parts(80_000, &inactive, &inactive, None, None, None);
        let stopped_record = stopped_midway.export("0.5.0", Some("kiroscribe.exe"));
        assert_eq!(stopped_record.entries[3].at, 40_000);
        assert_eq!(stopped_record.entries[3].recording, None);
        assert_eq!(replay(&stopped_record).unwrap(), two_meetings);

        // recording に既知の会議アプリ以外の文字列が入った記録はエラーにする
        let invalid_recording = r#"{"format":"kiroscribe-meeting-signals/1","appVersion":"0.5.8","entries":[{"at":0,"signals":{},"recording":"secret.exe"}]}"#;
        assert_eq!(load_record(invalid_recording), Err(ReplayError::Invalid));

        // 録音セッションだけの会議へ途中で ConsentStore が加わると、captureOnlyCleared が記録・再生され、伏せても保たれる
        let with_mic = Observation {
            mic_users: vec![MicUser {
                id: r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe".into(),
                in_use: true,
            }],
            capture: active.capture.clone(),
            ..Observation::default()
        };
        let mut upgraded = MeetingRecorder::default();
        for at in poll_times(0..6_000) {
            upgraded.record_parts(at, &active, &active, None, None, None);
        }
        upgraded.record_parts(
            6_000,
            &with_mic,
            &with_mic,
            Some(MeetingEvent::CaptureOnlyCleared(MeetingApp::Discord)),
            None,
            None,
        );
        upgraded.record_parts(10_000, &inactive, &inactive, None, None, None);
        let upgraded_record = upgraded.export("0.5.8", Some("kiroscribe.exe"));
        assert_eq!(
            upgraded_record.entries[1].event.as_deref(),
            Some("captureOnlyCleared:discord")
        );
        let upgraded_redacted = upgraded_record.redacted();
        assert_eq!(
            upgraded_redacted.entries[1].event.as_deref(),
            Some("captureOnlyCleared:discord")
        );
        let upgraded_expected = vec![
            "started:discord".to_string(),
            "captureOnlyCleared:discord".to_string(),
            "ended:discord".to_string(),
        ];
        assert_eq!(replay(&upgraded_record).unwrap(), upgraded_expected);
        assert_eq!(replay(&upgraded_redacted).unwrap(), upgraded_expected);
    }

    /// インストール先の `.exe` で終わる ASCII 名とストアアプリのパッケージ名は meeting-detection.json の
    /// microphone.users と captureSessions.sessions に残り、redacted() を通しても維持される。
    /// 利用者のフォルダ配下や空白・日本語を含む名前、フルパスは残らない。
    // [MTG-155][MTG-160][MTG-172][LOG-009]
    #[test]
    fn installed_app_names_and_store_packages_survive_recording_and_redaction() {
        use crate::mic_store::CaptureSample;

        let capture = CaptureSignal::from_samples(
            &[
                CaptureSample {
                    process: r"C:\Program Files\WindowsApps\Vendor.NewMeet_1.0.0.0_x64__8wekyb3d8bbwe\app\NewMeet.exe".into(),
                    pid: Some(21),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Users\山田 太郎\Tools\private-audio.exe".into(),
                    pid: Some(22),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Program Files\Vendor\会議 録音.exe".into(),
                    pid: Some(23),
                    state: 1,
                },
                CaptureSample {
                    process: r"D:\Program Files\Vendor\second-drive-audio.exe".into(),
                    pid: Some(24),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\WindowsApps\x\root-winapps-audio.exe".into(),
                    pid: Some(25),
                    state: 1,
                },
            ],
            false,
        );
        let obs = Observation {
            mic_users: vec![
                MicUser {
                    id: r"C:\Program Files\NewMeet\NewMeet.exe".into(),
                    in_use: true,
                },
                MicUser {
                    id: r"C:#Program Files (x86)#Vendor#Helper_1-2.exe".into(),
                    in_use: false,
                },
                MicUser {
                    id: "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g".into(),
                    in_use: true,
                },
                MicUser {
                    id: "DevSample.MeetApp_9x8y7z6w5v4u3".into(),
                    in_use: true,
                },
                MicUser {
                    id: "MSTeams_8wekyb3d8bbwe".into(),
                    in_use: false,
                },
                MicUser {
                    id: r"D:\Program Files\Vendor\second-drive-mic.exe".into(),
                    in_use: true,
                },
                MicUser {
                    id: r"C:\WindowsApps\x\root-winapps-mic.exe".into(),
                    in_use: true,
                },
                MicUser {
                    id: r"C:\Users\山田 太郎\Tools\private-mic.exe".into(),
                    in_use: true,
                },
                MicUser {
                    id: r"C:\Program Files\Vendor\日本語アプリ.exe".into(),
                    in_use: true,
                },
            ],
            capture: Some(capture),
            ..Observation::default()
        };

        let mut recorder = MeetingRecorder::default();
        recorder.record(0, &obs, None);
        let record = recorder.export("0.5.7", Some(r"C:\Program Files\Kiroscribe\kiroscribe.exe"));
        let redacted = record.redacted();
        assert_eq!(
            redacted, record,
            "redacted() で許可済みのアプリ名が失われない"
        );

        let users: Vec<&str> = redacted.entries[0]
            .signals
            .microphone
            .as_ref()
            .unwrap()
            .users
            .iter()
            .map(|u| u.app.as_str())
            .collect();
        assert_eq!(
            users,
            vec![
                "newmeet.exe",
                "helper_1-2.exe",
                "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
                "devsample.meetapp_publisher",
                "msteams_package",
                "other",
            ]
        );
        let sessions: Vec<&str> = redacted.entries[0]
            .signals
            .capture_sessions
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(sessions, vec!["newmeet.exe", "other"]);

        let json = serde_json::to_string(&redacted).unwrap();
        for forbidden in [
            "山田",
            "private-mic",
            "private-audio",
            "second-drive-mic",
            "second-drive-audio",
            "root-winapps-mic",
            "root-winapps-audio",
            "9x8y7z6w5v4u3",
            "日本語アプリ",
            "会議 録音",
            "Program Files",
            "WindowsApps",
            "C:\\",
            "C:#",
        ] {
            assert!(
                !json.contains(forbidden),
                "{forbidden} が記録に残っています: {json}"
            );
        }
    }

    /// マイクを使うアプリの並び順を記録と伏せ字化で維持し、再生で製品と同じ会議アプリになる。
    // [MTG-167][MTG-174]
    #[test]
    fn microphone_user_order_is_preserved_in_record_and_replay() {
        let mut live = MeetingTracker::default();
        let mut recorder = MeetingRecorder::default();
        let own = Some(r"C:\Users\SampleUser\AppData\Local\Kiroscribe\kiroscribe.exe");
        let both = observation(
            &[
                (
                    r"C:\Program Files\WindowsApps\MSTeams_25000.1.0.0_x64__8wekyb3d8bbwe\ms-teams.exe",
                    true,
                ),
                (
                    r"C:\Users\SampleUser\AppData\Roaming\Zoom\bin\CptHost.exe",
                    true,
                ),
                ("ms-teams.exe", true),
            ],
            &[],
        );
        let quiet = observation(&[], &[]);

        let mut live_events = Vec::new();
        for at in [0, 2_000, 4_000] {
            let mut obs = both.clone();
            obs.at_ms = at;
            let ev = live.observe(&obs, own, at);
            if let Some(e) = ev {
                live_events.push(event_name(e));
            }
            recorder.record_parts(at, &obs, live.judged(&obs).as_ref(), ev, None, None);
        }
        for step in 0..=12 {
            let at = 6_000 + step * POLL_MS;
            let mut obs = quiet.clone();
            obs.at_ms = at;
            let ev = live.observe(&obs, own, at);
            if let Some(e) = ev {
                live_events.push(event_name(e));
            }
            recorder.record_parts(at, &obs, live.judged(&obs).as_ref(), ev, None, None);
        }

        assert_eq!(live_events, vec!["started:teams", "ended:teams"]);
        let record = recorder.export("0.5.11", own);
        let recorded_apps: Vec<&str> = record.entries[0]
            .signals
            .microphone
            .as_ref()
            .unwrap()
            .users
            .iter()
            .map(|u| u.app.as_str())
            .collect();
        assert_eq!(recorded_apps, vec!["ms-teams.exe", "cpthost.exe"]);
        assert_eq!(replay(&record).unwrap(), live_events);
        assert_eq!(replay(&record.redacted()).unwrap(), live_events);
    }

    // [MTG-167][MTG-172]
    #[test]
    fn masked_zoom_hosts_in_one_tab_can_be_loaded_and_replayed() {
        let mut obs = with_tab(Observation::default(), "alpha.zoom.us", 1, 0);
        let frames = &mut obs.browser.as_mut().unwrap().processes[0].tabs[0].frames;
        frames[0].frame_id = 1;
        let mut second = frames[0].clone();
        second.frame_id = 2;
        second.host = "beta.zoom.us".into();
        frames.push(second);

        let mut recorder = MeetingRecorder::default();
        recorder.record(0, &obs, None);
        let json = serde_json::to_string(&recorder.export("0.5.11", None).redacted()).unwrap();
        assert!(!json.contains("alpha") && !json.contains("beta"));
        let record = load_record(&json).unwrap();
        assert_eq!(record.entries.len(), 1);
        replay(&record).expect("マスク後に同名になるホストの記録を再生できる");
    }

    /// 記録の再生中でもブラウザ拡張機能の鮮度期限（75 秒）が進み、製品と同じ出来事になる。
    // [MTG-164][MTG-167][MTG-194]
    #[test]
    fn browser_notification_staleness_advances_during_replay() {
        let mut live = MeetingTracker::default();
        let mut recorder = MeetingRecorder::default();
        let mut live_events = Vec::new();

        // 0ms の通知のまま 96,000ms まで更新が途絶えると、76,000ms で期限切れになり 96,000ms で終了する。
        let first_tab = with_tab(observation(&[], &[]), "meet.google.com", 1, 0);
        for step in 0..=48 {
            let at = step * POLL_MS;
            let mut obs = first_tab.clone();
            obs.at_ms = at;
            let ev = live.observe(&obs, None, at);
            if let Some(e) = ev {
                live_events.push(event_name(e));
            }
            recorder.record_parts(at, &obs, live.judged(&obs).as_ref(), ev, None, None);
        }
        // 98,000ms から新しい通知が届き、102,000ms で再開始する。
        let second_tab = with_tab(observation(&[], &[]), "meet.google.com", 1, 98_000);
        for at in [98_000, 100_000, 102_000] {
            let mut obs = second_tab.clone();
            obs.at_ms = at;
            let ev = live.observe(&obs, None, at);
            if let Some(e) = ev {
                live_events.push(event_name(e));
            }
            recorder.record_parts(at, &obs, live.judged(&obs).as_ref(), ev, None, None);
        }

        let expected = vec![
            "started:googleMeet".to_string(),
            "ended:googleMeet".to_string(),
            "started:googleMeet".to_string(),
        ];
        assert_eq!(live_events, expected);
        let record = recorder.export("0.5.11", None);
        assert_eq!(replay(&record).unwrap(), expected);

        // 途中の終了イベント行が無い 2 件だけの記録でも、再生で 75 秒期限切れが進む。
        let mut minimal = MeetingRecorder::default();
        for at in poll_times(0..98_000) {
            minimal.record(at, &first_tab, None);
        }
        minimal.record(98_000, &second_tab, None);
        assert_eq!(minimal.len(), 2);
        assert_eq!(replay(&minimal.export("0.5.11", None)).unwrap(), expected);

        // 中断前に期限が切れていれば、再開時に新しい通知があっても終了を再現する。
        let mut paused = MeetingRecorder::default();
        for at in poll_times(0..98_000) {
            paused.record(at, &first_tab, None);
        }
        let refreshed = with_tab(Observation::default(), "meet.google.com", 1, 286_000);
        paused.record(286_000, &refreshed, None);
        let record = paused.export("0.5.11", None);
        assert_eq!(record.entries[1].previous_at, Some(96_000));
        assert_eq!(replay(&record).unwrap(), expected);
    }

    fn record_observations(
        samples: impl IntoIterator<Item = (i64, Observation)>,
    ) -> (MeetingRecord, Vec<String>) {
        let mut live = MeetingTracker::default();
        let mut recorder = MeetingRecorder::default();
        let mut events = Vec::new();
        for (at, mut obs) in samples {
            obs.at_ms = at;
            let event = live.observe(&obs, None, at);
            events.extend(event.map(event_name));
            recorder.record_parts(at, &obs, live.judged(&obs).as_ref(), event, None, None);
        }
        (recorder.export("0.5.11", None), events)
    }

    fn meet_tab(notified_at_ms: i64) -> Observation {
        with_tab(Observation::default(), "meet.google.com", 1, notified_at_ms)
    }

    fn record_at(recorder: &mut MeetingRecorder, at: i64, mut obs: Observation) {
        obs.at_ms = at;
        recorder.record(at, &obs, None);
    }

    fn frames(obs: &mut Observation) -> &mut Vec<crate::browser_signals::BrowserFrameSnap> {
        &mut obs.browser.as_mut().unwrap().processes[0].tabs[0].frames
    }

    fn notified_times(entry: &RecordEntry) -> Vec<i64> {
        entry.signals.browser.as_ref().unwrap().processes[0].tabs[0]
            .frames
            .iter()
            .map(|frame| frame.notified_at_ms)
            .collect()
    }

    /// 通知の時刻だけが約 5 秒ごとに変わる会議が 60 分続いても、会議の開始の行が残り、再生が一致する。
    // [MTG-152][MTG-174]
    #[test]
    fn an_hour_of_notification_refreshes_keeps_the_start_row() {
        let (record, live) = record_observations(poll_times(0..3_600_000).map(|at| {
            let obs = if at < 3_570_000 {
                meet_tab(at - at % 5_000)
            } else {
                Observation::default()
            };
            (at, obs)
        }));

        assert_eq!(live, vec!["started:googleMeet", "ended:googleMeet"]);
        assert!(record
            .entries
            .iter()
            .any(|entry| entry.event.as_deref() == Some("started:googleMeet")));
        assert!(record.entries.len() <= 10, "{}", record.entries.len());
        assert_eq!(replay(&record).unwrap(), live);
        assert_eq!(replay(&record.redacted()).unwrap(), live);
    }

    /// 会議のタブが 2 つあるとき、片方の通知だけが途切れて候補が減った回は行を足し、
    /// 調査が 2 秒より遅れても、再生が実行中の判定と一致する。
    // [MTG-152][MTG-174]
    #[test]
    fn a_candidate_change_keeps_a_row_while_another_tab_keeps_notifying() {
        let (record, live) =
            record_observations((0..120).map(|step| two_tabs(step * 2_020, 60_000, 81_000, 0)));

        assert_eq!(
            live,
            [
                "started:googleMeet",
                "ended:googleMeet",
                "started:googleMeet",
                "ended:googleMeet"
            ]
        );
        assert_eq!(replay(&record).unwrap(), live);
        assert_eq!(replay(&record.redacted()).unwrap(), live);
    }

    /// 通知の期限が切れた回にほかのタブの通知が届かず、様子が前の回と同じでも、
    /// 候補が減った行を足し、再生が実行中の判定と一致する。
    // [MTG-152][MTG-174]
    #[test]
    fn a_candidate_change_adds_a_row_while_the_signals_stay() {
        let (record, live) =
            record_observations((0..120).map(|step| two_tabs(step * 2_020, 60_000, 81_000, 2_500)));

        assert_eq!(
            live,
            [
                "started:googleMeet",
                "ended:googleMeet",
                "started:googleMeet",
                "ended:googleMeet"
            ]
        );
        assert_eq!(replay(&record).unwrap(), live);
        assert_eq!(replay(&record.redacted()).unwrap(), live);
    }

    /// Google Meet と Teams のタブの通知。Meet の通知は `silent_from` から `gap` の間だけ途切れ、
    /// Teams の通知は Meet の通知から `teams_offset` だけ遅れた時刻に届き、200 秒で両方のタブが閉じる。
    fn two_tabs(at: i64, silent_from: i64, gap: i64, teams_offset: i64) -> (i64, Observation) {
        if at >= 200_000 {
            return (at, Observation::default());
        }
        let resumed_at = silent_from + gap;
        let meet_notified_at = if at < silent_from {
            at - at % 5_000
        } else if at < resumed_at {
            silent_from
        } else {
            at - (at - resumed_at) % 5_000
        };
        let mut obs = meet_tab(meet_notified_at);
        let tabs = &mut obs.browser.as_mut().unwrap().processes[0].tabs;
        let mut teams = tabs[0].clone();
        teams.tab_id = 4;
        teams.frames[0].host = "teams.microsoft.com".into();
        teams.frames[0].notified_at_ms = at - (at - teams_offset).rem_euclid(5_000);
        tabs.push(teams);
        (at, obs)
    }

    /// 前の時刻と新しい時刻のどちらかが期限（75 秒）を過ぎていれば、行を足す。
    // [MTG-152]
    #[test]
    fn a_notification_time_is_replaced_only_while_both_times_are_fresh() {
        // (2 回目の調査の時刻, 2 回目に見える通知の時刻, 行数)。1 回目の通知の時刻は 0。
        for (at, notified, rows) in [
            (STALE_MS, STALE_MS, 1),
            (STALE_MS + 1, STALE_MS + 1, 2),
            (70_000, 70_000 - 76_000, 2),
        ] {
            let mut recorder = MeetingRecorder::default();
            record_at(&mut recorder, at - POLL_MS, meet_tab(0));
            record_at(&mut recorder, at, meet_tab(notified));
            let record = recorder.export("0.5.11", None);
            assert_eq!(record.entries.len(), rows, "{at} {notified}");
            assert_eq!(record.entries[0].at, at - POLL_MS);
            let kept = if rows == 1 { notified } else { 0 };
            assert_eq!(notified_times(&record.entries[0]), vec![kept]);
        }
    }

    /// 通知が続くフレームがあって会議の候補が変わらなくても、
    /// 別のフレームの新しい時刻が期限を過ぎていれば、行を足す。
    // [MTG-152]
    #[test]
    fn a_stale_new_notification_time_adds_a_row_while_the_candidate_stays() {
        let two_frames = |first: i64, second: i64| {
            let mut obs = meet_tab(first);
            let mut frame = frames(&mut obs)[0].clone();
            frame.frame_id = 1;
            frame.notified_at_ms = second;
            frames(&mut obs).push(frame);
            obs
        };
        let at = 70_000;
        let mut recorder = MeetingRecorder::default();
        record_at(&mut recorder, at - POLL_MS, two_frames(at - POLL_MS, 0));
        record_at(&mut recorder, at, two_frames(at, at - STALE_MS - 1));
        let record = recorder.export("0.5.11", None);
        assert_eq!(record.entries.len(), 2);
        assert_eq!(record.entries[0].candidates.len(), 1);
        assert_eq!(record.entries[1].candidates, record.entries[0].candidates);
        assert_eq!(notified_times(&record.entries[0]), vec![at - POLL_MS, 0]);
    }

    /// 調査間隔が 2,500 ミリ秒を超えた回は、通知の時刻だけの変化でも行を足して直前の調査時刻を残す。
    // [MTG-151][MTG-152]
    #[test]
    fn a_delayed_poll_keeps_a_row_for_a_notification_refresh() {
        let mut recorder = MeetingRecorder::default();
        record_at(&mut recorder, 0, meet_tab(0));
        record_at(&mut recorder, DELAYED_POLL_MS, meet_tab(DELAYED_POLL_MS));
        assert_eq!(recorder.len(), 1);

        let at = DELAYED_POLL_MS * 2 + 1;
        record_at(&mut recorder, at, meet_tab(at));
        let record = recorder.export("0.5.11", None);
        assert_eq!(record.entries.len(), 2);
        assert_eq!(record.entries[1].previous_at, Some(DELAYED_POLL_MS));
    }

    /// 時計が戻った回は、通知の時刻だけの変化でも行を足して直前の調査時刻を残す。
    // [MTG-151][MTG-152][MTG-174]
    #[test]
    fn a_clock_rollback_keeps_a_row_for_a_notification_refresh() {
        let base = 4_000_000;
        // 2 回目の調査で時計が 10 分戻り、通知の時刻も変わる。
        let polled = |polls: i64| {
            record_observations((0..polls).map(|step| {
                let at = base + step * POLL_MS - if step > 0 { 10 * 60_000 } else { 0 };
                let obs = if step < 30 {
                    meet_tab(at)
                } else {
                    Observation::default()
                };
                (at, obs)
            }))
        };

        let (record, _) = polled(2);
        assert_eq!(record.entries.len(), 2);
        assert_eq!(record.entries[1].previous_at, Some(base));

        let (record, live) = polled(45);
        assert_eq!(live, ["started:googleMeet", "ended:googleMeet"]);
        assert_eq!(replay(&record).unwrap(), live);
        assert_eq!(replay(&record.redacted()).unwrap(), live);
    }

    /// 通知の時刻と一緒にほかの値が変わった回と、出来事がある回は、行を足す。
    // [MTG-058]
    #[test]
    fn a_notification_refresh_with_another_change_or_an_event_adds_a_row() {
        let mut more_mics = meet_tab(POLL_MS);
        frames(&mut more_mics)[0].mic_count = 2;
        let mut more_connections = meet_tab(POLL_MS);
        frames(&mut more_connections)[0].connection_count = 2;
        let ended = Some(MeetingEvent::Ended(MeetingApp::GoogleMeet));

        for (name, obs, event, recording) in [
            ("micCount", more_mics, None, None),
            ("connectionCount", more_connections, None, None),
            (
                "recording",
                meet_tab(POLL_MS),
                None,
                Some(MeetingApp::GoogleMeet),
            ),
            ("event", meet_tab(POLL_MS), ended, None),
        ] {
            let mut recorder = MeetingRecorder::default();
            record_at(&mut recorder, 0, meet_tab(0));
            recorder.record_parts(POLL_MS, &obs, &obs, event, None, recording);
            assert_eq!(recorder.len(), 2, "{name}");
        }
    }

    /// 片方のフレームだけ通知が続くとき、止まったフレームの時刻は置き換わらず、
    /// 再生でも 75 秒で期限が切れる。
    // [MTG-152][MTG-174][MTG-194]
    #[test]
    fn a_silent_frame_expires_while_another_frame_keeps_notifying() {
        let (record, live) = record_observations(poll_times(0..120_000).map(|at| {
            let mut obs = meet_tab(0);
            let mut second = frames(&mut obs)[0].clone();
            second.frame_id = 1;
            second.mic_count = 0;
            second.notified_at_ms = at - at % 5_000;
            frames(&mut obs).push(second);
            (at, obs)
        }));

        assert_eq!(live, vec!["started:googleMeet", "ended:googleMeet"]);
        let ended = record.entries.last().unwrap();
        assert_eq!(ended.event.as_deref(), Some("ended:googleMeet"));
        assert_eq!(ended.at, 94_000);
        // 開始の行と、期限切れで候補が無くなった回の行は、続いたフレームの時刻だけが置き換わる。
        let started = &record.entries[record.entries.len() - 3];
        assert_eq!(started.event.as_deref(), Some("started:googleMeet"));
        assert_eq!(notified_times(started), vec![0, 70_000]);
        let expired = &record.entries[record.entries.len() - 2];
        assert_eq!(expired.at, 76_000);
        assert!(expired.candidates.is_empty());
        assert_eq!(notified_times(expired), vec![0, 90_000]);
        assert_eq!(replay(&record).unwrap(), live);
        assert_eq!(replay(&record.redacted()).unwrap(), live);
    }

    // [MTG-058][MTG-151][MTG-173]
    #[test]
    fn unchanged_polls_add_a_row_only_after_a_suspension() {
        let mut recorder = MeetingRecorder::default();
        for at in [0, 10_000, 20_001, 22_001] {
            recorder.record(at, &Observation::default(), None);
        }
        let record = recorder.export("0.5.11", None);
        assert_eq!(record.entries.len(), 2);
        let mut json = serde_json::to_value(record.redacted()).unwrap();
        assert!(json["entries"][0].get("previousAt").is_none());
        assert_eq!(json["entries"][1]["previousAt"], 10_000);
        json["entries"][1]["previousAt"] = "10000".into();
        assert_eq!(load_record(&json.to_string()), Err(ReplayError::Invalid));
    }

    // [MTG-164][MTG-173][MTG-174]
    #[test]
    fn replay_skips_suspended_polls() {
        for (refresh_at, expected) in [
            (210_000, vec!["started:googleMeet"]),
            (
                214_000,
                vec![
                    "started:googleMeet",
                    "ended:googleMeet",
                    "started:googleMeet",
                ],
            ),
        ] {
            let polls = poll_times(0..22_000)
                .chain(poll_times(210_000..232_000))
                .map(|at| {
                    let notified = if at < refresh_at { at.min(20_000) } else { at };
                    (
                        at,
                        with_tab(
                            Observation::default(),
                            "meet.google.com",
                            1,
                            notified - notified % 5_000,
                        ),
                    )
                });
            let (record, live) = record_observations(polls);
            assert_eq!(live, expected);
            assert_eq!(replay(&record).unwrap(), live);
            let resumed = record
                .entries
                .iter()
                .find(|entry| entry.at == 210_000)
                .unwrap();
            assert_eq!(resumed.previous_at, Some(20_000));
            assert_eq!(replay(&record.redacted()).unwrap(), live);
        }
    }

    // [MTG-007][MTG-163]
    #[test]
    fn replay_does_not_add_a_third_zoom_poll() {
        for interval in [2_001, 2_050, 2_100] {
            // 調査の遅れが 10 分以上積み重なった後も、開始の判定を確かめる。
            for start in [0, 300] {
                let polls = (0..start + 16).map(|step| {
                    let busy = (start..start + 2).contains(&step);
                    (step * interval, observation(&[("zoom.exe", busy)], &[]))
                });
                let (record, live) = record_observations(polls);
                assert!(live.is_empty());
                assert_eq!(replay(&record).unwrap(), live, "{interval} ms, {start}");
            }
        }
    }

    // [MTG-007][MTG-151][MTG-164]
    #[test]
    fn two_delayed_zoom_polls_do_not_start_a_meeting() {
        for interval in [3_000, 3_500, 3_999] {
            let (record, live) = record_observations(
                (0..16).map(|step| (step * interval, observation(&[("zoom.exe", step < 2)], &[]))),
            );
            assert!(live.is_empty());
            assert_eq!(replay(&record).unwrap(), live, "{interval} ms");
            assert_eq!(record.entries[1].previous_at, Some(interval));
        }
    }

    // [MTG-007][MTG-151][MTG-164]
    #[test]
    fn one_zoom_poll_before_a_delay_does_not_start_a_meeting() {
        for gap in [6_000, 8_000, 10_000] {
            let (record, live) = record_observations(
                [(0, observation(&[("zoom.exe", true)], &[]))]
                    .into_iter()
                    .chain(poll_times(gap..gap + 30_000).map(|at| (at, Observation::default()))),
            );
            assert!(live.is_empty());
            assert_eq!(replay(&record).unwrap(), live, "{gap} ms");
            assert_eq!(record.entries[1].previous_at, Some(0));
        }
    }

    // [MTG-151][MTG-173]
    #[test]
    fn delays_up_to_ten_seconds_do_not_add_rows() {
        for gap in [2_000, 2_500, 2_501, 3_999, 6_000, 10_000] {
            let mut recorder = MeetingRecorder::default();
            let quiet = Observation::default();
            let zoom = observation(&[("zoom.exe", true)], &[]);
            recorder.record(0, &quiet, None);
            recorder.record(gap, &quiet, None);
            recorder.record(2 * gap, &zoom, None);
            recorder.record(3 * gap, &zoom, None);
            recorder.record(
                4 * gap,
                &zoom,
                Some(MeetingEvent::started(MeetingApp::Zoom)),
            );
            let record = recorder.export("0.5.11", None).redacted();
            assert_eq!(record.entries.len(), 3, "{gap} ms");
            assert_eq!(record.entries[1].previous_at, (gap > 2_500).then_some(gap));
            assert_eq!(
                record.entries[2].previous_at,
                (gap > 2_500).then_some(3 * gap)
            );
        }
    }

    // [MTG-165]
    #[test]
    fn replay_follows_clock_changes_during_a_meeting() {
        for shift in [-60_000, -3_600_000, -3_000, -10_000, -30_000, 3_600_000] {
            let base = 4_000_000;
            let (mut record, live) = record_observations((0..35).map(|step| {
                let at = base + step * 2_010 + if step >= 10 { shift } else { 0 };
                (at, observation(&[("zoom.exe", step < 20)], &[]))
            }));
            assert_eq!(live, ["started:zoom", "ended:zoom"]);
            assert_eq!(replay(&record).unwrap(), live, "{shift} ms");
            // 終了の行がなくても、最後の未使用の行から終了猶予まで進める。
            record.entries.pop();
            assert_eq!(replay(&record).unwrap(), live, "{shift} ms");
        }
    }

    // [MTG-165]
    #[test]
    fn replay_keeps_a_meeting_started_after_a_clock_rollback() {
        let (record, live) = record_observations((0..50).map(|step| {
            let at = 4_000_000 + step * 2_010 - if step >= 10 { 3_600_000 } else { 0 };
            let busy = (20..35).contains(&step);
            (at, observation(&[("zoom.exe", busy)], &[]))
        }));
        assert_eq!(live, ["started:zoom", "ended:zoom"]);
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-007][MTG-151][MTG-164][MTG-173][MTG-174]
    #[test]
    fn clock_rollback_during_start_replays_the_confirmed_meeting() {
        let zoom = observation(&[("zoom.exe", true)], &[]);
        for rollback in [70_000, 101_000] {
            let (record, live) = record_observations([
                (100_000, zoom.clone()),
                (102_000, zoom.clone()),
                (rollback, zoom.clone()),
                (rollback + 2_000, zoom.clone()),
                (rollback + 4_000, Observation::default()),
                (rollback + 22_000, Observation::default()),
            ]);
            assert_eq!(live, ["started:zoom", "ended:zoom"]);
            let json = serde_json::to_string(&record.redacted()).unwrap();
            let read = load_record(&json).unwrap();
            assert_eq!(read.entries[1].at, rollback);
            assert_eq!(read.entries[1].previous_at, Some(102_000));
            assert_eq!(replay(&read).unwrap(), live);
        }
    }

    // [MTG-165][MTG-171]
    #[test]
    fn clock_rollback_during_grace_replays_the_end_before_rejoining() {
        let discord = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![CaptureSnap {
                    name: "discord.exe".into(),
                    state: "active".into(),
                }],
            }),
            ..Observation::default()
        };
        for (grace, recording) in [(20_000, None), (300_000, Some(MeetingApp::Discord))] {
            let mut tracker = MeetingTracker::default();
            let mut recorder = MeetingRecorder::default();
            let mut live = Vec::new();
            let absent = Observation::default();
            let samples = [96_000, 98_000, 100_000]
                .into_iter()
                .map(|at| (at, &discord))
                .chain(poll_times(102_000..100_000 + grace).map(|at| (at, &absent)))
                .chain([
                    (70_000, &absent),
                    (72_000, &absent),
                    (74_000, &discord),
                    (78_000, &discord),
                ]);
            for (at, obs) in samples {
                let app = recording.filter(|_| tracker.active().is_some());
                tracker.set_recording_app(app);
                let event = tracker.observe(obs, None, at);
                live.extend(event.map(event_name));
                recorder.record_parts(at, obs, tracker.judged(obs).as_ref(), event, None, app);
            }
            assert_eq!(
                live,
                ["started:discord", "ended:discord", "started:discord"]
            );
            let record = recorder.export("0.5.12", None);
            assert_eq!(replay(&record).unwrap(), live);
        }
    }

    // [MTG-165]
    #[test]
    fn clock_rollback_during_switch_replays_both_meetings() {
        let zoom = observation(&[("zoom.exe", true)], &[]);
        let teams = observation(&[("ms-teams.exe", true)], &[]);
        let (record, live) = record_observations([
            (96_000, zoom.clone()),
            (100_000, zoom),
            (102_000, teams.clone()),
            (104_000, teams.clone()),
            (70_000, teams.clone()),
            (72_000, teams.clone()),
            (74_000, teams),
            (76_000, Observation::default()),
            (94_000, Observation::default()),
        ]);
        assert_eq!(
            live,
            ["started:zoom", "ended:zoom", "started:teams", "ended:teams"]
        );
        assert_eq!(replay(&record).unwrap(), live);
    }

    fn zoom_rollback_record() -> (MeetingRecord, Vec<String>) {
        record_observations([
            (100_000, observation(&[("zoom.exe", true)], &[])),
            (104_000, observation(&[("zoom.exe", true)], &[])),
            (10_000, observation(&[("zoom.exe", true)], &[])),
            (40_000, Observation::default()),
            (42_000, observation(&[("zoom.exe", true)], &[])),
            (46_000, observation(&[("zoom.exe", true)], &[])),
        ])
    }

    fn assert_zoom_rollback_replay(mut record: MeetingRecord, live: Vec<String>) {
        assert_eq!(live, ["started:zoom", "ended:zoom", "started:zoom"]);
        let index = record
            .entries
            .iter()
            .position(|row| row.at == 40_000)
            .unwrap();
        assert_eq!(record.entries[index].previous_at, Some(10_000));
        assert_eq!(replay(&record).unwrap(), live);
        for previous in [Some(i64::MIN), Some(i64::MAX), Some(50_000)] {
            record.entries[index].previous_at = previous;
            assert_eq!(replay(&record).unwrap(), ["started:zoom"]);
        }
    }

    // [MTG-165]
    #[test]
    fn replay_uses_the_last_poll_after_a_clock_rollback() {
        let (record, live) = zoom_rollback_record();
        assert_zoom_rollback_replay(record, live);
    }

    // [MTG-165]
    #[test]
    fn replay_supports_legacy_records_without_the_clock_rollback_row() {
        let (mut record, live) = zoom_rollback_record();
        record.entries.retain(|row| row.at != 10_000);
        assert_zoom_rollback_replay(record, live);
    }

    // [MTG-164]
    #[test]
    fn legacy_clock_rollback_without_previous_time_keeps_one_meeting() {
        let zoom = observation(&[("zoom.exe", true)], &[]);
        let (mut record, _) = record_observations([
            (96_000, zoom.clone()),
            (100_000, zoom.clone()),
            (118_000, Observation::default()),
            (70_000, observation(&[("zoom.exe", false)], &[])),
            (72_000, zoom),
        ]);
        // 直前の調査時刻を記録しない形式では、戻った行の 2 秒前から猶予を測る。
        let row = record
            .entries
            .iter_mut()
            .find(|row| row.at == 70_000)
            .unwrap();
        row.previous_at = None;
        assert_eq!(replay(&record).unwrap(), ["started:zoom"]);
    }

    // [MTG-165]
    #[test]
    fn replay_handles_rollback_immediately_after_zoom_ends() {
        let zoom = observation(&[("zoom.exe", true)], &[]);
        let teams = observation(&[("ms-teams.exe", true)], &[]);
        let (record, live) = record_observations([
            (96_000, zoom.clone()),
            (100_000, zoom),
            (102_000, teams.clone()),
            (106_000, teams.clone()),
            (70_000, teams),
            (72_000, Observation::default()),
            (92_000, Observation::default()),
        ]);
        assert_eq!(
            live,
            ["started:zoom", "ended:zoom", "started:teams", "ended:teams"]
        );
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-007][MTG-164]
    #[test]
    fn replay_restarts_confirmation_on_legacy_rollback() {
        let zoom = |other| observation(&[("zoom.exe", true), ("chrome.exe", other)], &[]);
        for (duration, expected) in [(2_000, vec![]), (4_000, vec!["started:zoom", "ended:zoom"])] {
            // Chrome の状態を変えて、確定前の調査も記録する。
            let samples = [(100_000, zoom(false)), (102_000, zoom(true))]
                .into_iter()
                .chain(poll_times(70_000..72_000 + duration).map(|at| (at, zoom(at == 72_000))))
                .chain([(72_000 + duration, Observation::default())]);
            let (mut record, _) = record_observations(samples);
            for row in &mut record.entries {
                row.previous_at = None;
                row.event = None;
            }
            assert_eq!(replay(&record).unwrap(), expected);
        }
    }

    // [MTG-165]
    #[test]
    fn replay_preserves_grace_when_notifications_expire_before_rollback() {
        let tab = with_tab(Observation::default(), "meet.google.com", 1, 0);
        let renewed = with_tab(Observation::default(), "meet.google.com", 1, 87_000);
        let (record, live) = record_observations(
            poll_times(0..88_000)
                .chain([83_000, 85_000])
                .map(|at| (at, tab.clone()))
                .chain([87_000, 89_000].map(|at| (at, renewed.clone()))),
        );
        assert_eq!(live, ["started:googleMeet"]);
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-165][MTG-170]
    #[test]
    fn replay_preserves_grace_when_capture_expires_before_rollback() {
        let discord = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![CaptureSnap {
                    name: "discord.exe".into(),
                    state: "active".into(),
                }],
            }),
            ..Observation::default()
        };
        let failed = Observation {
            capture: Some(CaptureSignal::failed()),
            ..Observation::default()
        };
        let (record, live) = record_observations(
            poll_times(0..12_000)
                .map(|at| (at, discord.clone()))
                .chain(
                    poll_times(12_000..84_000)
                        .chain([54_000, 56_000, 58_000])
                        .map(|at| (at, failed.clone())),
                )
                .chain(poll_times(60_000..94_000).map(|at| (at, discord.clone()))),
        );
        assert_eq!(live, ["started:discord"]);
        assert_eq!(replay(&record).unwrap(), live);
    }

    /// 録音セッションの一覧を読めないまま 60 秒を過ぎると、再生でも直前の一覧を使わず、会議が終わる。
    // [MTG-170]
    #[test]
    fn replay_stops_using_the_capture_list_after_sixty_seconds() {
        let signal = |capture: CaptureSignal| Observation {
            capture: Some(capture),
            ..Observation::default()
        };
        let discord = signal(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![CaptureSnap {
                name: "discord.exe".into(),
                state: "active".into(),
            }],
        });
        for (failed_until, expected) in [
            (70_000, vec!["started:discord"]),
            (120_000, vec!["started:discord", "ended:discord"]),
        ] {
            let (record, live) = record_observations(
                poll_times(0..12_000).map(|at| (at, discord.clone())).chain(
                    poll_times(12_000..failed_until)
                        .map(|at| (at, signal(CaptureSignal::failed()))),
                ),
            );
            assert_eq!(live, expected);
            assert_eq!(replay(&record).unwrap(), expected);
        }
    }

    // [MTG-162]
    #[test]
    fn replay_long_interval_keeps_the_grace_start_before_a_short_drop() {
        let zoom = observation(&[("zoom.exe", true)], &[]);
        for minutes in [11, 30, 120] {
            let end = minutes * 60_000;
            let (record, live) = record_observations(
                poll_times(0..end)
                    .map(|at| (at, zoom.clone()))
                    .chain([(end, Observation::default())])
                    .chain(poll_times(end + 2_000..end + 10_000).map(|at| (at, zoom.clone()))),
            );
            assert_eq!(live, ["started:zoom"]);
            assert_eq!(replay(&record).unwrap(), live, "{minutes} 分");
        }
    }

    // [MTG-162][MTG-170]
    #[test]
    fn replay_long_discord_recording_survives_one_capture_failure() {
        let discord = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![CaptureSnap {
                    name: "discord.exe".into(),
                    state: "active".into(),
                }],
            }),
            ..Observation::default()
        };
        let failed = Observation {
            capture: Some(CaptureSignal::failed()),
            ..Observation::default()
        };
        for minutes in [30, 60] {
            let end = minutes * 60_000;
            let mut tracker = MeetingTracker::default();
            let mut recorder = MeetingRecorder::default();
            let mut live = Vec::new();
            for at in poll_times(0..end + 10_000) {
                let mut obs = if at == end {
                    failed.clone()
                } else {
                    discord.clone()
                };
                obs.at_ms = at;
                let app = tracker.active().map(|_| MeetingApp::Discord);
                tracker.set_recording_app(app);
                let event = tracker.observe(&obs, None, at);
                live.extend(event.map(event_name));
                recorder.record_parts(at, &obs, tracker.judged(&obs).as_ref(), event, None, app);
            }
            assert_eq!(live, ["started:discord"]);
            let record = recorder.export("0.5.13", None);
            assert_eq!(replay(&record).unwrap(), live, "{minutes} 分");
        }
    }

    // [MTG-165]
    #[test]
    fn replay_long_rollback_keeps_meet_active_when_notifications_resume() {
        let tab = with_tab(Observation::default(), "meet.google.com", 1, 840_000);
        let renewed = with_tab(Observation::default(), "meet.google.com", 1, 924_000);
        // 時計が 14 分戻り、通知の期限（915 秒）の 9 秒後に調査が再開する。
        let (record, live) = record_observations(
            [840_000, 842_000, 844_000]
                .into_iter()
                .chain(poll_times(4_000..920_000))
                .map(|at| (at, tab.clone()))
                .chain(poll_times(924_000..932_000).map(|at| (at, renewed.clone()))),
        );
        assert_eq!(live, ["started:googleMeet"]);
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-164]
    #[test]
    fn replay_rollback_stops_at_the_previous_poll() {
        let zoom = observation(&[("zoom.exe", true)], &[]);
        let (record, live) = record_observations([
            (100_000, zoom.clone()),
            (102_000, zoom),
            (70_000, Observation::default()),
            (72_000, Observation::default()),
        ]);
        assert!(live.is_empty());
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-163][MTG-165]
    #[test]
    fn replay_rollback_row_uses_only_its_own_signals() {
        let tab = with_tab(Observation::default(), "meet.google.com", 1, 0);
        let again = with_tab(Observation::default(), "meet.google.com", 1, 54_000);
        let (record, live) = record_observations(
            poll_times(0..86_000)
                .map(|at| (at, tab.clone()))
                .chain(poll_times(40_000..54_000).map(|at| (at, Observation::default())))
                .chain(poll_times(54_000..62_000).map(|at| (at, again.clone()))),
        );
        assert_eq!(
            live,
            [
                "started:googleMeet",
                "ended:googleMeet",
                "started:googleMeet"
            ]
        );
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-162][MTG-163]
    #[test]
    fn replay_interval_polls_the_first_and_last_ten_minutes() {
        for (until, tail, count) in [
            (603_000, 603_000, 301),
            (901_000, 603_000, 450),
            (1_199_000, 603_000, 599),
            (1_201_000, 603_000, 600),
            (1_203_000, 603_000, 601),
            (1_205_000, 605_000, 601),
            (1_801_000, 1_201_000, 601),
            (1_802_999, 1_201_000, 601),
        ] {
            let mut times = Vec::new();
            replay_interval(1_000, until, |at| times.push(at));
            let expected = (3_000..=601_000)
                .step_by(2_000)
                .chain((tail..=until - 2_000).step_by(2_000))
                .chain([until]);
            assert_eq!(times.len(), count, "終了時刻 {until}");
            assert!(times.into_iter().eq(expected), "終了時刻 {until}");
        }
    }

    // [MTG-164]
    #[test]
    fn replay_finishes_with_a_gap_near_the_timestamp_limit() {
        let mut recorder = MeetingRecorder::default();
        recorder.record(0, &observation(&[("zoom.exe", true)], &[]), None);
        recorder.record(i64::MAX - 30_000, &Observation::default(), None);
        let mut record = recorder.export("0.5.12", None);
        record.entries[1].previous_at = None;
        assert_eq!(replay(&record).unwrap(), ["started:zoom", "ended:zoom"]);
        record.entries[0].at = i64::MIN;
        assert_eq!(replay(&record).unwrap(), ["started:zoom", "ended:zoom"]);
    }

    // [MTG-165]
    #[test]
    fn replay_handles_rollback_and_final_poll_at_timestamp_limits() {
        let mut recorder = MeetingRecorder::default();
        let zoom = observation(&[("zoom.exe", true)], &[]);
        recorder.record(i64::MAX, &zoom, None);
        recorder.record(i64::MIN, &zoom, None);
        let mut record = recorder.export("0.5.12", None);
        assert_eq!(replay(&record).unwrap(), ["started:zoom"]);
        record.entries.pop();
        assert!(replay(&record).unwrap().is_empty());
    }

    // [MTG-163]
    #[test]
    fn replay_does_not_repeat_the_previous_signals_at_the_next_row_time() {
        let (mut record, live) = record_observations([
            (0, observation(&[("zoom.exe", true)], &[])),
            (4_000, Observation::default()),
        ]);
        assert!(live.is_empty());
        // 直前の調査と同じ時刻の行では、行の様子だけを判定する。
        record.entries[1].previous_at = Some(4_000);
        assert_eq!(replay(&record).unwrap(), live);
    }

    // [MTG-164]
    #[test]
    fn replay_finishes_with_repeated_times_and_out_of_range_previous_at() {
        let (mut record, live) = record_observations([
            (100_000, Observation::default()),
            (40_000, observation(&[("zoom.exe", true)], &[])),
            (40_000, Observation::default()),
            (42_000, observation(&[("zoom.exe", true)], &[])),
            (46_000, observation(&[("zoom.exe", true)], &[])),
        ]);
        assert_eq!(live, ["started:zoom"]);
        for previous in [
            None,
            Some(30_000),
            Some(50_000),
            Some(i64::MIN),
            Some(i64::MAX),
        ] {
            record.entries[3].previous_at = previous;
            assert_eq!(replay(&record).unwrap(), live);
        }
    }
}
