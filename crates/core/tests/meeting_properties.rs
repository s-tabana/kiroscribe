//! 会議の開始・終了の判断に関する性質のテスト（property-based testing）。
//!
//! - CI で毎回同じ結果になるよう、既定では乱数の種と件数を固定する。
//! - 手元で件数や種を変えて探索する場合は、`PROPTEST_CASES`・`PROPTEST_RNG_SEED` で上書きする。
//! - 失敗時の再現用ファイル（`*.proptest-regressions`）はリポジトリに含めて管理する運用とし、
//!   テストファイルと同じ場所に書き出す設定（`FileFailurePersistence::WithSource`）を使う。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};
use kiroscribe_core::browser_signals::{
    active_tabs, extension_connected, is_target_host, safe_host, BrowserFrameSnap,
    BrowserProcessSnap, BrowserSignalWatcher, BrowserSignals, BrowserTabSnap, BrowserView,
    ExtensionNotices, RunningProcess, NOTICE_BROWSERS, STALE_MS,
};
use kiroscribe_core::meeting_record::{
    event_name, load_record, replay, MeetingRecord, MeetingRecorder, RecordedSignals, ReplayError,
    CAPACITY, POLL_MS,
};
use kiroscribe_core::meetings::{
    choose_candidate, detect, diagnose, meeting_candidates, same_service_continues,
    slack_exe_capture_active, still_active, CaptureSignal, CaptureSnap, Detection, MeetingApp,
    MeetingCandidate, MeetingEvent, MeetingIdentity, MeetingTracker, MicUser, Observation, Phase,
    SignalSource, CAPTURE_HOLD_MS, CAPTURE_ONLY_END_GRACE_MS, DEFAULT_END_GRACE_MS,
};
use kiroscribe_core::mic_store::{capture_report, CaptureSample};
use kiroscribe_core::slack_log::{
    SlackFallbackReason, SlackKept, SlackLineKind, SlackMode, SlackProcess, SlackView,
    SlackWatcher, MIC_FALLBACK_MS, MISSING_GRACE_MS,
};
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};
use serde_json::json;

/// CI 既定の実行件数（メモリ内の純粋ロジック）。
const PURE_CASES: u32 = 256;
/// CI 既定の実行件数（一時ファイル I/O を伴う性質）。
const IO_CASES: u32 = 64;
/// CI 既定の実行件数（Slack ログの回転・再起動条件を広く検証するため 256 件とする）。
const SLACK_IO_CASES: u32 = 256;

/// 仕様（MTG-007・MTG-148）の開始確定時間（4 秒）。
const SPEC_START_CONFIRM_MS: i64 = 4_000;
/// 仕様（MTG-008）の通常の終了猶予（20 秒）。
const SPEC_DEFAULT_END_GRACE_MS: i64 = 20_000;
/// 仕様（MTG-008・MTG-137）の録音セッション単独かつ録音中の終了猶予（5 分）。
const SPEC_CAPTURE_ONLY_END_GRACE_MS: i64 = 5 * 60 * 1_000;
/// 仕様（MTG-143）の録音セッション読み取り失敗・読み残し時の保持時間（60 秒）。
const SPEC_CAPTURE_HOLD_MS: i64 = 60_000;
/// 仕様（MTG-117）の非参加中マイク継続によるマイク判定への切り替え時間（60 秒）。
const SPEC_MIC_FALLBACK_MS: i64 = 60_000;
/// 仕様（MTG-194・MTG-200）のブラウザ拡張機能通知の有効期限（75 秒）。
const SPEC_STALE_MS: i64 = 75_000;
/// 仕様（MTG-007・MTG-162）の会議検出および記録再生の調査間隔（2 秒）。
const SPEC_POLL_MS: i64 = 2_000;
/// 仕様（MTG-153）のメモリーに保持する会議検出記録の上限件数（300 件）。
const SPEC_RECORD_CAPACITY: usize = 300;

/// 乱数の種と件数を固定した設定を返す。環境変数での上書きを許す。
fn prop_config(default_cases: u32, default_seed: u64) -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = default_cases;
    }
    if config.rng_seed == RngSeed::Random {
        config.rng_seed = RngSeed::Fixed(default_seed);
    }
    if config.failure_persistence.is_some() {
        config.failure_persistence = Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        )));
    }
    config
}

const OWN_EXE_PATH: &str = r"C:\Users\SampleUser\AppData\Local\Kiroscribe\kiroscribe.exe";
const BROWSER_STARTED_AT_1: &str = "2026-06-15T09:00:00.000Z";
const BROWSER_STARTED_AT_2: &str = "2026-06-15T10:00:00.000Z";
/// 夏時間のない固定基準時刻（2026-06-15 12:00:00 UTC）。
const BASE_UNIX_MS: i64 = 1_781_524_800_000;

fn arb_meeting_app() -> impl Strategy<Value = MeetingApp> {
    prop_oneof![
        Just(MeetingApp::GoogleMeet),
        Just(MeetingApp::SlackHuddle),
        Just(MeetingApp::Zoom),
        Just(MeetingApp::Teams),
        Just(MeetingApp::Discord),
    ]
}

fn arb_desktop_only_app() -> impl Strategy<Value = MeetingApp> {
    prop_oneof![
        Just(MeetingApp::Zoom),
        Just(MeetingApp::Teams),
        Just(MeetingApp::Discord),
    ]
}

fn arb_mic_id() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(r"C:\Users\SampleUser\AppData\Local\slack\app-4.53.0\slack.exe".to_string()),
        Just("91750D7E.Slack_8she8kybcnzg4".to_string()),
        Just("com.tinyspeck.slackdesktop_8yrtsj140pw4g".to_string()),
        Just(r"C:\Users\SampleUser\AppData\Roaming\Zoom\bin\Zoom.exe".to_string()),
        Just(r"C:\Users\SampleUser\AppData\Roaming\Zoom\bin\CptHost.exe".to_string()),
        Just(
            r"C:\Program Files\WindowsApps\MSTeams_25000.1.0.0_x64__8wekyb3d8bbwe\ms-teams.exe"
                .to_string()
        ),
        Just("ms-teams_modulehost.exe".to_string()),
        Just("MSTeams_8wekyb3d8bbwe".to_string()),
        Just("MicrosoftTeams_8wekyb3d8bbwe".to_string()),
        Just(r"C:\Users\SampleUser\AppData\Local\Discord\app-1.0.9\Discord.exe".to_string()),
        Just("discordptb.exe".to_string()),
        Just("discordcanary.exe".to_string()),
        Just("discorddevelopment.exe".to_string()),
        Just(r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string()),
        Just(r"C:\Program Files\Zen Browser\zen.exe".to_string()),
        Just(OWN_EXE_PATH.to_string()),
        Just(r"C:\Users\SampleUser\AppData\Local\slack\Update.exe".to_string()),
        Just(
            r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application\msedgewebview2.exe"
                .to_string()
        ),
        Just(r"C:\Users\SampleUser\Apps\SampleRecorder\recorder.exe".to_string()),
    ]
}

fn arb_excluded_app_id() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(r"C:\Users\SampleUser\AppData\Local\slack\Update.exe".to_string()),
        Just(r"C:\Program Files\WindowsApps\MSTeams_25000.1.0.0_x64__8wekyb3d8bbwe\ms-teamsupdate.exe".to_string()),
        Just("msteams_autostarter.exe".to_string()),
        Just("msedgewebview2.exe".to_string()),
        Just("zcscpthost.exe".to_string()),
        Just(r"C:\Tools\zoomit.exe".to_string()),
        Just(r"C:\Tools\slack-helper.exe".to_string()),
        Just("91750D7E.Slack_".to_string()),
        Just("MSTeams_".to_string()),
        Just("Contoso.Slack_abcdefghijklm".to_string()),
        Just("com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g".to_string()),
        Just(r"C:\Users\SampleUser\Apps\AudioTool\audiotool.exe".to_string()),
    ]
}

fn arb_own_exe_variant() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(OWN_EXE_PATH.to_string()),
        Just(r"C:\Users\SampleUser\AppData\Local\Kiroscribe\KIROSCRIBE.EXE".to_string()),
        Just(r"C:#Users#SampleUser#AppData#Local#Kiroscribe#kiroscribe.exe".to_string()),
        Just("kiroscribe.exe".to_string()),
    ]
}

fn arb_target_host() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("meet.google.com".to_string()),
        Just("app.slack.com".to_string()),
        Just("discord.com".to_string()),
        Just("teams.microsoft.com".to_string()),
        Just("teams.live.com".to_string()),
        Just("teams.cloud.microsoft".to_string()),
        Just("example-org.zoom.us".to_string()),
        Just("us02web.zoom.us".to_string()),
    ]
}

fn arb_any_host() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => arb_target_host(),
        1 => Just("zoom.us".to_string()),
        1 => Just("example.com".to_string()),
        1 => Just("other".to_string()),
    ]
}

fn arb_capture_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("discord.exe".to_string()),
        Just("discordptb.exe".to_string()),
        Just("zoom.exe".to_string()),
        Just("cpthost.exe".to_string()),
        Just("ms-teams.exe".to_string()),
        Just("ms-teams_modulehost.exe".to_string()),
        Just("slack.exe".to_string()),
        Just("kiroscribe.exe".to_string()),
        Just("update.exe".to_string()),
        Just("msedgewebview2.exe".to_string()),
        Just("chrome.exe".to_string()),
        Just("system".to_string()),
        Just("unknown".to_string()),
        Just("other".to_string()),
    ]
}

fn arb_capture_state() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => Just("active".to_string()),
        2 => Just("inactive".to_string()),
        1 => Just("expired".to_string()),
        1 => Just("other".to_string()),
    ]
}

fn arb_capture_signal() -> impl Strategy<Value = Option<CaptureSignal>> {
    let snap = (arb_capture_name(), arb_capture_state()).prop_map(|(name, state)| CaptureSnap {
        name: name.into(),
        state,
    });
    prop_oneof![
        2 => Just(None),
        1 => Just(Some(CaptureSignal::failed())),
        4 => (any::<bool>(), proptest::collection::vec(snap, 0..5)).prop_map(|(complete, sessions)| {
            Some(CaptureSignal {
                opened: true,
                complete,
                sessions,
            })
        }),
    ]
}

fn arb_slack_view() -> impl Strategy<Value = Option<SlackView>> {
    let kept = |kind: SlackLineKind| {
        Some(SlackKept {
            kind,
            at_text: Some("[06/15/26, 12:00:00:000]".to_string()),
        })
    };
    let huddle_state = prop_oneof![
        2 => Just(Some("STARTED".to_string())),
        1 => Just(Some("NOT_STARTED".to_string())),
        1 => Just(None),
    ];
    let room_kind = prop_oneof![
        Just(None),
        Just(Some(SlackLineKind::Join)),
        Just(Some(SlackLineKind::Leave)),
    ];
    prop_oneof![
        3 => Just(None),
        4 => (room_kind, huddle_state, any::<bool>()).prop_map(move |(room, hs, running)| {
            let room_kept = room.and_then(kept);
            Some(SlackView {
                mode: SlackMode::Log,
                reason: None,
                last_line: room_kept.clone(),
                room: room_kept,
                huddle_state: hs,
                slack_running_before_join: running,
                removed_huddle: false,
            })
        }),
        2 => prop_oneof![
            Just(SlackFallbackReason::NotFound),
            Just(SlackFallbackReason::BadTimestamp),
            Just(SlackFallbackReason::MicWhileIdle),
        ]
        .prop_map(|reason| Some(SlackView::microphone(reason))),
    ]
}

#[derive(Debug, Clone)]
struct FrameBlueprint {
    frame_id: u64,
    host: String,
    mic_count: u64,
    age_ms: i64,
}

#[derive(Debug, Clone)]
struct BrowserBlueprint {
    exe: String,
    pid: u32,
    started_at: &'static str,
    ended: bool,
    tab_id: u64,
    frames: Vec<FrameBlueprint>,
}

impl BrowserBlueprint {
    fn materialize(&self, at_ms: i64) -> BrowserView {
        let frames = self
            .frames
            .iter()
            .map(|f| BrowserFrameSnap {
                frame_id: f.frame_id,
                host: f.host.clone(),
                mic_count: f.mic_count,
                connection_count: u64::from(f.mic_count > 0),
                notified_at_ms: at_ms.saturating_sub(f.age_ms),
            })
            .collect();
        BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: self.exe.clone(),
                pid: self.pid,
                started_at: self.started_at.to_string(),
                ended: self.ended,
                hello_version: Some("0.5.11".to_string()),
                tabs: vec![BrowserTabSnap {
                    tab_id: self.tab_id,
                    frames,
                }],
            }],
        }
    }
}

fn arb_browser_blueprint() -> impl Strategy<Value = Option<BrowserBlueprint>> {
    let frame = (
        0u64..3,
        arb_any_host(),
        0u64..3,
        prop_oneof![
            4 => 0i64..=SPEC_STALE_MS,
            1 => (SPEC_STALE_MS + 1)..=(SPEC_STALE_MS + 30_000),
        ],
    )
        .prop_map(|(frame_id, host, mic_count, age_ms)| FrameBlueprint {
            frame_id,
            host,
            mic_count,
            age_ms,
        });
    let exe = prop_oneof![
        Just("zen.exe".to_string()),
        Just("brave.exe".to_string()),
        Just("chrome.exe".to_string()),
        Just("firefox.exe".to_string()),
    ];
    let started_at = prop_oneof![Just(BROWSER_STARTED_AT_1), Just(BROWSER_STARTED_AT_2)];
    prop_oneof![
        2 => Just(None),
        3 => (
            exe,
            10u32..12,
            started_at,
            any::<bool>(),
            1u64..3,
            proptest::collection::vec(frame, 1..4),
        )
            .prop_map(|(exe, pid, started_at, ended, tab_id, frames)| {
                Some(BrowserBlueprint {
                    exe,
                    pid,
                    started_at,
                    ended,
                    tab_id,
                    frames,
                })
            }),
    ]
}

