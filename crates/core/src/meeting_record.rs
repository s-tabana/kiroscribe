//! 会議の検出の記録。利用者が書き出して、検出がうまくいかなかったときに調べる材料と、回帰テストの材料にする。
//!
//! 調べるたびの様子のうち、検出に使うものだけを、様子が変わったときと、会議の開始・終了を確定したときだけ残す。
//! - マイクを使ったアプリは、実行ファイルの名前か、ストアアプリのパッケージ名だけ（フルパスは残さない）
//! - ウィンドウは、いまマイクを使っているブラウザのものだけ。書き出すときは題の秘密になりうる部分を伏せる
//! - Slack のログからは、判定の仕方、読んだ行の種類と時刻、参加の前から slack.exe が動いていたかだけ
//! - Zoom の会議の窓は、あるかないかだけを残す。クラス名と題は残さない。欄の無い記録は、窓が無かったものとして読む
//! - 記録はメモリーにだけ置き（新しいものから [`CAPACITY`] 件）、利用者が書き出すまでディスクには書かない
//!
//! 書き出したファイル（[`MeetingRecord`]）は、[`replay`] で製品と同じ間隔・同じ判定のまま再生できる。
//! 形が違う記録と、知らない源の欄がある記録は、再生しない。欄の無い源は、信号が無かったものとして再生する。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::meetings::{
    exe_name, meeting_candidates, MeetingApp, MeetingCandidate, MeetingEvent, MeetingIdentity,
    MeetingTracker, MicUser, Observation, SignalSource, WindowInfo, BROWSERS,
};
use crate::slack_log::{SlackFallbackReason, SlackKept, SlackLineKind, SlackMode, SlackView};

