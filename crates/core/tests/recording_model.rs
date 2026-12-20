//! Store 版 Slack の操作履歴と、自動録音の開始・終了の照合。
//! 1操作ごとに2秒進める。ログには確認の1秒前から行を追記する。
//! PC の時計を変えても、参加履歴から求める経過時間は変えない（MTG-040）。
//! PROPTEST_CASES と PROPTEST_RNG_SEED で件数と乱数の種を指定できる。

use chrono::{DateTime, Local};
use kiroscribe_core::{
    meetings::{
        slack_mic_in_use, CaptureSignal, CaptureSnap, MeetingApp, MeetingEvent, MeetingTracker,
        MicUser, Observation,
    },
    slack_log::{SlackProcess, SlackWatcher},
    time::Moment,
};
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};
use proptest_state_machine::{prop_state_machine, ReferenceStateMachine, StateMachineTest};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

// MTG-007・MTG-008。製品側の定数を変更しても期待値は変えない。
const POLL: i64 = 2_000;
const CONFIRM: i64 = 4_000;
const GRACE: i64 = 20_000;
const BASE: i64 = 1_797_000_000_000;
const STORE: &str =
    r"C:\Program Files\WindowsApps\91750D7E.Slack_5.0.0.0_x64__abcd012345678\app\Slack.exe";

fn prop_config() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 128;
    }
    if config.rng_seed == RngSeed::Random {
        config.rng_seed = RngSeed::Fixed(52);
    }
    if config.failure_persistence.is_some() {
        config.failure_persistence = Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        )));
    }
    config
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Join,
    JoinAndRotate,
    TestMic,
    CaptureReadFailed,
    Leave,
    // マイクの使用終了後も録音セッションが1回だけ残る。
    LeaveWithCapture,
    PeerJoin,
    PeerLeave,
    ToggleMic,
    RestartSlack,
    // 終了をログに書かずに再起動する。
    SilentRestart,
    RestartKiroscribe,
    Rotate,
    Hide,
    Restore,
    Back(i64),
    Forward,
    Wait,
}

use Action::*;

#[derive(Clone, Debug, Default)]
struct Model {
    joined: bool,
    mic: bool,
    hidden: bool,
    elapsed: i64,
    changed: i64,
    wall_offset: i64,
    restarted_at: Option<i64>,
    rotations: u32,
    joined_in_gap: bool,
}

impl ReferenceStateMachine for Model {
    type State = Self;
    type Transition = Action;

    fn init_state() -> BoxedStrategy<Self> {
        Just(Self::default()).boxed()
    }

    // 同じ操作を複数含めて参加・退出と待機の確率を上げる。
    fn transitions(s: &Self) -> BoxedStrategy<Action> {
        let mut choices = vec![
            Join,
            Join,
            JoinAndRotate,
            Leave,
            Leave,
            LeaveWithCapture,
            PeerJoin,
            PeerLeave,
            ToggleMic,
            TestMic,
            CaptureReadFailed,
            RestartSlack,
            SilentRestart,
            RestartKiroscribe,
            Rotate,
            Hide,
            Restore,
            Back(3_000),
            Forward,
            Wait,
            Wait,
        ];
        choices.retain(|op| Self::preconditions(s, op));
        // 操作の種類には大小がない。逐次テストの縮小では操作を列から取り除く。
        proptest::sample::select(choices).no_shrink().boxed()
    }

    fn preconditions(s: &Self, op: &Action) -> bool {
        match op {
            Restore => s.hidden,
            // MTG-051。起動時に読めるのは現在と1つ前のログだけ。
            // MTG-050。初回の検索では通常版の場所にある参加の行を
            // 専用ログの消失中に Store 版が書いたと確認できない。
            RestartKiroscribe => !s.hidden && (!s.joined || (!s.joined_in_gap && s.rotations < 2)),
            Leave => s.joined,
            LeaveWithCapture => s.joined && s.hidden,
            Wait | CaptureReadFailed => true,
            // MTG-050。時計が戻り、参加の行が Slack の起動時刻以前になると判定できない。
            Join | JoinAndRotate => {
                (!s.hidden || matches!(op, Join))
                    && !s.joined
                    && s.restarted_at
                        .is_none_or(|at| s.wall_offset + POLL - 1_000 > at)
            }
            ToggleMic => s.joined,
            TestMic => !s.joined && !s.hidden,
            _ => !s.hidden,
        }
    }