#[derive(Debug, Clone)]
struct StepBlueprint {
    dt_ms: i64,
    mic_users: Vec<(String, bool)>,
    slack: Option<SlackView>,
    zoom_meeting_window: bool,
    browser: Option<BrowserBlueprint>,
    capture: Option<CaptureSignal>,
    recording_app: Option<MeetingApp>,
}

impl StepBlueprint {
    fn to_observation(&self, now_ms: i64) -> Observation {
        Observation {
            mic_users: self
                .mic_users
                .iter()
                .map(|(id, in_use)| MicUser {
                    id: id.clone(),
                    in_use: *in_use,
                })
                .collect(),
            slack: self.slack.clone(),
            zoom_meeting_window: self.zoom_meeting_window,
            browser: self.browser.as_ref().map(|b| b.materialize(now_ms)),
            at_ms: now_ms,
            capture: self.capture.clone(),
        }
    }
}

fn arb_dt_ms() -> impl Strategy<Value = i64> {
    prop_oneof![
        1 => Just(0i64),
        1 => Just(1_000i64),
        5 => Just(2_000i64),
        2 => Just(4_000i64),
        2 => Just(10_000i64),
        2 => Just(20_000i64),
        1 => Just(60_000i64),
        1 => Just(60_001i64),
        1 => Just(300_000i64),
    ]
}

fn arb_step_blueprint() -> impl Strategy<Value = StepBlueprint> {
    (
        arb_dt_ms(),
        proptest::collection::vec((arb_mic_id(), any::<bool>()), 0..4),
        arb_slack_view(),
        any::<bool>(),
        arb_browser_blueprint(),
        arb_capture_signal(),
        proptest::option::of(arb_meeting_app()),
    )
        .prop_map(
            |(dt_ms, mic_users, slack, zoom_meeting_window, browser, capture, recording_app)| {
                StepBlueprint {
                    dt_ms,
                    mic_users,
                    slack,
                    zoom_meeting_window,
                    browser,
                    capture,
                    recording_app,
                }
            },
        )
}

/// 現実的な会議シナリオ（開始・継続・途切れ・切替・終了）を多く含む入力列を作る。
fn arb_step_sequence() -> impl Strategy<Value = Vec<StepBlueprint>> {
    // 同じ観測を数回繰り返す塊を混ぜ、開始確定（4 秒以上）と終了猶予を十分に踏ませる。
    let burst = (arb_step_blueprint(), 1usize..5)
        .prop_map(|(step, repeat)| std::iter::repeat_n(step, repeat).collect::<Vec<_>>());
    proptest::collection::vec(burst, 1..15)
        .prop_map(|chunks| chunks.into_iter().flatten().collect())
}

fn format_slack_stamp(unix_ms: i64) -> String {
    DateTime::from_timestamp_millis(unix_ms)
        .expect("有効な時刻")
        .with_timezone(&Local)
        .format("[%m/%d/%y, %H:%M:%S:%3f]")
        .to_string()
}

fn format_rfc3339(unix_ms: i64) -> String {
    DateTime::from_timestamp_millis(unix_ms)
        .expect("有効な時刻")
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// =============================================================================
// 1. 会議ライフサイクル不変条件と決定性
// =============================================================================

/// MTG-006: デスクトップの会議アプリ、ブラウザの会議、録音セッションだけのデスクトップの順に選ぶ。
/// 同じ順位の中は、候補の並びの先頭を選ぶ。
fn spec_chosen(candidates: &[MeetingCandidate]) -> Option<MeetingCandidate> {
    candidates
        .iter()
        .copied()
        .min_by_key(|c| match (c.identity, c.source) {
            (MeetingIdentity::Desktop(_), SignalSource::Capture) => 2,
            (MeetingIdentity::Desktop(_), _) => 0,
            (MeetingIdentity::Tab(_), _) => 1,
        })
}

/// MTG-006・MTG-136: 候補から、いま検出している会議を決める。
/// 同じサービスに録音セッション以外の候補が無いときだけ、録音セッションだけを根拠にした会議とする。
fn spec_detection(candidates: &[MeetingCandidate]) -> Option<Detection> {
    let chosen = spec_chosen(candidates)?;
    let tab = match chosen.identity {
        MeetingIdentity::Tab(tab) => Some(tab),
        MeetingIdentity::Desktop(_) => None,
    };
    let capture_only = chosen.source == SignalSource::Capture
        && !candidates
            .iter()
            .any(|c| c.service == chosen.service && c.source != SignalSource::Capture);
    Some(Detection {
        app: chosen.service,
        via_browser: tab.is_some(),
        tab,
        capture_only,
    })
}

/// MTG-041・MTG-085・MTG-087: 始まった会議自身の候補。
/// ブラウザの会議はそのタブの候補、デスクトップの会議はそのアプリの候補とする。
/// 識別が同じでも、サービスが違う候補は含めない。
fn spec_is_own_candidate(meeting: &Detection, candidate: &MeetingCandidate) -> bool {
    let same_identity = match candidate.identity {
        MeetingIdentity::Tab(tab) => meeting.tab == Some(tab),
        MeetingIdentity::Desktop(app) => meeting.tab.is_none() && app == meeting.app,
    };
    same_identity && candidate.service == meeting.app
}

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0101))]

    // [MTG-007][MTG-008][MTG-010][MTG-041][MTG-068][MTG-069][MTG-085][MTG-086][MTG-142]
    // 仕様: docs/spec/mtg.md MTG-007・MTG-008・MTG-068・MTG-010・MTG-069・MTG-041・MTG-085・MTG-086・MTG-142（開始・終了の対、無根拠開始禁止、継続中終了禁止、決定性）
    #[test]
    fn meeting_tracker_lifecycle_and_determinism(steps in arb_step_sequence()) {
        let mut tracker = MeetingTracker::default();
        let mut replay_tracker = MeetingTracker::default();
        let own = Some(OWN_EXE_PATH);
        let mut now_ms = 0i64;

        // MTG-007・MTG-008・MTG-137: 製品の定数と既定値が仕様の数値と一致することを確かめる。
        prop_assert_eq!(tracker.start_confirm_ms, SPEC_START_CONFIRM_MS);
        prop_assert_eq!(DEFAULT_END_GRACE_MS, SPEC_DEFAULT_END_GRACE_MS);
        prop_assert_eq!(tracker.end_grace_ms, SPEC_DEFAULT_END_GRACE_MS);
        prop_assert_eq!(CAPTURE_ONLY_END_GRACE_MS, SPEC_CAPTURE_ONLY_END_GRACE_MS);
        prop_assert_eq!(
            tracker.capture_only_end_grace_ms,
            SPEC_CAPTURE_ONLY_END_GRACE_MS
        );

        // 独立に追跡する開始前・進行中の最小限の履歴（仕様の時刻条件を検証するため）。
        let mut active_state: Option<(MeetingApp, bool, i64)> = None;
        let mut idle_candidate_since: Option<(MeetingApp, i64)> = None;
        let mut preempt_candidate_since: Option<(MeetingApp, i64)> = None;

        for step in &steps {
            now_ms = now_ms.saturating_add(step.dt_ms);
            let obs = step.to_observation(now_ms);
            let prev_active = tracker.active();

            tracker.set_recording_app(step.recording_app);
            replay_tracker.set_recording_app(step.recording_app);
            let prev_rec = tracker.recording_app();

            let event = tracker.observe(&obs, own, now_ms);
            let replay_event = replay_tracker.observe(&obs, own, now_ms);

            // 決定性: 同じ入力列を別の tracker に流すと毎回完全に一致する。
            prop_assert_eq!(event, replay_event);
            prop_assert_eq!(tracker.active(), replay_tracker.active());
            prop_assert_eq!(tracker.phase(), replay_tracker.phase());

            let judged = tracker.judged(&obs);
            let candidates = meeting_candidates(judged.as_ref(), own);
            let detected = spec_detection(&candidates);
            prop_assert_eq!(detect(judged.as_ref(), own), detected);

            // MTG-041・MTG-085・MTG-086: 進行中の会議は、自身の候補がある間と、
            // MTG-006 で選んだ候補が同じサービスである間、続いているとみなす。
            let continuing = prev_active.is_some_and(|prev| {
                let own_candidate = candidates.iter().any(|c| spec_is_own_candidate(&prev, c));
                let chosen_same_service =
                    spec_chosen(&candidates).is_some_and(|c| c.service == prev.app);
                own_candidate || chosen_same_service
            });
            if let Some(prev) = prev_active {
                let own_candidate = candidates.iter().any(|c| spec_is_own_candidate(&prev, c));
                prop_assert_eq!(still_active(judged.as_ref(), &prev, own), own_candidate);
                // ブラウザの会議を自身のタブの候補で続ける判定は、still_active が受け持つ。
                prop_assert_eq!(
                    same_service_continues(&prev, &candidates),
                    (!prev.via_browser && own_candidate)
                        || spec_chosen(&candidates).is_some_and(|c| c.service == prev.app)
                );
            }

            match event {
                Some(MeetingEvent::Started { app, capture_only }) => {
                    // 開始は非進行中からだけ発生し、二重開始しない。
                    prop_assert!(prev_active.is_none(), "進行中 {prev_active:?} に Started({app:?}) が出た");
                    // 根拠が 1 つも無い間は開始を出さない。
                    prop_assert!(!candidates.is_empty(), "候補が空なのに Started({app:?}) が出た");
                    // 開始した会議の active 状態と一致する。
                    let current = tracker.active().expect("Started 後は active がある");
                    prop_assert_eq!(current.app, app);
                    prop_assert_eq!(current.capture_only, capture_only);
                    // 開始確定までの 4 秒条件（直前に別会議を切替終了した候補引継ぎを含む）。
                    if let Some((cand_app, since)) = idle_candidate_since {
                        prop_assert_eq!(cand_app, app);
                        prop_assert!(
                            now_ms - since >= SPEC_START_CONFIRM_MS,
                            "開始確定が早すぎる: {}ms < {}ms",
                            now_ms - since,
                            SPEC_START_CONFIRM_MS
                        );
                    } else {
                        prop_assert!(false, "候補の観測履歴なしに Started({app:?}) が出た");
                    }
                    active_state = Some((app, capture_only, now_ms));
                    idle_candidate_since = None;
                    preempt_candidate_since = None;
                }
                Some(MeetingEvent::CaptureOnlyCleared(app)) => {
                    // capture_only な会議に対して 1 回だけ発生する。
                    let prev = prev_active.expect("非進行中に CaptureOnlyCleared が出た");
                    prop_assert_eq!(prev.app, app);
                    prop_assert!(prev.capture_only, "通常会議に CaptureOnlyCleared が出た");
                    let current = tracker.active().expect("CaptureOnlyCleared 後も進行中");
                    prop_assert_eq!(current.app, app);
                    prop_assert!(!current.capture_only);
                    active_state = Some((app, false, now_ms));
                    preempt_candidate_since = None;
                }
                Some(MeetingEvent::Ended(app)) => {
                    // 終了は開始のあとにだけ出て、直前の進行中アプリと一致する。
                    let prev = prev_active.expect("開始前に Ended が出た");
                    prop_assert_eq!(prev.app, app);
                    prop_assert!(tracker.active().is_none(), "Ended 後に active が残っている");

                    if continuing {
                        // 継続根拠がある間に終了してよいのは、未録音の capture_only 会議が
                        // 別アプリの非 capture 根拠に 4 秒以上上書きされたときだけ（MTG-010・MTG-142）。
                        prop_assert!(
                            prev.capture_only && prev_rec != Some(prev.app),
                            "継続根拠があるのに終了した: prev={prev:?}, rec={prev_rec:?}"
                        );
                        let det = detected.expect("切替先の検出がある");
                        prop_assert_ne!(det.app, prev.app);
                        prop_assert!(!det.capture_only);
                        let (p_app, since) = preempt_candidate_since.expect("切替候補の履歴がある");
                        prop_assert_eq!(p_app, det.app);
                        prop_assert!(now_ms - since >= SPEC_START_CONFIRM_MS);
                        idle_candidate_since = preempt_candidate_since;
                    } else {
                        // 非継続で終了した場合は、猶予経過または別アプリ 4 秒継続切替のどちらか。
                        let (_, prev_co, last_seen) = active_state.expect("進行中状態がある");
                        let grace = if prev_co && prev_rec == Some(prev.app) {
                            SPEC_CAPTURE_ONLY_END_GRACE_MS
                        } else {
                            SPEC_DEFAULT_END_GRACE_MS
                        };
                        let by_grace = now_ms - last_seen >= grace;
                        let by_switch = detected.is_some_and(|det| {
                            det.app != prev.app
                                && preempt_candidate_since.is_some_and(|(p_app, since)| {
                                    p_app == det.app && now_ms - since >= SPEC_START_CONFIRM_MS
                                })
                        });
                        prop_assert!(
                            by_grace || by_switch,
                            "猶予({grace}ms)未経過かつ切替条件未達で終了した: elapsed={}ms",
                            now_ms - last_seen
                        );
                        // 終了の瞬間に別アプリが見えていた場合、その候補開始時刻を引き継ぐ。
                        idle_candidate_since = match detected {
                            Some(det) => match preempt_candidate_since {
                                Some((p_app, since)) if p_app == det.app => Some((p_app, since)),
                                _ => Some((det.app, now_ms)),
                            },
                            None => None,
                        };
                    }
                    active_state = None;
                    preempt_candidate_since = None;
                }
                None => {
                    prop_assert_eq!(tracker.active(), prev_active);
                    if let Some(prev) = prev_active {
                        // MTG-008・MTG-041・MTG-085・MTG-086: 続いている回は進行中、続きでない回は終了の猶予の間になる。
                        let expected_phase = if continuing {
                            Phase::Active(prev.app)
                        } else {
                            Phase::Fading(prev.app)
                        };
                        prop_assert_eq!(tracker.phase(), expected_phase);
                        if continuing {
                            if let Some((_, co, last_seen)) = &mut active_state {
                                *last_seen = now_ms;
                                let preempting = *co
                                    && prev_rec != Some(prev.app)
                                    && detected.is_some_and(|d| d.app != prev.app && !d.capture_only);
                                if preempting {
                                    let det = detected.unwrap();
                                    match preempt_candidate_since {
                                        Some((p_app, _)) if p_app == det.app => {}
                                        _ => preempt_candidate_since = Some((det.app, now_ms)),
                                    }
                                } else {
                                    preempt_candidate_since = None;
                                }
                            }
                        } else {
                            match detected {
                                Some(det) if det.app != prev.app => match preempt_candidate_since {
                                    Some((p_app, _)) if p_app == det.app => {}
                                    _ => preempt_candidate_since = Some((det.app, now_ms)),
                                },
                                _ => preempt_candidate_since = None,
                            }
                            // MTG-008・MTG-069: 猶予か切替の条件に達した回は、終了していなければならない。
                            let (_, co, last_seen) = active_state.expect("進行中状態がある");
                            let grace = if co && prev_rec == Some(prev.app) {
                                SPEC_CAPTURE_ONLY_END_GRACE_MS
                            } else {
                                SPEC_DEFAULT_END_GRACE_MS
                            };
                            prop_assert!(
                                now_ms - last_seen < grace,
                                "猶予({grace}ms)を過ぎても終了しない: elapsed={}ms",
                                now_ms - last_seen
                            );
                            prop_assert!(!preempt_candidate_since
                                .is_some_and(|(_, since)| now_ms - since >= SPEC_START_CONFIRM_MS));
                        }
                    } else {
                        match detected {
                            Some(det) => match idle_candidate_since {
                                Some((c_app, _)) if c_app == det.app => {}
                                _ => idle_candidate_since = Some((det.app, now_ms)),
                            },
                            None => idle_candidate_since = None,
                        }
                    }
                }
            }

            // phase と active / confirming_since の整合性。
            match tracker.active() {
                Some(active) => {
                    prop_assert!(tracker.confirming_since().is_none());
                    prop_assert!(matches!(
                        tracker.phase(),
                        Phase::Active(a) | Phase::Fading(a) if a == active.app
                    ));
                }
                None => match tracker.confirming_since() {
                    Some(_) => prop_assert!(matches!(tracker.phase(), Phase::Confirming(_))),
                    None => prop_assert_eq!(tracker.phase(), Phase::Idle),
                },
            }
        }
    }
}

