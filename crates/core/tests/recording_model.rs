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
    PeerJoinWithoutState,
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

impl Action {
    fn rows(self, joined: bool) -> &'static [&'static str] {
        match self {
            Join | JoinAndRotate => &["huddleState STARTED,", "sh_room_join,"],
            Leave | LeaveWithCapture => &["sh_room_leave,", "huddleState NOT_STARTED,"],
            PeerJoin if joined => &["huddleState STARTED,", "sh_room_join,"],
            PeerJoin => &["huddleState NOT_STARTED,", "sh_room_join,"],
            PeerJoinWithoutState => &["sh_room_join,"],
            PeerLeave => &["sh_room_leave,"],
            RestartSlack => &["huddleState NOT_STARTED,"],
            _ => &[],
        }
    }
}

// MTG-051。起動時に読めるのは現在と1つ前の世代だけ。
#[derive(Clone, Debug, Default)]
struct LogHistory {
    join: Option<u32>,
    started: Option<u32>,
    peer_left: bool,
}

impl LogHistory {
    fn readable(&self) -> bool {
        // MTG-050。最後が退出で状態もなければ参加者を特定できない。
        self.join.is_some_and(|age| age < 2) && (!self.peer_left || self.has_state())
    }

    fn has_state(&self) -> bool {
        self.started.is_some_and(|age| age < 2)
    }