    fn apply(mut s: Self, op: &Action) -> Self {
        s.elapsed += POLL;
        s.wall_offset += POLL
            + match op {
                Back(ms) => -ms,
                Forward => 30_000,
                _ => 0,
            };
        if matches!(op, RestartSlack | SilentRestart) {
            s.restarted_at = Some(s.wall_offset - 1_000);
        }
        match op {
            Join | JoinAndRotate => {
                s.joined = true;
                s.joined_in_gap = s.hidden;
                s.rotations = u32::from(matches!(op, JoinAndRotate));
                s.mic = true;
                s.changed = s.elapsed;
            }
            Leave | LeaveWithCapture | RestartSlack | SilentRestart if s.joined => {
                s.joined = false;
                s.mic = false;
                // MTG-008。最後に参加中だった確認から終了猶予を数える。
                s.changed = s.elapsed - POLL;
            }
            PeerJoin if s.joined => {
                s.joined_in_gap = false;
                s.rotations = 0;
            }
            Rotate => s.rotations += 1,
            ToggleMic => s.mic = !s.mic,
            Hide => s.hidden = true,
            Restore => s.hidden = false,
            RestartKiroscribe if s.joined => s.changed = s.elapsed,
            _ => {}
        }
        s
    }
}

struct Desktop {
    root: TempDir,
    log: PathBuf,
    shared: PathBuf,
    watcher: SlackWatcher,
    tracker: MeetingTracker,
    wall: i64,
    recording: bool,
}

fn stamp(file: &fs::File, ms: i64) {
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64))
        .unwrap();
}

fn ready(path: &Path, ms: i64) {
    let mut file = fs::File::create(path).unwrap();
    writeln!(file, "info: ready").unwrap();
    stamp(&file, ms);
}

fn watcher(root: &Path) -> SlackWatcher {
    SlackWatcher::with_roots(root.join("local"), root.join("roaming"))
}

impl Desktop {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let log = root
            .path()
            .join("local/Packages/91750D7E.Slack_abcd012345678")
            .join("LocalCache/Roaming/Slack/logs/default/webapp-console.log");
        let shared = root
            .path()
            .join("roaming/Slack/logs/default/webapp-console.log");
        let wall = BASE;
        for path in [&log, &shared] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            ready(path, wall - 60_000);
        }
        let mut pc = Self {
            watcher: watcher(root.path()),
            root,
            log,
            shared,
            tracker: MeetingTracker::default(),
            wall,
            recording: false,
        };
        pc.poll(&Model::default(), Wait);
        pc
    }

    fn append(&self, hidden: bool, rows: &[&str]) {
        let path = if hidden { &self.shared } else { &self.log };
        let mut log = OpenOptions::new().append(true).open(path).unwrap();
        for (n, row) in rows.iter().enumerate() {
            let at = DateTime::from_timestamp_millis(self.wall - 1_000 + n as i64)
                .unwrap()
                .with_timezone(&Local);
            writeln!(
                log,
                "[{}] info: [HUDDLES] {row}",
                at.format("%m/%d/%y, %H:%M:%S:%3f")
            )
            .unwrap();
        }
        stamp(&log, self.wall - 1_000);
    }

    fn step(&mut self, s: &Model, op: Action) {
        self.wall = BASE + s.wall_offset;
        let hidden = self.log.with_extension("hidden");
        match op {
            Join | JoinAndRotate => {
                self.append(s.hidden, &["huddleState STARTED,", "sh_room_join,"])
            }
            Leave | LeaveWithCapture => {
                self.append(s.hidden, &["sh_room_leave,", "huddleState NOT_STARTED,"])
            }
            // MTG-050。状態が未取得で他者の参加が最後の行だと、ハドル外でも
            // 録音セッションが候補になる。状態も書いて両者を区別する。
            PeerJoin if s.joined => self.append(false, &["huddleState STARTED,", "sh_room_join,"]),
            PeerJoin => self.append(false, &["huddleState NOT_STARTED,", "sh_room_join,"]),
            PeerLeave => self.append(false, &["sh_room_leave,"]),
            RestartSlack => self.append(false, &["huddleState NOT_STARTED,"]),
            RestartKiroscribe => {
                self.tracker = MeetingTracker::default();
                self.watcher = watcher(self.root.path());
                self.recording = false;
            }
            Hide => fs::rename(&self.log, hidden).unwrap(),
            Restore => fs::rename(hidden, &self.log).unwrap(),
            _ => {}
        }
        // MTG-051。参加の追記と次の読み取りの間にもログを切り替える。
        if matches!(op, Rotate | JoinAndRotate) {
            fs::rename(&self.log, self.log.with_file_name("webapp-console1.log")).unwrap();
            ready(&self.log, self.wall);
        }
        self.poll(s, op);
    }

    fn poll(&mut self, s: &Model, op: Action) {
        let now = Moment::simulated(self.wall, s.elapsed);
        let process = SlackProcess::from_image_path(
            Some(STORE),
            Some(BASE + s.restarted_at.unwrap_or(-3_600_000)),
        );
        let mut obs = Observation {
            at_ms: self.wall,
            mic_users: vec![MicUser {
                id: "slack.exe".into(),
                in_use: s.mic || matches!(op, TestMic),
            }],
            capture: Some(CaptureSignal {
                opened: !matches!(op, CaptureReadFailed),
                complete: !matches!(op, CaptureReadFailed),
                // マイク使用の記録とは独立に、参加中は録音セッションを維持する。
                sessions: if (s.joined && !matches!(op, CaptureReadFailed))
                    || matches!(op, LeaveWithCapture)
                {
                    vec![CaptureSnap {
                        name: "slack.exe".into(),
                        state: "active".into(),
                    }]
                } else {
                    vec![]
                },
            }),
            ..Observation::default()
        };
        let active = self
            .tracker
            .slack_capture_active_live(obs.capture.as_ref(), now);
        obs.slack = Some(
            self.watcher
                .poll_with_processes(self.wall, slack_mic_in_use(&obs, None), &[process], active)
                .view,
        );
        match self.tracker.observe_live(&obs, None, now) {
            Some(MeetingEvent::Started {
                app: MeetingApp::SlackHuddle,
                capture_only: false,
            }) => {
                assert!(s.joined, "未参加で開始 {s:?}");
                assert!(s.elapsed - s.changed >= CONFIRM, "開始の確定前に録音 {s:?}");
                assert!(!self.recording, "録音中に再開始 {s:?}");
                self.recording = true;
            }
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle)) => {
                assert!(!s.joined, "参加中に停止 {s:?}");
                assert!(
                    self.recording && s.elapsed - s.changed >= GRACE,
                    "終了猶予内に停止 {s:?}"
                );
                self.recording = false;
            }
            None => {}
            other => panic!("想定外の会議 {other:?}"),
        }
        self.tracker
            .set_recording_app(self.recording.then_some(MeetingApp::SlackHuddle));
        if s.joined && s.elapsed - s.changed >= CONFIRM {
            assert!(self.recording, "参加中に録音されていない {s:?}");
        }
        if !s.joined && s.elapsed - s.changed >= GRACE {
            assert!(!self.recording, "退出から20秒後も録音中 {s:?}");
        }
    }
}