// =============================================================================
// 2. 優先順位・自分自身と対象外アプリの除外・diagnose の一致
// =============================================================================

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0102))]

    // [MTG-005][MTG-006][MTG-040][MTG-055][MTG-056][MTG-132][MTG-133][MTG-135][LOG-025]
    // 仕様: docs/spec/mtg.md MTG-005・MTG-006・MTG-055・MTG-056・MTG-064・MTG-132〜MTG-135、docs/spec/log.md LOG-025
    #[test]
    fn meeting_detection_priority_and_exclusions(
        step in arb_step_blueprint(),
        own_variant in arb_own_exe_variant(),
        excluded_ids in proptest::collection::vec(arb_excluded_app_id(), 1..5),
    ) {
        let now_ms = 10_000;
        let base = step.to_observation(now_ms);
        let own = Some(OWN_EXE_PATH);

        let base_candidates = meeting_candidates(&base, own);
        let base_detect = detect(&base, own);
        let base_diag = diagnose(&base, own);

        // diagnose の判定アプリは detect と一致する。Kiroscribe 自身は mic_in_use に入らない（MTG-005）。
        prop_assert_eq!(base_diag.app, base_detect.map(|d| d.app));
        prop_assert!(
            !base_diag.mic_in_use.iter().any(|name| name == "kiroscribe.exe"),
            "Kiroscribe 自身が mic_in_use に含まれた: {base_diag:?}"
        );

        // Kiroscribe 自身のマイク使用・録音セッションを加えても、候補・判定・診断は変わらない（MTG-005）。
        let mut with_own = base.clone();
        with_own.mic_users.push(MicUser {
            id: own_variant.clone(),
            in_use: true,
        });
        if let Some(capture) = &mut with_own.capture {
            if capture.opened {
                capture.sessions.push(CaptureSnap {
                    name: "kiroscribe.exe".into(),
                    state: "active".to_string(),
                });
            }
        }
        prop_assert_eq!(&meeting_candidates(&with_own, own), &base_candidates);
        prop_assert_eq!(detect(&with_own, own), base_detect);
        prop_assert_eq!(&diagnose(&with_own, own), &base_diag);

        // 対象外・類似名のアプリをマイク使用・録音セッションに追加しても、候補と判定が変わらない（MTG-056）。
        let mut with_excluded = base.clone();
        for id in &excluded_ids {
            with_excluded.mic_users.push(MicUser {
                id: id.clone(),
                in_use: true,
            });
        }
        if let Some(capture) = &mut with_excluded.capture {
            if capture.opened {
                capture.sessions.push(CaptureSnap {
                    name: "update.exe".into(),
                    state: "active".to_string(),
                });
                capture.sessions.push(CaptureSnap {
                    name: "msedgewebview2.exe".into(),
                    state: "active".to_string(),
                });
                capture.sessions.push(CaptureSnap {
                    name: "zcscpthost.exe".into(),
                    state: "active".to_string(),
                });
            }
        }
        prop_assert_eq!(&meeting_candidates(&with_excluded, own), &base_candidates);
        prop_assert_eq!(detect(&with_excluded, own), base_detect);

        // 優先順位: 確定根拠デスクトップ > ブラウザ > 録音セッション単独（MTG-006）。
        let has_confirmed_desktop = base_candidates
            .iter()
            .any(|c| matches!(c.source, SignalSource::SlackLog | SignalSource::Microphone | SignalSource::ZoomWindow));
        let has_browser = base_candidates
            .iter()
            .any(|c| c.source == SignalSource::Browser);
        let has_capture = base_candidates
            .iter()
            .any(|c| c.source == SignalSource::Capture);

        match base_detect {
            Some(d) => {
                if has_confirmed_desktop {
                    prop_assert!(!d.via_browser && !d.capture_only);
                } else if has_browser {
                    prop_assert!(d.via_browser && !d.capture_only);
                } else {
                    prop_assert!(has_capture);
                    prop_assert!(!d.via_browser && d.capture_only);
                }
                // capture_only は同じサービスに録音セッション以外の候補が無いときだけ真（MTG-136）。
                let has_non_capture_for_app = base_candidates
                    .iter()
                    .any(|c| c.service == d.app && c.source != SignalSource::Capture);
                prop_assert_eq!(d.capture_only, !has_non_capture_for_app);
                prop_assert_eq!(choose_candidate(&base_candidates).map(|c| c.service), Some(d.app));
            }
            None => {
                prop_assert!(!has_confirmed_desktop && !has_browser && !has_capture);
            }
        }

        // Slack の録音セッションが Active であることだけでは、Slack ハドルの候補を作らない（MTG-223・MTG-133）。
        let slack_capture_only_obs = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: true,
                sessions: vec![CaptureSnap {
                    name: "slack.exe".into(),
                    state: "active".to_string(),
                }],
            }),
            ..Observation::default()
        };
        prop_assert!(meeting_candidates(&slack_capture_only_obs, own).is_empty());
        prop_assert_eq!(detect(&slack_capture_only_obs, own), None);
    }
}

// =============================================================================
// 3. capture_only の終了猶予（5 分／20 秒）・別根拠への昇格・未録音時の切替
// =============================================================================

fn capture_only_obs(app: MeetingApp, active: bool) -> Observation {
    let exe = match app {
        MeetingApp::Zoom => "zoom.exe",
        MeetingApp::Teams => "ms-teams.exe",
        MeetingApp::Discord => "discord.exe",
        MeetingApp::SlackHuddle | MeetingApp::GoogleMeet => unreachable!(),
    };
    Observation {
        capture: Some(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![CaptureSnap {
                name: exe.into(),
                state: if active { "active" } else { "inactive" }.to_string(),
            }],
        }),
        ..Observation::default()
    }
}

fn confirmed_obs(app: MeetingApp, at_ms: i64) -> Observation {
    match app {
        MeetingApp::Zoom => Observation {
            zoom_meeting_window: true,
            at_ms,
            ..Observation::default()
        },
        MeetingApp::Teams => Observation {
            mic_users: vec![MicUser {
                id: "ms-teams.exe".to_string(),
                in_use: true,
            }],
            at_ms,
            ..Observation::default()
        },
        MeetingApp::Discord => Observation {
            mic_users: vec![MicUser {
                id: "discord.exe".to_string(),
                in_use: true,
            }],
            at_ms,
            ..Observation::default()
        },
        MeetingApp::SlackHuddle => Observation {
            slack: Some(SlackView {
                mode: SlackMode::Log,
                reason: None,
                room: Some(SlackKept {
                    kind: SlackLineKind::Join,
                    at_text: Some("[06/15/26, 12:00:00:000]".to_string()),
                }),
                last_line: Some(SlackKept {
                    kind: SlackLineKind::Join,
                    at_text: Some("[06/15/26, 12:00:00:000]".to_string()),
                }),
                huddle_state: Some("STARTED".to_string()),
                slack_running_before_join: true,
                removed_huddle: false,
            }),
            at_ms,
            ..Observation::default()
        },
        MeetingApp::GoogleMeet => Observation {
            browser: Some(BrowserView {
                processes: vec![BrowserProcessSnap {
                    exe: "zen.exe".to_string(),
                    pid: 10,
                    started_at: BROWSER_STARTED_AT_1.to_string(),
                    ended: false,
                    hello_version: Some("0.5.11".to_string()),
                    tabs: vec![BrowserTabSnap {
                        tab_id: 1,
                        frames: vec![BrowserFrameSnap {
                            frame_id: 0,
                            host: "meet.google.com".to_string(),
                            mic_count: 1,
                            connection_count: 1,
                            notified_at_ms: at_ms,
                        }],
                    }],
                }],
            }),
            at_ms,
            ..Observation::default()
        },
    }
}

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0103))]

    // [MTG-007][MTG-008][MTG-010][MTG-067][MTG-068][MTG-137][MTG-138][MTG-140][MTG-142]
    // 仕様: docs/spec/mtg.md MTG-007・MTG-008・MTG-067・MTG-068・MTG-010・MTG-137・MTG-138・MTG-140・MTG-142（4 秒の開始確定、capture_only の 5 分/20 秒猶予、通常会議への昇格、未録音時の別アプリ切替）
    #[test]
    fn capture_only_grace_upgrade_and_preemption(
        app in arb_desktop_only_app(),
        other_app in arb_meeting_app(),
        is_recording in any::<bool>(),
        upgrade_same_app in any::<bool>(),
        before_confirm_ms in prop_oneof![
            1i64..SPEC_START_CONFIRM_MS,
            Just(SPEC_START_CONFIRM_MS - 1),
        ],
        mute_ms in prop_oneof![
            1_000i64..SPEC_DEFAULT_END_GRACE_MS,
            SPEC_DEFAULT_END_GRACE_MS..SPEC_CAPTURE_ONLY_END_GRACE_MS,
            SPEC_CAPTURE_ONLY_END_GRACE_MS..360_000,
        ],
    ) {
        let mut tracker = MeetingTracker::default();
        // MTG-007・MTG-008・MTG-137: 開始確定 4 秒と終了猶予 20 秒・5 分が仕様値と一致することを確かめる。
        prop_assert_eq!(tracker.start_confirm_ms, SPEC_START_CONFIRM_MS);
        prop_assert_eq!(DEFAULT_END_GRACE_MS, SPEC_DEFAULT_END_GRACE_MS);
        prop_assert_eq!(CAPTURE_ONLY_END_GRACE_MS, SPEC_CAPTURE_ONLY_END_GRACE_MS);

        let active_obs = capture_only_obs(app, true);
        let inactive_obs = capture_only_obs(app, false);

        // 開始確定（0ms -> 4 秒より前は未開始 -> 4000ms で開始、MTG-007・MTG-064）。
        prop_assert_eq!(tracker.observe(&active_obs, None, 0), None);
        prop_assert_eq!(tracker.observe(&active_obs, None, before_confirm_ms), None);
        prop_assert!(tracker.active().is_none());
        prop_assert_eq!(
            tracker.observe(&active_obs, None, SPEC_START_CONFIRM_MS),
            Some(MeetingEvent::started_capture_only(app))
        );
        if is_recording {
            tracker.set_recording_app(Some(app));
        }

        // 1. 同じアプリに録音セッション以外の根拠が加わったら、通常会議へ昇格し猶予が 20 秒に戻る。
        let mut upgraded_tracker = tracker.clone();
        if upgrade_same_app {
            let mut both = confirmed_obs(app, 6_000);
            both.capture = active_obs.capture.clone();
            prop_assert_eq!(
                upgraded_tracker.observe(&both, None, 6_000),
                Some(MeetingEvent::CaptureOnlyCleared(app))
            );
            prop_assert_eq!(upgraded_tracker.active_end_grace_ms(), SPEC_DEFAULT_END_GRACE_MS);
            prop_assert_eq!(
                upgraded_tracker.observe(&inactive_obs, None, 6_000 + mute_ms),
                if mute_ms >= SPEC_DEFAULT_END_GRACE_MS {
                    Some(MeetingEvent::Ended(app))
                } else {
                    None
                }
            );
        }

        // 2. 昇格しない場合: 録音中だけ 5 分猶予、未録音は 20 秒猶予。
        let expected_grace = if is_recording {
            SPEC_CAPTURE_ONLY_END_GRACE_MS
        } else {
            SPEC_DEFAULT_END_GRACE_MS
        };
        prop_assert_eq!(tracker.active_end_grace_ms(), expected_grace);
        let mut grace_tracker = tracker.clone();
        let end_ev = grace_tracker.observe(&inactive_obs, None, SPEC_START_CONFIRM_MS + mute_ms);
        if mute_ms >= expected_grace {
            prop_assert_eq!(end_ev, Some(MeetingEvent::Ended(app)));
        } else {
            prop_assert_eq!(end_ev, None);
            // 猶予内に Active へ戻れば続いたままになる。
            prop_assert_eq!(
                grace_tracker.observe(&active_obs, None, SPEC_START_CONFIRM_MS + mute_ms + 1_000),
                None
            );
            prop_assert_eq!(grace_tracker.active().map(|d| d.app), Some(app));
        }

        // 3. 別アプリの確定根拠が 4 秒続いた場合: 未録音なら切り替え、録音中なら切り替えない（MTG-010）。
        if other_app != app {
            let mut preempt_tracker = tracker;
            let mut combined_1 = confirmed_obs(other_app, 6_000);
            combined_1.capture = active_obs.capture.clone();
            let mut combined_before = confirmed_obs(other_app, 6_000 + before_confirm_ms);
            combined_before.capture = active_obs.capture.clone();
            let mut combined_2 = confirmed_obs(other_app, 6_000 + SPEC_START_CONFIRM_MS);
            combined_2.capture = active_obs.capture.clone();
            let mut combined_3 = confirmed_obs(other_app, 6_000 + SPEC_START_CONFIRM_MS + 2_000);
            combined_3.capture = active_obs.capture.clone();

            prop_assert_eq!(preempt_tracker.observe(&combined_1, None, 6_000), None);
            prop_assert_eq!(
                preempt_tracker.observe(&combined_before, None, 6_000 + before_confirm_ms),
                None
            );
            let ev_at_4s = preempt_tracker.observe(&combined_2, None, 6_000 + SPEC_START_CONFIRM_MS);
            if is_recording {
                prop_assert_eq!(ev_at_4s, None, "録音中の capture_only 会議を別アプリへ切り替えてはならない");
                prop_assert_eq!(preempt_tracker.active().map(|d| d.app), Some(app));
            } else {
                prop_assert_eq!(ev_at_4s, Some(MeetingEvent::Ended(app)));
                prop_assert_eq!(
                    preempt_tracker.observe(&combined_3, None, 6_000 + SPEC_START_CONFIRM_MS + 2_000),
                    Some(MeetingEvent::started(other_app))
                );
            }
        }
    }
}