    fn rotate(&mut self) {
        for age in [&mut self.join, &mut self.started].into_iter().flatten() {
            *age += 1;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Model {
    joined: bool,
    mic: bool,
    hidden_since: Option<i64>,
    elapsed: i64,
    changed: i64,
    wall_offset: i64,
    restarted_at: Option<i64>,
    joined_in_gap: bool,
    store: LogHistory,
    shared: LogHistory,
    readable_since: Option<i64>,
    last_started: Option<i64>,
    restarted_in_gap: Option<i64>,
    removed: bool,
    search_started: Option<i64>,
    first_store_row: Option<i64>,
    shared_updated: Option<i64>,
    peer_only: bool,
    unknown_state: bool,
    started_with_stale_join: bool,
}

// MTG-050。状態の次の行に参加を書く。
fn row_time(wall: i64, index: usize) -> i64 {
    wall - 1_000 + index as i64
}

impl Model {
    fn hidden(&self) -> bool {
        self.hidden_since.is_some()
    }

    fn can_join(&self, wall: i64) -> bool {
        self.restarted_at.is_none_or(|at| row_time(wall, 1) > at)
    }

    // MTG-049・052。ログが見つからない間は60秒ごとに探し直す。
    fn update_search(&mut self, op: Action) {
        let hidden = self.hidden();
        let at = row_time(self.wall_offset, 0);
        if hidden && (!op.rows(self.joined).is_empty() || matches!(op, Rotate)) {
            self.shared_updated = Some(at);
            if !matches!(op, PeerJoinWithoutState | PeerLeave) {
                self.search_started = None;
            }
        } else if !hidden && !op.rows(self.joined).is_empty() {
            self.first_store_row.get_or_insert(at);
        }
        if self
            .search_started
            .is_some_and(|start| self.wall_offset - start >= 60_000)
        {
            self.search_started = hidden.then_some(self.wall_offset);
        }
        // MTG-051・052。起動時か20秒以上の消失で、書き込み先を再検索する。
        if matches!(op, RestartKiroscribe) {
            self.removed = false;
            self.search_started =
                (hidden && self.restarted_at.is_some() && self.shared_updated <= self.restarted_at)
                    .then_some(self.wall_offset);
        } else if let Some(since) = self.hidden_since {
            if (self.restarted_in_gap.is_none() || self.restarted_at.is_some())
                && self.wall_offset - since >= 20_000
                && self.shared_updated <= Some(since).max(self.restarted_at)
            {
                self.search_started.get_or_insert(self.wall_offset);
                self.removed |= self.joined && !self.joined_in_gap;
            }
        }
    }

    fn can_leave(&self, capture: bool) -> bool {
        if !self.joined {
            return false;
        }
        // 既知の不具合。時計を戻すと別のログの終了が参加より前になる。
        let end = row_time(self.wall_offset + POLL, 1);
        if self.hidden() != self.joined_in_gap && self.last_started.is_some_and(|at| end <= at) {
            return false;
        }
        // 既知の不具合。再起動時に古い参加を読み、復帰後も退出を認識しない。
        if self.started_with_stale_join {
            return false;
        }
        if !capture {
            return true;
        }
        // MTG-050。状態のない他者の参加と有効な録音セッションは区別できない。
        if self.peer_only && self.joined_in_gap && self.hidden() {
            return false;
        }
        // MTG-052。専用ログを外した会議は録音セッションだけでも継続する。
        if self.removed && !self.joined_in_gap {
            return false;
        }
        // 既知の不具合。消失中に再起動すると復帰後の退出時に録音が始まるか、停止が遅れる。
        !(self.restarted_in_gap.is_some() && self.shared.started.is_some() && !self.hidden())
    }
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
            PeerJoinWithoutState,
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
        // MTG-050。共有ログで参加し、専用ログで退出する順序も重点的に試す。
        if s.joined && s.joined_in_gap {
            if s.hidden() {
                choices.extend([Restore, Restore]);
            } else {
                choices.extend([LeaveWithCapture, LeaveWithCapture]);
            }
        }
        choices.retain(|op| Self::preconditions(s, op));
        // 操作の種類には大小がない。逐次テストの縮小では操作を列から取り除く。
        proptest::sample::select(choices).no_shrink().boxed()
    }

    fn preconditions(s: &Self, op: &Action) -> bool {
        // 既知の不具合。退出後に古い参加だけを読んで再起動すると、
        // 専用ログがないまま4秒たった時点で録音が始まる。
        let stale_join = !s.joined
            && s.hidden()
            && s.shared.readable()
            && s.shared.has_state()
            && s.restarted_in_gap.is_some();
        if stale_join
            && s.restarted_in_gap
                .is_some_and(|at| s.elapsed + POLL - at >= CONFIRM)
            && matches!(
                op,
                Wait | Forward | Back(_) | Rotate | TestMic | CaptureReadFailed
            )
        {
            return false;
        }
        // 既知の不具合。再度の消失中に時計を進めると、マイクを使わない参加が途切れる。
        let previous_gap = s.joined
            && s.joined_in_gap
            && s.hidden_since
                .is_some_and(|since| s.shared_updated <= Some(since));
        match op {
            Restore => s.hidden(),
            Hide => !s.hidden(),
            ToggleMic => s.joined && !(previous_gap && s.mic && s.search_started.is_some()),
            Forward => !previous_gap || s.mic,
            // MTG-049・052。ログの再検索中はマイクのテストも参加と区別できない。
            TestMic => !s.joined && s.search_started.is_none(),
            Leave | LeaveWithCapture => s.can_leave(matches!(op, LeaveWithCapture)),
            Join | JoinAndRotate => {
                // MTG-050。Slack の起動時刻以前の参加は候補にならない。
                // 既知の不具合。再検索中に専用ログに行を書き、再び消失すると、
                // 次の復帰で通常版の場所に記録した参加が無効になる。
                let missed = s.hidden()
                    && s.search_started.is_some()
                    && s.first_store_row > s.search_started;
                // 既知の不具合。古い参加を読み直した直後の再参加は4秒未満で録音が始まる。
                !s.joined && s.can_join(s.wall_offset + POLL) && !missed && !stale_join
            }
            // 既知の不具合。時計を戻すと再起動前の参加が残る。
            SilentRestart => {
                !s.joined
                    || s.last_started
                        .is_none_or(|at| row_time(s.wall_offset + POLL, 0) >= at)
            }
            // 既知の不具合。末尾の復帰が共有の参加時刻以前になると参加が無効になる。
            Back(ms) => {
                !s.joined
                    || !s.joined_in_gap
                    || !s.hidden()
                    || s.last_started
                        .is_none_or(|at| s.wall_offset + 2 * POLL - ms > at)
            }
            // 既知の不具合。前の消失中に他者が退出し、次の消失中に
            // 状態の行なしで他者が参加すると、本人の録音が途切れる。
            PeerJoinWithoutState => {
                !(s.joined
                    && s.shared.peer_left
                    && s.joined_in_gap
                    && s.hidden_since
                        .is_some_and(|since| s.last_started < Some(since)))
            }
            // 既知の不具合。別のログに残した再起動時の終了も時計の戻りで無効になる。
            RestartSlack => {
                !s.joined
                    || s.hidden() == s.joined_in_gap
                    || s.last_started
                        .is_none_or(|at| row_time(s.wall_offset + POLL, 0) > at)
            }
            RestartKiroscribe | PeerJoin | PeerLeave | Rotate | Wait | CaptureReadFailed => true,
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
            s.restarted_at = Some(row_time(s.wall_offset, 0));
        }
        let hidden = s.hidden();
        s.update_search(*op);
        let at = row_time(s.wall_offset, 0);
        let record = if hidden { &mut s.shared } else { &mut s.store };
        match op {
            PeerJoin if !s.joined => *record = LogHistory::default(),
            Join | JoinAndRotate | PeerJoin => {
                if !s.joined {
                    if !hidden {
                        s.restarted_in_gap = None;
                    }
                    s.removed = false;
                    s.started_with_stale_join = false;
                    s.changed = s.elapsed;
                    s.mic = true;
                    s.joined = true;
                }
                if matches!(op, JoinAndRotate) && !hidden {
                    s.first_store_row = None;
                }
                s.joined_in_gap = hidden;
                s.last_started = Some(at);
                s.unknown_state = s.restarted_at.is_some_and(|start| at <= start);
                let age = u32::from(matches!(op, JoinAndRotate));
                record.join = Some(age);
                record.started = (!s.unknown_state).then_some(age);
                record.peer_left = false;
                if s.can_join(s.wall_offset) {
                    s.readable_since.get_or_insert(s.elapsed);
                }
            }
            Leave | LeaveWithCapture | RestartSlack | SilentRestart => {
                if matches!(op, RestartSlack | SilentRestart) {
                    s.store = LogHistory::default();
                    s.shared = LogHistory::default();
                } else {
                    *record = LogHistory::default();
                }
                if s.joined {
                    s.joined = false;
                    s.mic = false;
                    s.readable_since = None;
                    // MTG-008。最後に参加中だった確認から終了猶予を数える。
                    s.changed = s.elapsed - POLL;
                }
            }
            // MTG-050。状態が未取得で確定前に退出の行を読むと、本人を区別できない。
            PeerLeave => {
                record.peer_left = true;
                if (s.unknown_state || (hidden && s.search_started.is_some()))
                    && s.readable_since.is_some_and(|at| s.elapsed - at <= CONFIRM)
                {
                    s.readable_since = None;
                }
            }
            PeerJoinWithoutState if s.joined => {
                record.join = Some(0);
                record.peer_left = false;
                // MTG-050。短い消失中は状態の行がないと共有期間にならない。
                if !hidden {
                    s.readable_since.get_or_insert(s.elapsed);
                }
            }
            Rotate => {
                if !hidden {
                    s.first_store_row = None;
                }
                record.rotate();
            }
            ToggleMic => {
                s.mic = !s.mic;
                if s.mic && s.search_started.is_some() {
                    s.readable_since.get_or_insert(s.elapsed);
                }
            }
            Hide => {
                if !s.joined || !s.shared.has_state() {
                    s.restarted_in_gap = None;
                }
                s.hidden_since = Some(s.wall_offset);
            }
            Restore => {
                s.hidden_since = None;
                s.started_with_stale_join = false;
                if s.joined && s.store.readable() {
                    s.unknown_state &= !s.store.has_state();
                    s.readable_since.get_or_insert(s.elapsed);
                }
            }
            RestartKiroscribe => {
                s.restarted_in_gap = hidden.then_some(s.elapsed);
                s.started_with_stale_join = hidden
                    && s.joined
                    && !s.joined_in_gap
                    && s.mic
                    && s.shared.readable()
                    && s.shared.has_state()
                    && s.store.readable();
                if s.joined {
                    // MTG-050・051。初回に共有期間が分からないときは専用ログを使う。
                    // 参加を読めない間も、退出後の誤開始と参加中の停止は調べる。
                    let log = if hidden { &s.shared } else { &s.store };
                    s.unknown_state = !log.has_state();
                    s.readable_since = log.readable().then_some(s.elapsed);
                    s.changed = s.elapsed;
                }
            }
            _ => {}
        }
        // MTG-049・052。再検索中はマイクの使用だけが開始の根拠になる。
        if s.joined && s.search_started.is_some() && !s.mic {
            s.readable_since = None;
        }
        if !s.hidden() {
            match op {
                PeerJoinWithoutState => s.peer_only = s.store.started.is_none(),
                Join | JoinAndRotate | Leave | LeaveWithCapture | PeerJoin | PeerLeave
                | RestartSlack | SilentRestart => s.peer_only = false,
                _ => {}
            }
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
            let at = DateTime::from_timestamp_millis(row_time(self.wall, n))
                .unwrap()
                .with_timezone(&Local);
            writeln!(
                log,
                "[{}] info: [HUDDLES] {row}",
                at.format("%m/%d/%y, %H:%M:%S:%3f")
            )
            .unwrap();
        }
        stamp(&log, row_time(self.wall, 0));
    }

    fn step(&mut self, s: &Model, op: Action) {
        self.wall = BASE + s.wall_offset;
        let hidden = self.log.with_extension("hidden");
        let rows = op.rows(s.joined);
        if !rows.is_empty() {
            self.append(s.hidden(), rows);
        }
        match op {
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
            let path = if s.hidden() { &self.shared } else { &self.log };
            fs::rename(path, path.with_file_name("webapp-console1.log")).unwrap();
            ready(path, self.wall);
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
        if s.joined
            && s.readable_since
                .is_some_and(|since| s.elapsed - since >= CONFIRM)
        {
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
            let op = if model.hidden() { Restore } else { Wait };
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

// 固定手順で確認した操作が自動生成の候補にも残ることを確かめる。
fn replay_generated(actions: &[Action]) {
    let mut model = Model::default();
    for op in actions {
        assert!(Model::preconditions(&model, op), "生成できない操作 {op:?}");
        model = Model::apply(model, op);
    }
    replay(actions);
}

#[test]
fn leave_after_restore_with_lingering_capture() {
    replay_generated(&[Hide, Join, Restore, Wait, LeaveWithCapture]);
}

#[test]
fn peer_without_state_or_capture() {
    replay_generated(&[PeerJoinWithoutState]);
}

// MTG-050。起動と同時の参加は無効で、1ミリ秒後なら録音セッションを使う。
#[test]
fn join_at_slack_start_boundary() {
    for (rollback, valid) in [(3_001, false), (3_000, true)] {
        let mut pc = Desktop::new();
        let mut s = Model::default();
        for op in [RestartSlack, Back(3_000), Back(rollback), Join, Wait, Wait] {
            if matches!(op, Join) {
                assert_eq!(Model::preconditions(&s, &op), valid);
            }
            s = Model::apply(s, &op);
            pc.step(&s, op);
        }
        assert_eq!(pc.recording, valid);
    }
}

#[test]
fn restart_with_only_shared_log() {
    replay_generated(&[Hide, Join, RestartKiroscribe, Wait, Wait, Leave]);
    replay_generated(&[Join, Hide, RestartKiroscribe, Wait, Wait, Restore]);
    replay_generated(&[Join, Hide, Leave, RestartKiroscribe]);
    replay_generated(&[Join, Hide, Leave, Join, Restore, RestartKiroscribe]);
}

#[test]
fn restart_in_gap_without_mic() {
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Join,
        ToggleMic,
        Hide,
        RestartKiroscribe,
        Leave,
    ]);
}

// 既知の不具合。時計を戻す前の参加が、新しいプロセスの起動後の参加と判定される。
// 修正後は should_panic を外し、同じ手順で未参加時の開始を監視する。
#[test]
#[should_panic(expected = "未参加で開始")]
fn silent_restart_after_rollback() {
    replay(&[Join, Back(30_000), SilentRestart]);
}

// 既知の不具合。時計を戻してから別のログに書かれた退出は、参加より前の時刻として扱われる。
// 修正後は should_panic を外し、同じ手順で終了猶予を監視する。
#[test]
#[should_panic(expected = "退出から20秒後も録音中")]
fn leave_in_other_log_after_rollback() {
    replay(&[Join, Back(30_000), Hide, Leave]);
}

// 既知の不具合。時計を戻して Slack を再起動すると録音が続く。
#[test]
#[should_panic(expected = "退出から20秒後も録音中")]
fn silent_restart_while_recording_after_rollback() {
    replay(&[Join, Wait, Back(30_000), SilentRestart]);
}

// 既知の不具合。ログ消失中の再起動と退出の後に録音が始まる。
#[test]
#[should_panic(expected = "未参加で開始")]
fn restore_after_restart_and_leave() {
    replay(&[
        Hide,
        Join,
        Restore,
        Leave,
        Join,
        Hide,
        RestartKiroscribe,
        Leave,
    ]);
}

// 既知の不具合。ログ消失中に再起動すると、復帰後の退出時に録音が始まる。
#[test]
#[should_panic(expected = "未参加で開始")]
fn leave_with_capture_after_restart_in_gap() {
    replay(&[Hide, RestartKiroscribe, Join, Restore, LeaveWithCapture]);
}

// 既知の不具合。ログ消失中に再起動し、復帰後に退出しても録音が続く。
#[test]
#[should_panic(expected = "退出から20秒後も録音中")]
fn late_stop_after_restart_in_gap() {
    replay(&[
        Hide,
        Join,
        RestartKiroscribe,
        Restore,
        Wait,
        LeaveWithCapture,
    ]);
}

// 既知の不具合。専用ログに退出を書いた後、消失中に再起動すると録音が始まる。
#[test]
#[should_panic(expected = "未参加で開始")]
fn restart_after_store_exit() {
    replay(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        Wait,
        Wait,
    ]);
}

// 既知の不具合。消失中に再起動して録音が始まると、退出後も録音が続く。
#[test]
#[should_panic(expected = "退出から20秒後も録音中")]
fn restore_after_recording_resumes() {
    replay(&[
        Hide,
        Join,
        Restore,
        Leave,
        Join,
        Hide,
        RestartKiroscribe,
        Wait,
        Wait,
        Leave,
    ]);
}

// 既知の不具合。共有の参加より前に時計を戻すと、復帰時に参加が無効になる。
#[test]
#[should_panic(expected = "参加中に録音されていない")]
fn rollback_before_restore() {
    replay(&[Hide, Join, Back(30_000)]);
}

// 既知の不具合。時計を戻してログが復帰すると、参加中でも録音が止まる。
#[test]
#[should_panic(expected = "参加中に停止")]
fn rollback_before_restore_while_recording() {
    replay(&[Hide, Join, Wait, Back(30_000)]);
}

// 既知の不具合。再検索中に再び専用ログが消えると、復帰後に録音が始まらない。
#[test]
#[should_panic(expected = "参加中に録音されていない")]
fn second_gap_during_search() {
    replay(&[Hide, Forward, Restore, RestartSlack, Hide, Join]);
}

// 既知の不具合。再検索中に再び専用ログが消えると、復帰後に録音が止まる。
#[test]
#[should_panic(expected = "参加中に停止")]
fn second_gap_during_search_while_recording() {
    replay(&[Hide, Forward, Restore, RestartSlack, Hide, Join, Wait, Wait]);
}

// 既知の不具合。2回の消失にまたがる他者の出入りで録音が止まる。
#[test]
#[should_panic(expected = "参加中に停止")]
fn peer_rejoins_during_second_gap() {
    replay(&[Hide, Join, PeerLeave, Restore, Hide, PeerJoinWithoutState]);
}

// 既知の不具合。専用ログが再び消え、時計を進めると聞くだけの参加が途切れる。
#[test]
#[should_panic(expected = "参加中に停止")]
fn forward_during_second_gap_without_mic() {
    replay(&[Hide, Join, Restore, Hide, ToggleMic, Forward]);
}

// 既知の不具合。時計を戻すと別のログに記録した Slack の再起動後も録音が続く。
#[test]
#[should_panic(expected = "退出から20秒後も録音中")]
fn restart_in_other_log_after_rollback() {
    replay(&[Join, Hide, Back(30_000), RestartSlack]);
}

// 既知の不具合。退出済みの記録を読んだ直後に再参加すると、開始の確定が早まる。
#[test]
#[should_panic(expected = "開始の確定前に録音")]
fn rejoin_after_stale_start() {
    replay(&[Hide, Join, Restore, Leave, Hide, RestartKiroscribe, Join]);
}