impl StateMachineTest for Desktop {
    type SystemUnderTest = Self;
    type Reference = Model;

    fn init_test(_: &Model) -> Self {
        Self::new()
    }

    fn apply(mut pc: Self, model: &Model, op: Action) -> Self {
        pc.step(model, op);
        pc
    }

    fn teardown(mut pc: Self, mut model: Model) {
        // 最後の操作後も終了猶予を超えるまで調べる。
        for _ in 0..=GRACE / POLL {
            let op = if model.hidden { Restore } else { Wait };
            model = Model::apply(model, &op);
            pc.step(&model, op);
        }
    }
}

prop_state_machine! {
    #![proptest_config(prop_config())]
    #[test]
    fn recording_follows_participation(sequential 1..25 => Desktop);
}

proptest! {
    #![proptest_config(prop_config())]
    #[test]
    fn clock_change_during_grace(waits in 0..9usize, change in prop_oneof![
        (3_000..=60_000i64).prop_map(Back), Just(Forward),
    ]) {
        let mut actions = vec![Join, Wait, Wait, Leave];
        actions.extend(std::iter::repeat_n(Wait, waits));
        actions.push(change);
        replay(&actions);
    }
}

// 失敗時に表示された操作列をそのまま渡して再生できる。
fn replay(actions: &[Action]) {
    Desktop::test_sequential(prop_config(), Model::default(), actions.to_vec(), None);
}

#[test]
fn rollback_during_confirmation() {
    replay(&[Join, Back(3_000)]);
}

#[test]
fn leave_in_other_log_before_confirmation() {
    replay(&[Join, Hide, Leave]);
}

#[test]
fn leave_in_other_log_with_lingering_capture() {
    replay(&[Join, Wait, Hide, LeaveWithCapture]);
}

// 時計を戻す前の参加が、新しいプロセスの起動後の参加と判定される。
// 修正後は should_panic を外し、同じ手順で未参加時の開始を監視する。
#[test]
#[should_panic(expected = "未参加で開始")]
fn silent_restart_after_rollback() {
    replay(&[Join, Back(30_000), SilentRestart]);
}

// 時計を戻してから別のログに書かれた退出は、参加より前の時刻として扱われる。
// 修正後は should_panic を外し、同じ手順で終了猶予を監視する。
#[test]
#[should_panic(expected = "退出から20秒後も録音中")]
fn leave_in_other_log_after_rollback() {
    replay(&[Join, Back(30_000), Hide, Leave]);
}