/// 録音のセッションは Active のものだけで会議と判定する。
/// 読み残した回は直前に読み切れた結果を 60 秒使い、60 秒を過ぎたら使わない。
// [LOG-040]
#[test]
fn only_active_sessions_start_and_an_incomplete_read_holds_for_sixty_seconds() {
    let app = MeetingApp::Discord;
    let mut inactive = MeetingTracker::default();
    let inactive_obs = capture_only_obs(app, false);
    assert_eq!(inactive.observe(&inactive_obs, None, 0), None);
    assert_eq!(
        inactive.observe(&inactive_obs, None, SPEC_START_CONFIRM_MS),
        None
    );
    assert!(inactive.active().is_none());

    let mut tracker = MeetingTracker::default();
    let active_obs = capture_only_obs(app, true);
    assert_eq!(tracker.observe(&active_obs, None, 0), None);
    assert_eq!(
        tracker.observe(&active_obs, None, SPEC_START_CONFIRM_MS),
        Some(MeetingEvent::started_capture_only(app))
    );

    let incomplete = Observation {
        capture: Some(CaptureSignal {
            opened: true,
            complete: false,
            sessions: Vec::new(),
        }),
        ..Observation::default()
    };
    let held_until = SPEC_START_CONFIRM_MS + SPEC_CAPTURE_HOLD_MS;
    assert_eq!(tracker.observe(&incomplete, None, held_until), None);
    assert_eq!(tracker.phase(), Phase::Active(app));
    assert_eq!(tracker.observe(&incomplete, None, held_until + 1), None);
    assert_eq!(tracker.phase(), Phase::Fading(app));
}

// =============================================================================
// 4. 録音セッションの 60 秒保持・期限切れ・サンプル集約の順序非依存性
// =============================================================================

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0104))]

    // [MTG-007][MTG-008][MTG-143][MTG-144][MTG-145][MTG-146][MTG-147][LOG-037][LOG-040]
    // 仕様: docs/spec/mtg.md MTG-007・MTG-008・MTG-143〜MTG-147、docs/spec/log.md LOG-037・LOG-040（失敗・読み残しの 60 秒保持と期限切れ、サンプル集約）
    #[test]
    fn capture_signal_hold_expiry_and_sample_aggregation(
        app in arb_desktop_only_app(),
        is_recording in any::<bool>(),
        fail_ticks_before_first in 1usize..5,
        hold_offset_ms in 1i64..=SPEC_CAPTURE_HOLD_MS,
        extra_after_expiry_ms in 1i64..=10_000,
        samples in proptest::collection::vec(
            (arb_capture_name(), proptest::option::of(0u32..5), -1i32..4),
            0..25,
        ),
    ) {
        // 1. 初めて読み切る前の失敗では候補を作らない。
        let mut tracker = MeetingTracker::default();
        // MTG-007・MTG-008・MTG-143: 開始確定・保持・終了猶予の各定数が仕様値と一致する。
        prop_assert_eq!(tracker.start_confirm_ms, SPEC_START_CONFIRM_MS);
        prop_assert_eq!(CAPTURE_HOLD_MS, SPEC_CAPTURE_HOLD_MS);
        prop_assert_eq!(DEFAULT_END_GRACE_MS, SPEC_DEFAULT_END_GRACE_MS);
        prop_assert_eq!(CAPTURE_ONLY_END_GRACE_MS, SPEC_CAPTURE_ONLY_END_GRACE_MS);

        let failed_obs = Observation {
            capture: Some(CaptureSignal::failed()),
            ..Observation::default()
        };
        let mut now_ms = 0i64;
        for _ in 0..fail_ticks_before_first {
            prop_assert_eq!(tracker.observe(&failed_obs, None, now_ms), None);
            prop_assert!(tracker.active().is_none());
            now_ms += 2_000;
        }

        // 2. 読み切りで開始を確定させたあと、60 秒以内の失敗では終了せず、60 秒超過後は期限切れで終了する。
        let active_obs = capture_only_obs(app, true);
        prop_assert_eq!(tracker.observe(&active_obs, None, now_ms), None);
        prop_assert_eq!(
            tracker.observe(&active_obs, None, now_ms + SPEC_START_CONFIRM_MS - 1),
            None
        );
        now_ms += SPEC_START_CONFIRM_MS;
        prop_assert_eq!(
            tracker.observe(&active_obs, None, now_ms),
            Some(MeetingEvent::started_capture_only(app))
        );
        if is_recording {
            tracker.set_recording_app(Some(app));
        }
        let last_complete_at = now_ms;

        // 60 秒以内の失敗・読み残し（空一覧）は直前の読み切りを保持する。
        let within_hold = last_complete_at + hold_offset_ms;
        prop_assert_eq!(tracker.observe(&failed_obs, None, within_hold), None);
        prop_assert!(
            matches!(tracker.phase(), Phase::Active(a) if a == app),
            "60 秒以内の失敗で Fading/終了になってはならない: {:?}",
            tracker.phase()
        );

        // 60 秒超過後の失敗では古い一覧を使わず、猶予後に必ず終了する（止まらなくなる不具合を防ぐ）。
        let expired_at = last_complete_at + SPEC_CAPTURE_HOLD_MS + extra_after_expiry_ms;
        let grace = if is_recording {
            SPEC_CAPTURE_ONLY_END_GRACE_MS
        } else {
            SPEC_DEFAULT_END_GRACE_MS
        };
        let ev_at_expiry = tracker.observe(&failed_obs, None, expired_at);
        if expired_at - within_hold >= grace {
            prop_assert_eq!(ev_at_expiry, Some(MeetingEvent::Ended(app)));
        } else {
            prop_assert_eq!(ev_at_expiry, None);
            prop_assert_eq!(tracker.phase(), Phase::Fading(app));
            prop_assert_eq!(
                tracker.observe(&failed_obs, None, within_hold + grace),
                Some(MeetingEvent::Ended(app))
            );
        }

        // 3. 読み残しに今回 Active と読めた名前があれば、60 秒超過後でも開始・継続に使える。
        let mut partial_tracker = MeetingTracker::default();
        let partial_active = Observation {
            capture: Some(CaptureSignal {
                opened: true,
                complete: false,
                sessions: active_obs.capture.as_ref().unwrap().sessions.clone(),
            }),
            ..Observation::default()
        };
        prop_assert_eq!(partial_tracker.observe(&partial_active, None, 0), None);
        prop_assert_eq!(
            partial_tracker.observe(&partial_active, None, SPEC_START_CONFIRM_MS),
            Some(MeetingEvent::started_capture_only(app))
        );
        prop_assert_eq!(
            partial_tracker.observe(&partial_active, None, SPEC_START_CONFIRM_MS + SPEC_CAPTURE_HOLD_MS + 30_000),
            None
        );
        prop_assert_eq!(partial_tracker.phase(), Phase::Active(app));

        // 4. CaptureSignal::from_samples と capture_report の集約不変条件（順序非依存・active 優先・8 組上限）。
        let raw_samples: Vec<CaptureSample> = samples
            .into_iter()
            .map(|(process, pid, state)| CaptureSample { process, pid, state })
            .collect();
        let mut reversed = raw_samples.clone();
        reversed.reverse();

        let sig_fwd = CaptureSignal::from_samples(&raw_samples, false);
        let sig_rev = CaptureSignal::from_samples(&reversed, false);
        prop_assert_eq!(&sig_fwd, &sig_rev, "サンプルの並び順で CaptureSignal が変わってはならない");

        let rep_fwd = capture_report(&raw_samples, false, false);
        let rep_rev = capture_report(&reversed, false, false);
        prop_assert_eq!(&rep_fwd, &rep_rev);
        prop_assert!(rep_fwd.sessions.len() <= 8, "ログの録音セッション組は 8 件まで");
        // active は常に非 active より前に並ぶ。
        let mut seen_non_active = false;
        for row in &rep_fwd.sessions {
            if row.state == "active" {
                prop_assert!(!seen_non_active, "active が非 active より後ろに出た: {:?}", rep_fwd.sessions);
            } else {
                seen_non_active = true;
            }
        }
        // slack_exe_capture_active の整合: opened かつ slack.exe が active のときだけ真。
        let has_active_slack = raw_samples.iter().any(|s| {
            s.state == 1
                && s.pid.is_some_and(|pid| pid != 0)
                && s.process.eq_ignore_ascii_case("slack.exe")
        });
        prop_assert_eq!(slack_exe_capture_active(Some(&sig_fwd)), has_active_slack);
    }
}

// =============================================================================
// 5. Slack ログの参加・退出・huddleState・ローテーション・再起動・フォールバック
// =============================================================================

#[derive(Debug, Clone, Copy)]
enum SlackStartTiming {
    /// 参加の行より 60 秒前に起動（通常の参加中シナリオ）。
    BeforeJoin,
    /// 直近の huddleState の行と同じ時刻に起動（MTG-215「起動時刻以前」の境界）。
    AtLastHuddleState,
    /// 参加の行より後に起動（Slack 再起動後の古い参加行）。
    AfterJoin,
    /// 起動中の slack.exe なし。
    NotRunning,
}