/// 書き出すファイルの形式の名前。
pub const FORMAT: &str = "kiroscribe-meeting-signals/1";
/// メモリーに残す件数（古いものから捨てる）。
pub const CAPACITY: usize = 300;
/// 製品が検出を調べる間隔（ミリ秒）。再生もこの間隔で行う。
pub const POLL_MS: i64 = 2_000;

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedMicrophone {
    pub users: Vec<RecordedMicUser>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedWindow {
    pub exe: String,
    pub title: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedWindowTitles {
    pub windows: Vec<RecordedWindow>,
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
    /// 直近に残した行の種類（`join`・`leave`・`huddleState`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub huddle_state: Option<String>,
}

impl RecordedSlack {
    fn from_view(view: &SlackView) -> Self {
        Self {
            mode: view.mode_name().to_string(),
            reason: view.reason_name().map(str::to_string),
            room: view.room.as_ref().map(|line| line.kind.name().to_string()),
            room_at: view.room.as_ref().and_then(|line| line.at_text.clone()),
            slack_running_before_join: view.slack_running_before_join,
            line_kind: view
                .last_line
                .as_ref()
                .map(|line| line.kind.name().to_string()),
            line_at: view
                .last_line
                .as_ref()
                .and_then(|line| line.at_text.clone()),
            huddle_state: view.huddle_state.clone(),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_titles: Option<RecordedWindowTitles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<RecordedSlack>,
    /// Zoom の会議の窓があるか。欄が無いときは、無かったものとして読む。
    #[serde(default, skip_serializing_if = "is_false")]
    pub zoom_meeting_window: bool,
}

impl RecordedSignals {
    /// 調べた様子から、検出に使うものだけを残す。
    pub fn from_observation(observation: &Observation) -> Self {
        let browsers_in_use: Vec<String> = observation
            .mic_users
            .iter()
            .filter(|user| user.in_use)
            .map(|user| exe_name(&user.id))
            .filter(|exe| BROWSERS.contains(&exe.as_str()))
            .collect();
        let mut users: Vec<RecordedMicUser> = observation
            .mic_users
            .iter()
            .map(|user| RecordedMicUser {
                app: app_name(&user.id),
                in_use: user.in_use,
            })
            .collect();
        users.sort_by(|left, right| (&left.app, left.in_use).cmp(&(&right.app, right.in_use)));
        users.dedup();
        let windows = observation
            .windows
            .iter()
            .filter(|window| {
                browsers_in_use
                    .iter()
                    .any(|exe| exe == &window.exe.to_lowercase())
            })
            .map(|window| RecordedWindow {
                exe: window.exe.to_lowercase(),
                title: window.title.clone(),
            })
            .collect();
        Self {
            microphone: Some(RecordedMicrophone { users }),
            window_titles: Some(RecordedWindowTitles { windows }),
            slack: observation.slack.as_ref().map(RecordedSlack::from_view),
            zoom_meeting_window: observation.zoom_meeting_window,
        }
    }

    /// 再生のために、判定が読む形に戻す。
    pub fn to_observation(&self) -> Result<Observation, ReplayError> {
        Ok(Observation {
            mic_users: self
                .microphone
                .iter()
                .flat_map(|microphone| microphone.users.iter())
                .map(|user| MicUser {
                    id: user.app.clone(),
                    in_use: user.in_use,
                })
                .collect(),
            windows: self
                .window_titles
                .iter()
                .flat_map(|titles| titles.windows.iter())
                .map(|window| WindowInfo {
                    exe: window.exe.clone(),
                    title: window.title.clone(),
                })
                .collect(),
            slack: self
                .slack
                .as_ref()
                .map(RecordedSlack::to_view)
                .transpose()?,
            zoom_meeting_window: self.zoom_meeting_window,
        })
    }
}

fn app_name(id: &str) -> String {
    if id.contains(['\\', '/']) {
        exe_name(id)
    } else {
        id.to_string()
    }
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
        .map(recorded_candidate)
        .collect()
}

fn recorded_candidate(candidate: MeetingCandidate) -> RecordedCandidate {
    let source = match candidate.source {
        SignalSource::Microphone => "microphone",
        SignalSource::WindowTitle => "windowTitle",
        SignalSource::SlackLog => "slackLog",
        SignalSource::ZoomWindow => "zoomWindow",
    };
    let identity = match candidate.identity {
        MeetingIdentity::Desktop(app) => app_token(app),
        MeetingIdentity::Browser(exe) => exe.to_string(),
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
    pub signals: RecordedSignals,
    /// そのときに出ていた会議の候補
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<RecordedCandidate>,
    /// そのときに確定した出来事（[`event_name`] の形）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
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

impl MeetingRecord {
    /// 外に出す形にする: ウィンドウのタイトルを [`crate::debug_log::mask_text`] で伏せる。
    /// 会議の判定に使う言葉（サービスの名前・ブラウザの名前・`meet.google.com` など）は残るので、再生の結果は変わらない。
    /// 判定に使う末尾（「 | Discord」など）が欠けないよう、文字数では切らない。
    pub fn redacted(&self) -> Self {
        let mut record = self.clone();
        for entry in &mut record.entries {
            if let Some(titles) = entry.signals.window_titles.as_mut() {
                for window in &mut titles.windows {
                    window.title = crate::debug_log::mask_text(&window.title);
                }
            }
        }
        record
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

/// 出来事の名前。例: `started:googleMeet`・`ended:zoom`
pub fn event_name(event: MeetingEvent) -> String {
    let (kind, app) = match event {
        MeetingEvent::Started(app) => ("started", app),
        MeetingEvent::Ended(app) => ("ended", app),
    };
    format!("{kind}:{}", app_token(app))
}

/// 会議の検出の記録（メモリーの中だけ）。
#[derive(Debug, Default)]
pub struct MeetingRecorder {
    entries: VecDeque<RecordEntry>,
}

impl MeetingRecorder {
    /// 1 回分の様子を記録する。前の記録と同じ様子で、出来事もなければ残さない。
    pub fn record(&mut self, at: i64, observation: &Observation, event: Option<MeetingEvent>) {
        let signals = RecordedSignals::from_observation(observation);
        let unchanged = self
            .entries
            .back()
            .is_some_and(|last| last.signals == signals);
        if unchanged && event.is_none() {
            return;
        }
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(RecordEntry {
            at,
            signals,
            candidates: recorded_candidates(observation),
            event: event.map(event_name),
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 書き出す中身。`own_exe` は自分自身の実行ファイルのパス（名前だけを残す）。
    pub fn export(&self, app_version: &str, own_exe: Option<&str>) -> MeetingRecord {
        MeetingRecord {
            format: FORMAT.to_string(),
            app_version: app_version.to_string(),
            own_exe: own_exe.map(exe_name),
            entries: self.entries.iter().cloned().collect(),
            expected: Vec::new(),
            description: String::new(),
        }
    }
}

/// 記録を、製品と同じ間隔（[`POLL_MS`]）・同じ判定（[`MeetingTracker`] の既定の待ち時間）で再生し、
/// 確定した出来事を順に返す。記録のあいだの時刻は、直前の記録の様子が続いていたものとして扱う。
/// 最後の記録のあとも、会議の終わりの猶予がたつまで同じ様子のまま進める。
pub fn replay(record: &MeetingRecord) -> Result<Vec<String>, ReplayError> {
    if record.format != FORMAT {
        return Err(ReplayError::Format);
    }
    let Some(first) = record.entries.first() else {
        return Ok(Vec::new());
    };
    let mut tracker = MeetingTracker::default();
    let end = record
        .entries
        .last()
        .map(|entry| entry.at)
        .unwrap_or(first.at)
        + tracker.end_grace_ms
        + POLL_MS * 2;
    let own_exe = record.own_exe.as_deref();
    let mut events = Vec::new();
    let mut index = 0;
    let mut current = first.signals.to_observation()?;
    let mut now = first.at;
    while now <= end {
        while index + 1 < record.entries.len() && record.entries[index + 1].at <= now {
            index += 1;
            current = record.entries[index].signals.to_observation()?;
        }
        if let Some(event) = tracker.observe(&current, own_exe, now) {
            events.push(event_name(event));
        }
        now += POLL_MS;
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slack_log::{SlackFallbackReason, SlackLineKind, SlackView};

    fn observation(mic: &[(&str, bool)], windows: &[(&str, &str)]) -> Observation {
        Observation {
            mic_users: mic
                .iter()
                .map(|(id, in_use)| MicUser {
                    id: (*id).into(),
                    in_use: *in_use,
                })
                .collect(),
            windows: windows
                .iter()
                .map(|(exe, title)| WindowInfo {
                    exe: (*exe).into(),
                    title: (*title).into(),
                })
                .collect(),
            slack: None,
            zoom_meeting_window: false,
        }
    }

    /// 記録には、フルパス（利用者の名前を含む）や、検出に使わないウィンドウのタイトルを残さない。
    /// Slack のログからは、行の種類と時刻と状態の名前だけを残す。
    // [MTG-058][MTG-053]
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
        let recorded = RecordedSignals::from_observation(&seen);
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(!json.contains("山田"), "{json}");
        assert!(!json.contains("example.com"), "{json}");
        assert!(!json.contains("channelId"), "{json}");
        assert_eq!(
            recorded.microphone.unwrap().users,
            vec![
                RecordedMicUser {
                    app: "MSTeams_8wekyb3d8bbwe".into(),
                    in_use: false
                },
                RecordedMicUser {
                    app: "chrome.exe".into(),
                    in_use: true
                },
                RecordedMicUser {
                    app: "zoom.exe".into(),
                    in_use: false
                },
            ]
        );
        assert_eq!(
            recorded.window_titles.unwrap().windows,
            vec![RecordedWindow {
                exe: "chrome.exe".into(),
                title: "Meet - abc-defg-hij - Google Chrome".into(),
            }]
        );
        let slack = recorded.slack.unwrap();
        assert_eq!(slack.mode, "log");
        assert_eq!(slack.room.as_deref(), Some("join"));
        assert_eq!(slack.room_at.as_deref(), Some("[11/28/26, 13:22:33:760]"));
        assert!(slack.slack_running_before_join);
    }

    /// Zoom の会議の窓は、あるかないかだけを残す。欄の無い記録は、窓が無かったものとして再生する。
    // [MTG-058][MTG-057]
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
            serde_json::from_str(r#"{"microphone":{"users":[]},"windowTitles":{"windows":[]}}"#)
                .unwrap();
        assert!(!missing.zoom_meeting_window);
        assert!(!missing.to_observation().unwrap().zoom_meeting_window);

        let mut recorder = MeetingRecorder::default();
        recorder.record(0, &seen, None);
        seen.zoom_meeting_window = false;
        recorder.record(30_000, &seen, None);
        assert_eq!(
            replay(&recorder.export("0.0.0", None)).unwrap(),
            vec!["started:zoom".to_string(), "ended:zoom".to_string()]
        );
    }

    /// 様子が変わったときと、出来事があったときだけ残し、古いものから捨てる。
    // [MTG-058]
    #[test]
    fn only_changes_and_events_are_kept_up_to_the_capacity() {
        let mut recorder = MeetingRecorder::default();
        let idle = observation(&[(r"C:\x\zoom.exe", false)], &[]);
        let busy = observation(&[(r"C:\x\zoom.exe", true)], &[]);
        recorder.record(0, &idle, None);
        recorder.record(2_000, &idle, None);
        recorder.record(4_000, &busy, None);
        recorder.record(8_000, &busy, Some(MeetingEvent::Started(MeetingApp::Zoom)));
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
    // [MTG-058]
    #[test]
    fn a_record_replays_with_the_product_timing() {
        let mut recorder = MeetingRecorder::default();
        let quiet = observation(
            &[(r"C:\b\chrome.exe", false)],
            &[("chrome.exe", "Meet - abc-defg-hij - Google Chrome")],
        );
        let meeting = observation(
            &[(r"C:\b\chrome.exe", true)],
            &[("chrome.exe", "Meet - abc-defg-hij - Google Chrome")],
        );
        let other_tab = observation(
            &[(r"C:\b\chrome.exe", true)],
            &[("chrome.exe", "資料 - Google ドキュメント - Google Chrome")],
        );
        recorder.record(0, &quiet, None);
        recorder.record(10_000, &meeting, None);
        recorder.record(30_000, &other_tab, None);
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
    // [MTG-050][MTG-052][MTG-058]
    #[test]
    fn slack_log_and_microphone_fallback_replay() {
        let mut recorder = MeetingRecorder::default();
        let mut joined = observation(&[], &[]);
        joined.slack = Some(SlackView::log_room(
            SlackLineKind::Join,
            "[11/28/26, 13:22:33:760]",
            true,
        ));
        let mut left = observation(&[], &[]);
        left.slack = Some(SlackView::log_room(
            SlackLineKind::Leave,
            "[11/28/26, 13:40:26:408]",
            false,
        ));
        recorder.record(0, &joined, None);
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
        fallback.record(10_000, &busy, None);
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
    // [MTG-058]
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

    /// 書き出す形では、タイトルの秘密になりうる部分を伏せる。会議の判定に使う部分は残るので、再生の結果は変わらない。
    // [MTG-059]
    #[test]
    fn a_redacted_record_hides_secrets_and_replays_the_same() {
        let mut recorder = MeetingRecorder::default();
        let chrome = r"C:\b\chrome.exe";
        let quiet = observation(&[(chrome, false)], &[]);
        let meet = observation(
            &[(chrome, true)],
            &[(
                "chrome.exe",
                "https://meet.google.com/abc-defg-hij?authuser=SECRETQUERY - Google Chrome",
            )],
        );
        let discord = observation(
            &[(chrome, true)],
            &[(
                "chrome.exe",
                r"#雑談 | C:\Users\山田 太郎\x sk-proj-SECRETKEY123 - Discord - Google Chrome",
            )],
        );
        recorder.record(0, &quiet, None);
        recorder.record(10_000, &meet, None);
        recorder.record(40_000, &quiet, None);
        recorder.record(120_000, &discord, None);
        recorder.record(150_000, &quiet, None);
        let record = recorder.export("0.4.3", None);
        let redacted = record.redacted();
        let json = serde_json::to_string(&redacted).unwrap();
        for (label, secret) in [
            ("URL のクエリ", "SECRETQUERY"),
            ("API キー", "SECRETKEY"),
            ("利用者の名前", "山田"),
        ] {
            assert!(!json.contains(secret), "書き出す形に{label}が残っている");
        }
        assert!(serde_json::to_string(&record)
            .unwrap()
            .contains("SECRETQUERY"));
        let expected = vec![
            "started:googleMeet",
            "ended:googleMeet",
            "started:discord",
            "ended:discord",
        ];
        assert_eq!(replay(&record).unwrap(), expected);
        assert_eq!(replay(&redacted).unwrap(), expected);
    }
}