#[derive(Debug, Clone)]
enum SlackLogAction {
    Join,
    Leave,
    HuddleState(&'static str),
    Noise,
    Rotate {
        /// ファイルが無い間の調査の回数（0〜3）。
        missing_polls: usize,
        /// 2 回目と 3 回目の調査の、1 回目からの経過時間（20 秒未満）。
        later_ms: [i64; 2],
    },
    Poll {
        dt_ms: i64,
        slack_capture_active: bool,
        slack_start_timing: SlackStartTiming,
    },
}

fn arb_slack_start_timing() -> impl Strategy<Value = SlackStartTiming> {
    prop_oneof![
        5 => Just(SlackStartTiming::BeforeJoin),
        1 => Just(SlackStartTiming::AtLastHuddleState),
        1 => Just(SlackStartTiming::AfterJoin),
        1 => Just(SlackStartTiming::NotRunning),
    ]
}

fn arb_slack_poll(
    timing: impl Strategy<Value = SlackStartTiming>,
) -> impl Strategy<Value = SlackLogAction> {
    (
        prop_oneof![Just(2_000i64), Just(5_000i64), Just(15_000i64)],
        any::<bool>(),
        timing,
    )
        .prop_map(
            |(dt_ms, slack_capture_active, slack_start_timing)| SlackLogAction::Poll {
                dt_ms,
                slack_capture_active,
                slack_start_timing,
            },
        )
}

fn arb_slack_rotate() -> impl Strategy<Value = SlackLogAction> {
    let later = || prop_oneof![4 => 0i64..20_000, 1 => Just(19_999i64)];
    (0usize..=3, [later(), later()]).prop_map(|(missing_polls, mut later_ms)| {
        later_ms.sort_unstable();
        SlackLogAction::Rotate {
            missing_polls,
            later_ms,
        }
    })
}

fn arb_slack_action() -> impl Strategy<Value = SlackLogAction> {
    prop_oneof![
        3 => Just(SlackLogAction::Join),
        3 => Just(SlackLogAction::Leave),
        3 => prop_oneof![
            Just("STARTED"),
            Just("NOT_STARTED"),
            Just("ENDED"),
            Just("PENDING"),
            Just("ENDING"),
            Just("SURVEY"),
        ]
        .prop_map(SlackLogAction::HuddleState),
        1 => Just(SlackLogAction::Noise),
        2 => arb_slack_rotate(),
        4 => arb_slack_poll(arb_slack_start_timing()),
    ]
}

fn arb_slack_actions() -> impl Strategy<Value = Vec<SlackLogAction>> {
    // 参加・STARTED・Poll の塊を混ぜ、参加中・退出・ローテーションを広く検証する。
    let chunk = prop_oneof![
        8 => arb_slack_action().prop_map(|a| vec![a]),
        2 => arb_slack_poll(Just(SlackStartTiming::BeforeJoin)).prop_map(|poll| {
            vec![
                SlackLogAction::Join,
                SlackLogAction::HuddleState("STARTED"),
                poll,
            ]
        }),
        1 => arb_slack_poll(Just(SlackStartTiming::BeforeJoin)).prop_map(|poll| {
            vec![
                SlackLogAction::HuddleState("STARTED"),
                SlackLogAction::Join,
                poll,
            ]
        }),
        1 => (arb_slack_poll(Just(SlackStartTiming::BeforeJoin)), arb_slack_rotate()).prop_map(|(poll, rotate)| {
            vec![
                SlackLogAction::Join,
                SlackLogAction::HuddleState("STARTED"),
                rotate,
                poll,
            ]
        }),
        // 参加中を読んだ後に、ログが回る場合。
        1 => (arb_slack_poll(Just(SlackStartTiming::BeforeJoin)), arb_slack_rotate()).prop_map(|(poll, rotate)| {
            vec![
                SlackLogAction::Join,
                SlackLogAction::HuddleState("STARTED"),
                poll.clone(),
                rotate,
                poll,
            ]
        }),
        2 => arb_slack_poll(Just(SlackStartTiming::BeforeJoin)).prop_map(|poll| {
            vec![
                SlackLogAction::Join,
                SlackLogAction::HuddleState("STARTED"),
                SlackLogAction::Leave,
                poll,
            ]
        }),
        // 参加中が開始の確定まで続いた後に、録音セッションが Active のまま退出する場合。
        2 => Just({
            let poll = |dt_ms| SlackLogAction::Poll {
                dt_ms,
                slack_capture_active: true,
                slack_start_timing: SlackStartTiming::BeforeJoin,
            };
            vec![
                SlackLogAction::Join,
                poll(2_000),
                poll(5_000),
                SlackLogAction::Leave,
                poll(2_000),
            ]
        }),
    ];
    proptest::collection::vec(chunk, 1..14)
        .prop_map(|chunks| chunks.into_iter().flatten().collect())
}

/// MTG-220・MTG-224 の退出の行の扱いを決めるための、テスト側の参加中の履歴。
struct SpecParticipation {
    /// 参加中が続き始めた調査の時刻。
    since_ms: Option<i64>,
    /// 参加中が開始の確定（4 秒。MTG-007）まで続いた。
    confirmed: bool,
    /// 退出の行の後も、参加の行の候補を残している。
    retained: bool,
    /// 前の調査の後に、まだ読まれていない退出の行がある。
    unread_leave: bool,
    /// 前の調査で `huddleState` が未取得だった。
    state_was_unknown: bool,
}

impl SpecParticipation {
    fn new() -> Self {
        Self {
            since_ms: None,
            confirmed: false,
            retained: false,
            unread_leave: false,
            state_was_unknown: true,
        }
    }

    /// 参加の行と `STARTED` 以外の状態の行の後は、退出の行の後に候補を残さない。
    fn end_retention(&mut self) {
        self.retained = false;
        self.unread_leave = false;
    }

    /// ログを読んだ調査。MTG-224: `huddleState` が未取得で、参加中が 4 秒続いていた場合に限り、
    /// 退出の行の後も、録音セッションが Active の間は候補を残す。
    /// 状態を取得できた場合、録音セッションが Active でない場合、Slack が終了した場合は残さない。
    fn read(&mut self, state_unknown: bool, capture_active: bool, running: bool) {
        if std::mem::take(&mut self.unread_leave) {
            self.retained = self.confirmed && self.state_was_unknown;
        }
        self.retained &= state_unknown && capture_active && running;
        self.state_was_unknown = state_unknown;
    }

    /// 調査の結果の参加中かどうかを、続いた時間に反映する。
    fn observe(&mut self, now_ms: i64, in_huddle: bool) {
        if in_huddle {
            let since = *self.since_ms.get_or_insert(now_ms);
            self.confirmed |= now_ms - since >= SPEC_START_CONFIRM_MS;
        } else {
            self.since_ms = None;
            self.confirmed = false;
        }
    }
}

/// MTG-214〜MTG-222: 参加中かどうか。参加の行より前から slack.exe が動いていない場合は参加中にしない。
/// 参加の行は `huddleState` が `STARTED`、未取得なら録音セッションが Active の場合、
/// 退出の行は両方がそろう場合に参加中とする。
fn spec_in_huddle(
    room: Option<SlackLineKind>,
    state: Option<&str>,
    running: bool,
    capture_active: bool,
) -> bool {
    running
        && match room {
            Some(SlackLineKind::Join) => state.map_or(capture_active, |s| s == "STARTED"),
            Some(SlackLineKind::Leave) => state == Some("STARTED") && capture_active,
            _ => false,
        }
}

fn roaming_slack_log_dir(app_data: &Path) -> PathBuf {
    app_data.join("Slack").join("logs").join("default")
}

fn regular_slack_processes(started_ms: Option<i64>) -> Vec<SlackProcess> {
    started_ms
        .map(|started| {
            SlackProcess::from_image_path(Some(r"C:\Program Files\Slack\slack.exe"), Some(started))
        })
        .into_iter()
        .collect()
}

proptest! {
    #![proptest_config(prop_config(SLACK_IO_CASES, 0x4B49_524F_0105))]

    // [MTG-214][MTG-215][MTG-217][MTG-218][MTG-219][MTG-220][MTG-222][MTG-224][MTG-228][MTG-239][MTG-053][MTG-095][MTG-096][MTG-117][MTG-120]
    // 仕様: docs/spec/mtg.md MTG-214〜MTG-228・MTG-239・MTG-095・MTG-096・MTG-117・MTG-120・MTG-053（Slack ログの判定・ローテーション再起動・マイク切替・機密除去）
    #[test]
    fn slack_watcher_huddle_rotation_fallback_and_privacy(
        actions in arb_slack_actions(),
        fallback_mic_hold_ms in prop_oneof![
            10_000i64..SPEC_MIC_FALLBACK_MS,
            SPEC_MIC_FALLBACK_MS..=(SPEC_MIC_FALLBACK_MS + 30_000),
        ],
    ) {
        // MTG-117: マイク判定へ切り替える継続時間（60 秒）が仕様値と一致することを確かめる。
        prop_assert_eq!(MIC_FALLBACK_MS, SPEC_MIC_FALLBACK_MS);

        let dir = tempfile::tempdir().expect("一時ディレクトリ作成");
        let local = dir.path().join("local");
        let roaming = dir.path().join("roaming");
        let log_dir = roaming_slack_log_dir(&roaming);
        fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("webapp-console.log");
        let rotated_path = log_dir.join("webapp-console1.log");
        fs::write(&log_path, "").expect("空ログ作成");

        // 別の場所のログも用意し、通常版のログのほうを新しく保つ。
        let other_log = local.join("Packages").join("91750D7E.Slack_abcd012345678")
            .join("LocalCache/Roaming/Slack/logs/default/webapp-console.log");
        fs::create_dir_all(other_log.parent().unwrap()).unwrap();
        fs::File::create(other_log).unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(10)).unwrap();
        const OTHER_EXE: &str = r"D:\WindowsApps\91750D7E.Slack_5.0.0.0_x64__abcd012345678\app\Slack.exe";
        let mut other_started_ms = BASE_UNIX_MS - 120_000;
        let both_installs = |started, other_started| {
            let mut processes = regular_slack_processes(started);
            processes.push(SlackProcess::from_image_path(Some(OTHER_EXE), Some(other_started)));
            processes
        };

        let mut watcher = SlackWatcher::with_roots(&local, &roaming);
        let mut now_ms = BASE_UNIX_MS;
        // 起動直後の初期キャッチアップを済ませた状態から、稼働中の追記・ローテーションを流す。
        let initial = watcher.poll_with_processes(
            now_ms, false, &both_installs(Some(BASE_UNIX_MS - 60_000), other_started_ms), false,
        );
        // 直近の調査の、slack.exe の起動時刻・録音セッションの状態・結果。
        let mut held = (Some(BASE_UNIX_MS - 60_000), false, initial.view);
        let mut participation = SpecParticipation::new();
        let mut held_in_huddle = false;
        let mut last_join_ms: Option<i64> = None;
        let mut last_room: Option<SlackLineKind> = None;
        let mut last_huddle_state: Option<(&'static str, i64)> = None;
        let mut rotations = 0usize;
        let mut last_poll_started: Option<i64> = None;
        let mut last_poll_capture = false;

        const SYNTH_TEAM_ID: &str = "T0SYNTHETIC99";
        const SYNTH_CHANNEL_ID: &str = "C0SYNTHETIC88";
        const SYNTH_SECRET_TEXT: &str = "synthetic-private-log-payload";

        let append_line = |path: &std::path::Path, line: &str| {
            let mut f = OpenOptions::new().create(true).append(true).open(path).unwrap();
            writeln!(f, "{line}").unwrap();
        };

        for action in &actions {
            match *action {
                SlackLogAction::Join => {
                    now_ms += 1_000;
                    let stamp = format_slack_stamp(now_ms);
                    append_line(
                        &log_path,
                        &format!("{stamp} info: [HUDDLES] ({SYNTH_TEAM_ID}) sh_room_join, channelId: {SYNTH_CHANNEL_ID}, participants: 2"),
                    );
                    last_join_ms = Some(now_ms);
                    last_room = Some(SlackLineKind::Join);
                    participation.end_retention();
                }
                SlackLogAction::Leave => {
                    now_ms += 1_000;
                    let stamp = format_slack_stamp(now_ms);
                    append_line(
                        &log_path,
                        &format!("{stamp} info: [HUDDLES] ({SYNTH_TEAM_ID}) sh_room_leave, channelId: {SYNTH_CHANNEL_ID}, participants: 0"),
                    );
                    last_room = Some(SlackLineKind::Leave);
                    participation.unread_leave = true;
                }
                SlackLogAction::HuddleState(state) => {
                    now_ms += 1_000;
                    let stamp = format_slack_stamp(now_ms);
                    append_line(
                        &log_path,
                        &format!("{stamp} info: [HUDDLES] updateActiveHuddleReference huddleState {state}, substate {SYNTH_SECRET_TEXT}"),
                    );
                    last_huddle_state = Some((state, now_ms));
                    if state != "STARTED" {
                        participation.end_retention();
                    }
                }
                SlackLogAction::Noise => {
                    now_ms += 500;
                    let stamp = format_slack_stamp(now_ms);
                    append_line(&log_path, &format!("{stamp} info: [OTHER] {SYNTH_SECRET_TEXT} {SYNTH_TEAM_ID}"));
                }
                SlackLogAction::Rotate { missing_polls, later_ms } => {
                    if rotations == 0 {
                        let _ = fs::remove_file(&rotated_path);
                        fs::rename(&log_path, &rotated_path).unwrap();
                        // MTG-095: ファイルが無い間が 20 秒未満なら、直前の参加状態を保ち、
                        // マイクの使用での判定へ切り替えない。
                        let first_missing_ms = now_ms + SPEC_POLL_MS;
                        let elapsed_ms = [0, later_ms[0], later_ms[1]];
                        for elapsed in elapsed_ms.into_iter().take(missing_polls) {
                            now_ms = first_missing_ms + elapsed;
                            let (started_ms, capture_active, ref view) = held;
                            let update = watcher.poll_with_processes(
                                now_ms, false, &both_installs(started_ms, other_started_ms), capture_active,
                            );
                            prop_assert_eq!(&update.view, view);
                            prop_assert_eq!(update.switched_to_microphone, None);
                            participation.observe(now_ms, held_in_huddle);
                        }
                        fs::write(&log_path, "").unwrap();
                        rotations += 1;
                    }
                }
                SlackLogAction::Poll {
                    dt_ms,
                    slack_capture_active,
                    slack_start_timing,
                } => {
                    now_ms += dt_ms;
                    let started_ms = match slack_start_timing {
                        SlackStartTiming::BeforeJoin => match last_join_ms {
                            Some(join_ms) => Some(join_ms - 60_000),
                            None => Some(BASE_UNIX_MS - 60_000),
                        },
                        SlackStartTiming::AtLastHuddleState => match last_huddle_state {
                            Some((_, state_at)) => Some(state_at),
                            None => match last_join_ms {
                                Some(join_ms) => Some(join_ms - 60_000),
                                None => Some(BASE_UNIX_MS - 60_000),
                            },
                        },
                        SlackStartTiming::AfterJoin => match last_join_ms {
                            Some(join_ms) => Some(join_ms + 1_000),
                            None => Some(now_ms),
                        },
                        SlackStartTiming::NotRunning => None,
                    };
                    last_poll_started = started_ms;
                    last_poll_capture = slack_capture_active;

                    let update = watcher.poll_with_processes(
                        now_ms, false, &both_installs(started_ms, other_started_ms), slack_capture_active,
                    );
                    let view = &update.view;

                    // MTG-239: 別の場所の Slack だけが再起動しても判定は同じ。
                    other_started_ms = now_ms;
                    let other_restarted = watcher.poll_with_processes(
                        now_ms, false, &both_installs(started_ms, other_started_ms), slack_capture_active,
                    );
                    prop_assert_eq!(&other_restarted.view, view);
                    held = (started_ms, slack_capture_active, view.clone());

                    // MTG-053: チーム ID・チャンネル ID・本文は SlackView に残らない。
                    let debug_text = format!("{view:?}");
                    prop_assert!(!debug_text.contains(SYNTH_TEAM_ID), "{debug_text}");
                    prop_assert!(!debug_text.contains(SYNTH_CHANNEL_ID), "{debug_text}");
                    prop_assert!(!debug_text.contains(SYNTH_SECRET_TEXT), "{debug_text}");

                    // MTG-215: huddleState の時刻が起動時刻以前（同時刻を含む）なら未取得とする。
                    let effective_huddle_state = match (last_huddle_state, started_ms) {
                        (Some((state, state_at)), Some(started)) if started < state_at => {
                            Some(state)
                        }
                        _ => None,
                    };
                    prop_assert_eq!(view.huddle_state.as_deref(), effective_huddle_state);

                    // MTG-214: 参加の行が無い、または参加より前から動く slack.exe が無ければ参加中にしない。
                    let running_before = last_join_ms
                        .is_some_and(|join_ms| started_ms.is_some_and(|s| s < join_ms));
                    participation.read(
                        effective_huddle_state.is_none(),
                        slack_capture_active,
                        running_before,
                    );
                    // MTG-224: 退出の行の後も候補を残す間は、参加の行と同じに判定する。
                    let shown_room = if participation.retained {
                        Some(SlackLineKind::Join)
                    } else {
                        last_room
                    };
                    let expected = spec_in_huddle(
                        shown_room,
                        effective_huddle_state,
                        running_before,
                        slack_capture_active,
                    );
                    participation.observe(now_ms, expected);
                    held_in_huddle = expected;
                    if last_join_ms.is_none() || !running_before {
                        prop_assert!(!view.in_huddle_with_capture(true));
                        prop_assert!(!view.in_huddle_with_capture(false));
                    } else {
                        prop_assert_eq!(view.in_huddle_with_capture(slack_capture_active), expected);
                        if shown_room == Some(SlackLineKind::Join) {
                            // Slack の信号だけを 4 秒間観測し、会議の開始も確かめる。
                            let mut tracker = MeetingTracker::default();
                            let mut obs = Observation {
                                slack: Some(view.clone()),
                                capture: Some(CaptureSignal {
                                    opened: true,
                                    complete: true,
                                    sessions: vec![CaptureSnap {
                                        name: "slack.exe".into(),
                                        state: if slack_capture_active { "active" } else { "inactive" }.into(),
                                    }],
                                }),
                                ..Observation::default()
                            };
                            for elapsed in [0, SPEC_POLL_MS, SPEC_START_CONFIRM_MS] {
                                obs.at_ms = now_ms + elapsed;
                                let event = tracker.observe(&obs, None, obs.at_ms);
                                let starts = expected && elapsed == SPEC_START_CONFIRM_MS;
                                prop_assert_eq!(event, starts.then(|| MeetingEvent::started(MeetingApp::SlackHuddle)));
                            }
                        }
                    }
                }
            }
        }

        // 最終状態を同期してから、再起動（新しい SlackWatcher）した場合と比べる（MTG-228・MTG-096）。
        let processes = both_installs(last_poll_started, other_started_ms);
        let final_update = watcher.poll_with_processes(now_ms, false, &processes, last_poll_capture);
        let mut restarted = SlackWatcher::with_roots(local, roaming);
        let restarted_update =
            restarted.poll_with_processes(now_ms, false, &processes, last_poll_capture);
        let final_state = match (last_huddle_state, last_poll_started) {
            (Some((state, state_at)), Some(started)) if started < state_at => Some(state),
            _ => None,
        };
        let running_before = last_join_ms
            .is_some_and(|join_ms| last_poll_started.is_some_and(|s| s < join_ms));
        participation.read(final_state.is_none(), last_poll_capture, running_before);
        // MTG-228: 起動し直した場合は、最後の行が退出なら候補を残さない。
        let expected_restarted =
            spec_in_huddle(last_room, final_state, running_before, last_poll_capture);
        // MTG-224: 読み続けた場合は、退出の行の後も候補を残すことがある。
        let expected_live = participation.retained || expected_restarted;
        prop_assert_eq!(
            final_update.view.in_huddle_with_capture(last_poll_capture),
            expected_live,
            "継続読み取りのハドル判定が仕様と食い違った: live={:?}",
            final_update.view
        );
        prop_assert_eq!(
            restarted_update.view.in_huddle_with_capture(last_poll_capture),
            expected_restarted,
            "再起動後のハドル判定が仕様と食い違った: restarted={:?}, live={:?}",
            restarted_update.view,
            final_update.view
        );
        prop_assert_eq!(
            &restarted_update.view.huddle_state,
            &final_update.view.huddle_state,
            "再起動後の huddleState が継続読み取りと食い違った: restarted={:?}, live={:?}",
            restarted_update.view,
            final_update.view
        );

        // MTG-117・MTG-120: 非参加中に 60 秒続けてマイクを使うとマイク判定へ切り替わり、次の参加行でログ判定へ戻る。
        let fb_dir = tempfile::tempdir().expect("フォールバック用一時ディレクトリ");
        let fb_roaming = fb_dir.path().join("roaming");
        let fb_log_dir = roaming_slack_log_dir(&fb_roaming);
        fs::create_dir_all(&fb_log_dir).unwrap();
        let fb_log = fb_log_dir.join("webapp-console.log");
        fs::write(&fb_log, "").unwrap();
        let mut fb_watcher = SlackWatcher::with_roots(fb_dir.path().join("local"), fb_roaming);
        let t0 = BASE_UNIX_MS;
        let processes = regular_slack_processes(Some(t0 - 60_000));
        let u0 = fb_watcher.poll_with_processes(t0, true, &processes, false);
        prop_assert_eq!(u0.view.mode, SlackMode::Log);
        let u1 = fb_watcher.poll_with_processes(t0 + fallback_mic_hold_ms, true, &processes, false);
        if fallback_mic_hold_ms >= SPEC_MIC_FALLBACK_MS {
            prop_assert_eq!(u1.view.mode, SlackMode::Microphone);
            prop_assert_eq!(u1.switched_to_microphone, Some(SlackFallbackReason::MicWhileIdle));
            // 次の参加行でログ判定に戻る。
            let t_join = t0 + fallback_mic_hold_ms + 2_000;
            append_line(
                &fb_log,
                &format!("{} info: [HUDDLES] ({SYNTH_TEAM_ID}) sh_room_join, channelId: {SYNTH_CHANNEL_ID}", format_slack_stamp(t_join)),
            );
            let u2 = fb_watcher.poll_with_processes(t_join + 1_000, true, &processes, true);
            prop_assert_eq!(u2.view.mode, SlackMode::Log);
            prop_assert!(u2.returned_to_log);
        } else {
            prop_assert_eq!(u1.view.mode, SlackMode::Log);
            prop_assert_eq!(u1.switched_to_microphone, None);
        }
    }
}

proptest! {
    #![proptest_config(prop_config(SLACK_IO_CASES, 0x4B49_524F_0108))]

    // [MTG-052][MTG-094][MTG-095][MTG-096][MTG-105][MTG-111]
    #[test]
    fn slack_rotation_preserves_unread_lines_until_missing_timeout(
        gap_ms in prop_oneof![0i64..40_000, Just(19_999), Just(20_000)],
        leave_in_tail in any::<bool>(),
        rejoin in any::<bool>(),
    ) {
        prop_assert_eq!(MISSING_GRACE_MS, 20_000);
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("webapp-console.log");
        let previous = dir.path().join("webapp-console1.log");
        let start = BASE_UNIX_MS;
        let running = regular_slack_processes(Some(start - 60_000));
        let join = |at| format!("{} info: [HUDDLES] sh_room_join,\n", format_slack_stamp(at));
        let state = format!("{} info: [HUDDLES] huddleState STARTED,\n", format_slack_stamp(start));
        fs::write(&current, format!("{state}{}", join(start + 1_000))).unwrap();
        let mut watcher = SlackWatcher::override_dir(dir.path());
        let first = watcher.poll_with_processes(start + 2_000, false, &running, false);
        prop_assert!(first.view.in_huddle_with_capture(false));

        if leave_in_tail {
            let mut file = OpenOptions::new().append(true).open(&current).unwrap();
            writeln!(file, "{} info: [HUDDLES] sh_room_leave,", format_slack_stamp(start + 3_000)).unwrap();
        }
        fs::rename(&current, &previous).unwrap();
        let missing = start + 4_000;
        let held = watcher.poll_with_processes(missing, false, &running, false);
        prop_assert_eq!(&held.view, &first.view);
        let now = missing + gap_ms;
        let update = watcher.poll_with_processes(now, false, &running, false);
        if gap_ms < 20_000 {
            prop_assert_eq!(update.view, first.view);
            prop_assert_eq!(update.switched_to_microphone, None);

            // 前のファイルの未読の退出を処理してから、新しい参加を反映する。
            fs::write(&current, if rejoin { join(now) } else { String::new() }).unwrap();
            let resumed = watcher.poll_with_processes(now + SPEC_POLL_MS, false, &running, false);
            prop_assert_eq!(resumed.view.mode, SlackMode::Log);
            prop_assert_eq!(resumed.view.in_huddle_with_capture(false), rejoin || !leave_in_tail);
            let mut restarted = SlackWatcher::override_dir(dir.path());
            let restored = restarted.poll_with_processes(now + SPEC_POLL_MS, false, &running, false);
            prop_assert_eq!(restored.view, resumed.view);
        } else {
            prop_assert_eq!(update.switched_to_microphone, Some(SlackFallbackReason::NotFound));
            prop_assert_eq!(update.view.mode, SlackMode::Microphone);
            prop_assert_eq!(update.view.room, None);
            prop_assert_eq!(update.view.huddle_state, None);

            // 再検索で参加の行がないログに戻っても、以前の参加状態を引き継がない。
            fs::remove_file(&previous).unwrap();
            fs::write(&current, "info: ready").unwrap();
            let recovered = watcher.poll_with_processes(now + 60_000, false, &running, false);
            prop_assert!(recovered.returned_to_log);
            prop_assert_eq!(recovered.view.mode, SlackMode::Log);
            prop_assert!(!recovered.view.in_huddle_with_capture(true));
        }
    }
}

// =============================================================================
// 6. ブラウザ拡張機能の信号・75 秒鮮度・再起動復元・未接続通知の 1 回制限
// =============================================================================

#[derive(Debug, Clone)]
enum BrowserEventOp {
    Hello {
        version: &'static str,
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
    },
    TabLeft {
        tab_id: u64,
        host: String,
    },
    TabClosed {
        tab_id: u64,
        host: String,
    },
    Malformed,
}

fn arb_browser_event_op() -> impl Strategy<Value = BrowserEventOp> {
    // 現実のブラウザでは 1 タブ内のフレームは同一サイトに属するため、tab_id ごとにホストをそろえる。
    let tab_and_host = prop_oneof![
        Just((1u64, "meet.google.com".to_string())),
        Just((2u64, "teams.cloud.microsoft".to_string())),
        Just((3u64, "example-org.zoom.us".to_string())),
    ];
    prop_oneof![
        1 => prop_oneof![Just("0.4.3"), Just("0.5.11")].prop_map(|version| BrowserEventOp::Hello { version }),
        2 => (tab_and_host.clone(), 0u64..3).prop_map(|((tab_id, host), frame_id)| BrowserEventOp::PageStart { tab_id, frame_id, host }),
        4 => (tab_and_host.clone(), 0u64..3, 0u64..3).prop_map(|((tab_id, host), frame_id, mic_count)| BrowserEventOp::Mics { tab_id, frame_id, host, mic_count }),
        2 => tab_and_host.clone().prop_map(|(tab_id, host)| BrowserEventOp::TabLeft { tab_id, host }),
        2 => tab_and_host.prop_map(|(tab_id, host)| BrowserEventOp::TabClosed { tab_id, host }),
        1 => Just(BrowserEventOp::Malformed),
    ]
}

fn format_signal_line(
    received_at_ms: i64,
    exe: &str,
    pid: u32,
    started_at: &str,
    op: &BrowserEventOp,
) -> String {
    let received_at = format_rfc3339(received_at_ms);
    let message = match op {
        BrowserEventOp::Hello { version } => json!({ "kind": "hello", "version": version }),
        BrowserEventOp::PageStart {
            tab_id,
            frame_id,
            host,
        } => json!({
            "kind": "page-start",
            "tabId": tab_id,
            "frameId": frame_id,
            "host": host,
        }),
        BrowserEventOp::Mics {
            tab_id,
            frame_id,
            host,
            mic_count,
        } => json!({
            "kind": "mics",
            "tabId": tab_id,
            "frameId": frame_id,
            "host": host,
            "micCount": mic_count,
            "connectionCount": u64::from(*mic_count > 0),
        }),
        BrowserEventOp::TabLeft { tab_id, host } => json!({
            "kind": "tab-left",
            "tabId": tab_id,
            "host": host,
        }),
        BrowserEventOp::TabClosed { tab_id, host } => json!({
            "kind": "tab-closed",
            "tabId": tab_id,
            "host": host,
        }),
        BrowserEventOp::Malformed => return "{not-valid-json".to_string(),
    };
    json!({
        "receivedAt": received_at,
        "browser": {
            "exe": exe,
            "pid": pid,
            "startedAt": started_at,
        },
        "message": message,
    })
    .to_string()
}

/// MTG-046・MTG-193・MTG-194 の文から候補があるタブを決めるための、テスト側の通知の記録。
#[derive(Default)]
struct SpecBrowserTabs {
    /// (実行ファイル名, プロセス ID, 起動時刻, タブ番号) ごとの、サイトとフレームごとの最後の通知。
    tabs: BTreeMap<(String, u32, i64, u64), SpecTab>,
}

struct SpecTab {
    host: String,
    /// フレーム番号ごとの、マイクの数と通知を受け取った時刻。
    frames: BTreeMap<u64, (u64, i64)>,
}

/// 候補があるタブの、実行ファイル名・プロセス ID・起動時刻・タブ番号・サイト・マイクの数。
type TabRow = (String, u32, i64, u64, String, u64);

impl SpecBrowserTabs {
    fn apply(&mut self, at_ms: i64, exe: &str, pid: u32, started_ms: i64, op: &BrowserEventOp) {
        let key = |tab_id: u64| (exe.to_string(), pid, started_ms, tab_id);
        let new_tab = |host: &str| SpecTab {
            host: host.to_string(),
            frames: BTreeMap::new(),
        };
        match op {
            // MTG-177・MTG-193: ページが始まったフレームのマイクの数は 0。
            // 最上位のフレーム（番号 0）で始まり直したら、そのタブの候補を消す。
            BrowserEventOp::PageStart {
                tab_id,
                frame_id,
                host,
            } => {
                let tab = self
                    .tabs
                    .entry(key(*tab_id))
                    .or_insert_with(|| new_tab(host));
                if *frame_id == 0 {
                    tab.frames.clear();
                }
                tab.frames.insert(*frame_id, (0, at_ms));
            }
            BrowserEventOp::Mics {
                tab_id,
                frame_id,
                host,
                mic_count,
            } => {
                let tab = self
                    .tabs
                    .entry(key(*tab_id))
                    .or_insert_with(|| new_tab(host));
                tab.frames.insert(*frame_id, (*mic_count, at_ms));
            }
            // MTG-193: 対象のサイトから移ったタブと、閉じたタブの候補を消す。
            BrowserEventOp::TabLeft { tab_id, .. } | BrowserEventOp::TabClosed { tab_id, .. } => {
                self.tabs.remove(&key(*tab_id));
            }
            BrowserEventOp::Hello { .. } | BrowserEventOp::Malformed => {}
        }
    }

    /// MTG-046: 動いているプロセスのタブのうち、マイクの数の合計が 1 以上のもの。
    /// 通知が 75 秒届かないフレームのマイクの数は 0 とする。
    fn active(&self, at_ms: i64, running: &[RunningProcess]) -> Vec<TabRow> {
        self.tabs
            .iter()
            .filter(|((_, pid, started_ms, _), _)| {
                running
                    .iter()
                    .any(|p| p.pid == *pid && p.started_ms == *started_ms)
            })
            .filter_map(|((exe, pid, started_ms, tab_id), tab)| {
                let mic_count: u64 = tab
                    .frames
                    .values()
                    .filter(|(_, notified_at_ms)| at_ms - notified_at_ms <= SPEC_STALE_MS)
                    .map(|(mic_count, _)| mic_count)
                    .sum();
                (mic_count >= 1).then(|| {
                    (
                        exe.clone(),
                        *pid,
                        *started_ms,
                        *tab_id,
                        tab.host.clone(),
                        mic_count,
                    )
                })
            })
            .collect()
    }
}

fn tab_rows(view: &BrowserView, at_ms: i64) -> Vec<TabRow> {
    active_tabs(view, at_ms)
        .into_iter()
        .map(|t| (t.exe, t.pid, t.started_ms, t.tab_id, t.host, t.mic_count))
        .collect()
}

proptest! {
    #![proptest_config(prop_config(IO_CASES, 0x4B49_524F_0106))]

    // [MTG-046][MTG-047][MTG-193][MTG-194][MTG-199][MTG-201][MTG-202][MTG-203]
    // 仕様: docs/spec/mtg.md MTG-046・MTG-193・MTG-194・MTG-047・MTG-199・MTG-201・MTG-202・MTG-203（拡張機能の鮮度 75 秒・プロセス終了・起動復元・未接続通知 1 回制限）
    #[test]
    fn browser_signals_staleness_restart_and_notice_budget(
        ops in proptest::collection::vec(
            (
                prop_oneof![Just(2_000i64), Just(10_000i64), Just(40_000i64)],
                prop_oneof![Just(("zen.exe", 101u32, BROWSER_STARTED_AT_1)), Just(("brave.exe", 202u32, BROWSER_STARTED_AT_2))],
                arb_browser_event_op(),
            ),
            1..20,
        ),
        zen_alive_at_end in any::<bool>(),
        brave_alive_at_end in any::<bool>(),
        rotate_index in proptest::option::of(1usize..10),
        notice_allows in proptest::collection::vec(any::<bool>(), 1..8),
    ) {
        // MTG-194・MTG-199: ブラウザ拡張機能通知の有効期限（75 秒）が仕様値と一致することを確かめる。
        prop_assert_eq!(STALE_MS, SPEC_STALE_MS);

        let dir = tempfile::tempdir().expect("一時ディレクトリ作成");
        let file_path = dir.path().join("signals.jsonl");
        let rotated_path = dir.path().join("signals.1.jsonl");
        let mut live_watcher = BrowserSignalWatcher::with_dir(dir.path());
        let mut direct_signals = BrowserSignals::default();
        let mut spec_tabs = SpecBrowserTabs::default();

        let started_1_ms = kiroscribe_core::browser_signals::parse_time(BROWSER_STARTED_AT_1).unwrap();
        let started_2_ms = kiroscribe_core::browser_signals::parse_time(BROWSER_STARTED_AT_2).unwrap();
        let both_running = vec![
            RunningProcess {
                exe: "zen.exe".to_string(),
                pid: 101,
                started_ms: started_1_ms,
            },
            RunningProcess {
                exe: "brave.exe".to_string(),
                pid: 202,
                started_ms: started_2_ms,
            },
        ];

        let mut now_ms = BASE_UNIX_MS;
        for (idx, (dt, (exe, pid, started_at), op)) in ops.iter().enumerate() {
            if rotate_index == Some(idx) && file_path.is_file() {
                let _ = fs::remove_file(&rotated_path);
                fs::rename(&file_path, &rotated_path).unwrap();
                fs::write(&file_path, "").unwrap();
            }
            now_ms += *dt;
            let line = format_signal_line(now_ms, exe, *pid, started_at, op);
            {
                let mut f = OpenOptions::new().create(true).append(true).open(&file_path).unwrap();
                writeln!(f, "{line}").unwrap();
            }
            direct_signals.apply_line(&line, now_ms, &both_running, false);
            let view = live_watcher.poll(now_ms, &both_running);
            let direct_view = direct_signals.view(&[]);
            prop_assert_eq!(active_tabs(&view, now_ms), active_tabs(&direct_view, now_ms));
            let started_ms = kiroscribe_core::browser_signals::parse_time(started_at).unwrap();
            spec_tabs.apply(now_ms, exe, *pid, started_ms, op);
            prop_assert_eq!(tab_rows(&view, now_ms), spec_tabs.active(now_ms, &both_running));
        }

        // プロセス終了の反映と起動時復元（MTG-193・MTG-199）。
        let mut final_running = Vec::new();
        if zen_alive_at_end {
            final_running.push(both_running[0].clone());
        }
        if brave_alive_at_end {
            final_running.push(both_running[1].clone());
        }
        let live_final = live_watcher.poll(now_ms, &final_running);
        let mut restarted_watcher = BrowserSignalWatcher::with_dir(dir.path());
        let restarted_final = restarted_watcher.poll(now_ms, &final_running);

        // MTG-193: 終わったプロセスのタブは、候補から消える。
        let expected_final = spec_tabs.active(now_ms, &final_running);
        prop_assert_eq!(tab_rows(&live_final, now_ms), expected_final);

        // 起動復元は、直近 75 秒のアクティブタブと、時刻によらない hello 接続状態を復元する。
        prop_assert_eq!(
            active_tabs(&restarted_final, now_ms),
            active_tabs(&live_final, now_ms)
        );
        for (exe, _) in NOTICE_BROWSERS {
            prop_assert_eq!(
                extension_connected(&restarted_final, exe),
                extension_connected(&live_final, exe)
            );
        }

        // 終了したプロセスのタブはアクティブにならず、hello も接続済みに数えない。
        for tab in active_tabs(&live_final, now_ms) {
            prop_assert!(
                final_running
                    .iter()
                    .any(|p| p.pid == tab.pid && p.started_ms == tab.started_ms),
                "終了したプロセスのタブが残った: {tab:?}"
            );
            prop_assert!(tab.mic_count >= 1);
        }
        if !zen_alive_at_end {
            prop_assert!(!extension_connected(&live_final, "zen.exe"));
        }
        if !brave_alive_at_end {
            prop_assert!(!extension_connected(&live_final, "brave.exe"));
        }

        // 75 秒より長く通知が途絶えたら、すべてのアクティブタブが消える（MTG-194）。
        prop_assert!(active_tabs(&live_final, now_ms + SPEC_STALE_MS + 1).is_empty());

        // 拡張機能未接続の通知は 1 ブラウザ 1 回までで、不許可（allow=false）時は 1 回に数えない（MTG-203）。
        let mut notices = ExtensionNotices::default();
        let mut notified_exes = BTreeSet::new();
        let mic_browsers = ["zen.exe", "brave.exe", "chrome.exe"];
        for &allowed in &notice_allows {
            let notice = notices.next(&mic_browsers, &live_final, || allowed);
            if !allowed {
                prop_assert!(notice.is_none(), "不許可のときに通知を出してはならない");
            } else if let Some(n) = notice {
                prop_assert!(
                    !extension_connected(&live_final, n.exe),
                    "接続済みブラウザに未接続通知を出してはならない: {}",
                    n.exe
                );
                prop_assert!(
                    notified_exes.insert(n.exe),
                    "同じブラウザに 2 回通知を出してはならない: {}",
                    n.exe
                );
            }
        }
    }
}

// =============================================================================
// 7. 元の判定と記録の再生の一致、伏せ字と形式の検証（MTG-194・MTG-162〜MTG-171・MTG-174）
// =============================================================================

// MTG-167: 最上位のホストで判定できず、異なる通知元がマスクで同名になると、
// 記録からは製品がホストを一意に決められなかったことを復元できない。
fn has_masked_host_collision(tab: &BrowserBlueprint) -> bool {
    let top = tab.frames.iter().find(|f| f.frame_id == 0);
    if tab.ended || top.is_some_and(|f| is_target_host(&f.host)) {
        return false;
    }
    let mut hosts = std::collections::BTreeMap::new();
    for frame in &tab.frames {
        if frame.mic_count == 0 || frame.age_ms > SPEC_STALE_MS || !is_target_host(&frame.host) {
            continue;
        }
        let previous = hosts.insert(safe_host(&frame.host), &frame.host);
        if previous.is_some_and(|host| host != &frame.host) {
            return true;
        }
    }
    false
}

/// 同じ観測を繰り返す区間。観測、調査の遅れ、区間の途中の停止時間、通知の更新の有無、回数。
type RecordStep = (StepBlueprint, i64, Option<i64>, bool, usize);

struct RecordedRun {
    record: MeetingRecord,
    /// 記録に残った件数。
    recorded: usize,
    /// 実行中の判定の出来事。
    events: Vec<String>,
    /// 記録に渡した調査。
    polls: Vec<RecordedPoll>,
}

/// 記録と照合するための、実行中の調査 1 回分。
struct RecordedPoll {
    at: i64,
    /// 調べた様子（通知の時刻は 0）。
    signals: RecordedSignals,
    recording: Option<MeetingApp>,
    event: Option<String>,
}

/// 通知の時刻を除いて様子を比べるために、時刻を 0 にする。
fn without_notification_times(mut signals: RecordedSignals) -> RecordedSignals {
    let frames = signals
        .browser
        .iter_mut()
        .flat_map(|view| &mut view.processes)
        .flat_map(|process| &mut process.tabs)
        .flat_map(|tab| &mut tab.frames);
    for frame in frames {
        frame.notified_at_ms = 0;
    }
    signals
}

/// MTG-058・MTG-151・MTG-152: 記録が、実行中に調べた様子を表すことを確かめる。
///
/// - 各行の時刻は、調査した時刻である。
/// - 各調査の時刻で有効な行（その時刻以前の最後の行）は、その調査の様子（通知の時刻を除く）と
///   `recording` を持つ。
/// - 確定した出来事は、その調査の時刻の行にある。
///
/// 記録が上限の件数に達した場合は古い行が消えるため、先頭の行より前の調査は確かめない。
fn check_record_follows_polls(
    record: &MeetingRecord,
    polls: &[RecordedPoll],
) -> Result<(), TestCaseError> {
    for entry in &record.entries {
        prop_assert!(
            polls.iter().any(|poll| poll.at == entry.at),
            "調査していない時刻の行がある: {}",
            entry.at
        );
    }
    for poll in polls {
        let Some(row) = record.entries.iter().rfind(|entry| entry.at <= poll.at) else {
            prop_assert_eq!(
                record.entries.len(),
                SPEC_RECORD_CAPACITY,
                "調査の時刻 {} の行が無い",
                poll.at
            );
            continue;
        };
        prop_assert_eq!(
            &without_notification_times(row.signals.clone()),
            &poll.signals,
            "調査の時刻 {} の様子が、行 {} と異なる",
            poll.at,
            row.at
        );
        prop_assert_eq!(row.recording, poll.recording, "調査の時刻 {}", poll.at);
        if poll.event.is_some() {
            prop_assert_eq!(row.at, poll.at, "出来事の時刻の行が無い");
            prop_assert_eq!(&row.event, &poll.event, "調査の時刻 {}", poll.at);
        }
    }
    Ok(())
}

/// MTG-162〜MTG-164 の文から作る、記録の再生の期待値。
///
/// - 各行の様子が次の行まで続くものとして、前の行から 2 秒ごとに補って調べる。
/// - 次の行に直前の調査時刻（`previousAt`）があれば、その時刻まで調べる。
/// - 次の実測時刻まで 2 秒を確保できない調査は補わない。次の行の時刻では、その行の様子だけを調べる。
/// - 最後の行の後は、会議の終了猶予を超えるまで調べる。
///
/// MTG-162 は 20 分を超える区間の中間を飛ばすが、様子が同じ区間では出来事が変わらないため、全区間を調べる。
fn spec_replay(record: &MeetingRecord) -> Vec<String> {
    let mut tracker = MeetingTracker::default();
    let mut events = Vec::new();
    for (index, entry) in record.entries.iter().enumerate() {
        let mut obs = entry.signals.to_observation(entry.at).expect("記録の様子");
        tracker.set_recording_app(entry.recording);
        let mut observe = |tracker: &mut MeetingTracker, at: i64| {
            obs.at_ms = at;
            events.extend(
                tracker
                    .observe(&obs, record.own_exe.as_deref(), at)
                    .map(event_name),
            );
        };
        let mut at = entry.at;
        observe(&mut tracker, at);
        match record.entries.get(index + 1) {
            Some(next) => {
                let until = next.previous_at.unwrap_or(next.at);
                while at < until {
                    at = if until - at < SPEC_POLL_MS * 2 {
                        until
                    } else {
                        at + SPEC_POLL_MS
                    };
                    if at < next.at {
                        observe(&mut tracker, at);
                    }
                }
            }
            None => {
                while at - entry.at < tracker.active_end_grace_ms() + SPEC_POLL_MS * 2 {
                    at += SPEC_POLL_MS;
                    observe(&mut tracker, at);
                }
            }
        }
    }
    events
}

/// 区間の列を実行中の判定に流して記録する。`with_delay` が偽なら、調査の遅れだけを 0 にする。
fn run_recorded(steps: &[RecordStep], with_delay: bool) -> RecordedRun {
    let mut live_tracker = MeetingTracker::default();
    let mut recorder = MeetingRecorder::default();
    let own = Some(OWN_EXE_PATH);
    let mut now_ms = 0i64;

    let mut events = Vec::new();
    let mut polls = Vec::new();
    let mut last_obs = Observation::default();
    for (step, delay, pause, refresh_browser, repeat) in steps {
        // 通知時刻を固定したまま 75 秒の有効期間と 20 秒の終了猶予を超える場合も含める。
        let mut obs = step.to_observation(now_ms);
        for poll in 0..*repeat {
            obs.at_ms = now_ms;
            if *refresh_browser {
                obs.browser = step.browser.as_ref().map(|b| b.materialize(now_ms));
            }
            live_tracker.set_recording_app(step.recording_app);
            let ev = live_tracker.observe(&obs, own, now_ms);
            events.extend(ev.map(event_name));
            let shown = live_tracker.judged(&obs);
            recorder.record_parts(now_ms, &obs, shown.as_ref(), ev, None, step.recording_app);
            polls.push(RecordedPoll {
                at: now_ms,
                signals: without_notification_times(RecordedSignals::from_observation(&obs)),
                recording: step.recording_app,
                event: ev.map(event_name),
            });
            // 同じ信号が続く区間の途中で、調査が止まる場合も試す。
            let interval = SPEC_POLL_MS + if with_delay { *delay } else { 0 };
            now_ms += if poll + 1 == repeat / 2 {
                pause.unwrap_or(interval)
            } else {
                interval
            };
        }
        last_obs = obs;
    }

    let recorded = recorder.len();
    let record = recorder.export("0.5.11", own);
    // 最後の記録から 2 秒刻みで、製品の最終調査より後の時刻を再生とそろえる。
    let last_at = record.entries.last().unwrap().at;
    let elapsed = last_obs.at_ms - last_at;
    now_ms = last_at + (elapsed / SPEC_POLL_MS + 1) * SPEC_POLL_MS;
    while now_ms <= last_at + live_tracker.active_end_grace_ms() + SPEC_POLL_MS * 2 {
        last_obs.at_ms = now_ms;
        events.extend(live_tracker.observe(&last_obs, own, now_ms).map(event_name));
        now_ms += SPEC_POLL_MS;
    }
    RecordedRun {
        record,
        recorded,
        events,
        polls,
    }
}

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0107))]

    // [MTG-153][MTG-162][MTG-167][MTG-168][MTG-174]
    #[test]
    fn meeting_record_redacted_replay_invariance_and_validation(
        steps in proptest::collection::vec(
            (
                arb_step_blueprint(),
                prop_oneof![1 => Just(0i64), 3 => 0i64..=300],
                proptest::option::of(11_000i64..=190_000),
                any::<bool>(),
                prop_oneof![5 => 1usize..6, 1 => 40usize..55],
            ),
            1..12,
        ),
    ) {
        // MTG-007・MTG-153・MTG-162: 調査間隔（2 秒）と記録の上限件数（300 件）が仕様値と一致することを確かめる。
        prop_assert_eq!(POLL_MS, SPEC_POLL_MS);
        prop_assert_eq!(CAPACITY, SPEC_RECORD_CAPACITY);

        let collision = steps
            .iter()
            .any(|(step, ..)| step.browser.as_ref().is_some_and(has_masked_host_collision));
        let run = run_recorded(&steps, true);
        prop_assert!(run.recorded <= SPEC_RECORD_CAPACITY);
        let record = run.record;
        let redacted = record.redacted();

        // JSON 往復でも形式が保たれ、不正な形式や未知の源は拒否される（MTG-168）。
        let json_text = serde_json::to_string(&redacted).expect("JSON 化");
        let reloaded = load_record(&json_text).expect("保存済み記録の再読込");
        prop_assert_eq!(&reloaded, &redacted);

        let replayed = replay(&record).expect("元の記録の再生");
        let replayed_redacted = replay(&redacted).expect("伏せ字後の記録の再生");

        // MTG-162: 再生は、記録の行の間の調査を 2 秒ごとに補う。
        // 再生の出来事は、テスト側で同じ規則のとおりに補って判定した出来事と一致する。
        prop_assert_eq!(&replayed, &spec_replay(&record));
        // ホスト名の重複が無ければ、記録の行が各調査の様子と出来事を表すことを確かめる。
        if !collision {
            check_record_follows_polls(&record, &run.polls)?;
        }

        // 調査の遅れを 0 にした実行では、記録の先頭が欠けておらず、ホスト名の重複も無い場合に、
        // 再生の出来事と実行中の出来事が一致する。
        // 変化の無い回は調査の間隔が 10 秒以下なら記録に残らず、変化のある行も間隔が 2,500ms 以下なら
        // 直前の調査時刻を残さないため、遅れのある実行は実行中の出来事と比べない。
        // 一致しないときは、最初に異なる出来事の前後で、両方の調査時刻を手作業で調べる。
        // 調べる境界は、通知の期限（75 秒）、開始確定の 4 秒、終了猶予の 20 秒、録音セッションの維持の 60 秒である。
        let undelayed = run_recorded(&steps, false);
        if undelayed.record.entries[0].at == 0 && !collision {
            prop_assert_eq!(&replay(&undelayed.record).expect("遅れの無い記録の再生"), &undelayed.events);
        }

        // MTG-174: ZIP 用に伏せ字化した記録を再生しても結果が変わらない。
        prop_assert_eq!(&replayed_redacted, &replayed);

        // 未知の format・未知の源フィールドはエラーになる（MTG-168）。
        prop_assert_eq!(
            load_record(r#"{"format":"kiroscribe-meeting-signals/999","appVersion":"0.5.11","entries":[]}"#),
            Err(ReplayError::Format)
        );
        prop_assert_eq!(
            load_record(r#"{"format":"kiroscribe-meeting-signals/1","appVersion":"0.5.11","entries":[{"at":0,"signals":{"unknownSource":true}}]}"#),
            Err(ReplayError::UnknownSource)
        );
    }
}

/// 通知の時刻だけを指定した、Google Meet のタブ 1 つの通知。
fn notified_meet_tab(notified_at_ms: i64) -> BrowserView {
    BrowserView {
        processes: vec![BrowserProcessSnap {
            exe: "chrome.exe".into(),
            pid: 7,
            started_at: BROWSER_STARTED_AT_1.into(),
            ended: false,
            hello_version: None,
            tabs: vec![BrowserTabSnap {
                tab_id: 3,
                frames: vec![BrowserFrameSnap {
                    frame_id: 0,
                    host: "meet.google.com".into(),
                    mic_count: 1,
                    connection_count: 1,
                    notified_at_ms,
                }],
            }],
        }],
    }
}

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0109))]

    // [MTG-152][MTG-167][MTG-174]
    #[test]
    fn meeting_record_replays_notification_refreshes_and_gaps(
        intervals in proptest::collection::vec(
            prop_oneof![
                8 => Just(5_000i64),
                2 => 5_001i64..=SPEC_STALE_MS,
                1 => (SPEC_STALE_MS + 1)..=200_000,
            ],
            1..=40,
        ),
    ) {
        let mut notices = vec![0i64];
        for interval in &intervals {
            notices.push(notices[notices.len() - 1] + interval);
        }
        let last_notice = notices[notices.len() - 1];

        let mut live_tracker = MeetingTracker::default();
        let mut recorder = MeetingRecorder::default();
        let mut live_events = Vec::new();
        let mut last_obs = Observation::default();
        let mut now_ms = 0i64;
        while now_ms < last_notice + SPEC_POLL_MS {
            let notified = notices.iter().rev().find(|&&at| at <= now_ms).copied();
            let obs = Observation {
                browser: notified.map(notified_meet_tab),
                at_ms: now_ms,
                ..Observation::default()
            };
            let ev = live_tracker.observe(&obs, None, now_ms);
            live_events.extend(ev.map(event_name));
            recorder.record_parts(now_ms, &obs, live_tracker.judged(&obs).as_ref(), ev, None, None);
            last_obs = obs;
            now_ms += SPEC_POLL_MS;
        }

        let record = recorder.export("0.5.11", None);
        prop_assert_eq!(record.entries[0].at, 0);
        // 最後の記録から 2 秒刻みで、製品の最終調査より後の時刻を再生とそろえる。
        let last_at = record.entries.last().unwrap().at;
        let elapsed = last_obs.at_ms - last_at;
        now_ms = last_at + (elapsed / SPEC_POLL_MS + 1) * SPEC_POLL_MS;
        while now_ms <= last_at + live_tracker.active_end_grace_ms() + SPEC_POLL_MS * 2 {
            last_obs.at_ms = now_ms;
            live_events.extend(live_tracker.observe(&last_obs, None, now_ms).map(event_name));
            now_ms += SPEC_POLL_MS;
        }

        prop_assert_eq!(&replay(&record).expect("元の記録の再生"), &live_events);
        prop_assert_eq!(&replay(&record.redacted()).expect("伏せ字後の記録の再生"), &live_events);
    }
}
