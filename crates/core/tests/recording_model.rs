//! Store 版 Slack の操作履歴と、自動録音の開始・終了の照合。
//! 1操作ごとに2秒進める。ログには確認の1秒前から行を追記する。
//! PC の時計を変えても、参加履歴から求める経過時間は変えない（MTG-083・MTG-084）。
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Join,
    JoinAndRotate,
    RestoreAndJoin,
    RestoreAndTestMic,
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
            Join | RestoreAndJoin | JoinAndRotate => &["huddleState STARTED,", "sh_room_join,"],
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

// MTG-096。起動時に読めるのは現在と1つ前の世代だけ。
#[derive(Clone, Debug, Default)]
struct LogHistory {
    join: Option<u32>,
    started: Option<u32>,
    peer_left: bool,
    // ディスク上に残る最新の参加・状態・終了の壁時計時刻。
    disk_join_wall: Option<i64>,
    disk_started_wall: Option<i64>,
    disk_exit_wall: Option<i64>,
    disk_age: u32,
    started_elapsed: i64,
    exit_elapsed: i64,
    exit_age: u32,
    // 直近の状態の行が未参加（NOT_STARTED）のときの、世代と書いた時刻。
    not_started: Option<NotStarted>,
}

#[derive(Clone, Copy, Debug)]
struct NotStarted {
    age: u32,
    wall: i64,
    elapsed: i64,
}

impl LogHistory {
    fn readable(&self, restarted_elapsed: Option<i64>) -> bool {
        // MTG-228。最後が退出で状態もなければ参加者を特定できない。
        // 未参加の状態を読めるログの参加の行は、状態が読めない場合と違い、候補にしない。
        self.join.is_some_and(|age| age < 2)
            && (!self.peer_left || self.has_state())
            && !self.ended_by_state(restarted_elapsed)
    }

    // MTG-215。Slack の起動時刻以前（同時刻を含む）の状態は未取得とする。
    fn ended_by_state(&self, restarted_elapsed: Option<i64>) -> bool {
        self.not_started.is_some_and(|state| {
            state.age < 2 && restarted_elapsed.is_none_or(|at| state.elapsed > at)
        })
    }

    fn has_state(&self) -> bool {
        self.started.is_some_and(|age| age < 2)
    }

    fn has_disk_active(&self) -> bool {
        self.disk_age < 2 && self.disk_join_wall.is_some() && self.disk_started_wall.is_some()
    }

    fn rotate(&mut self) {
        for age in [&mut self.join, &mut self.started].into_iter().flatten() {
            *age += 1;
        }
        self.disk_age = self.disk_age.saturating_add(1);
        if let Some(state) = &mut self.not_started {
            state.age += 1;
        }
        self.exit_age += 1;
        if self.exit_age >= 2 {
            self.disk_exit_wall = None;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Model {
    joined: bool,
    mic: bool,
    hidden_since: Option<i64>,
    elapsed: i64,
    wall_offset: i64,
    restarted_at: Option<i64>,
    restarted_elapsed: Option<i64>,
    joined_in_gap: bool,
    store: LogHistory,
    shared: LogHistory,
    readable_since: Option<i64>,
    restarted_in_gap: Option<i64>,
    removed: bool,
    store_removed: bool,
    search_started: Option<i64>,
    mic_confirmed_since: Option<i64>,
    shared_updated: Option<i64>,
    shared_wall: Option<i64>,
    shared_used: bool,
    candidate_since: Option<i64>,
    last_detected: i64,
    peer_only: bool,
    unknown_state: bool,
}

// MTG-050。状態の次の行に参加を書く。
fn row_time(wall: i64, index: usize) -> i64 {
    wall - 1_000 + index as i64
}

impl Model {
    // 同じ操作を複数含めて参加・退出と待機の確率を上げる。
    fn choices(s: &Self) -> Vec<Action> {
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
            RestoreAndJoin,
            RestoreAndTestMic,
            Back(3_000),
            Forward,
            Wait,
            Wait,
        ];
        // MTG-270。共有ログで参加し、専用ログで退出する順序も重点的に試す。
        if s.joined && s.joined_in_gap {
            if s.hidden() {
                choices.extend([Restore, Restore]);
            } else {
                choices.extend([LeaveWithCapture, LeaveWithCapture]);
            }
        }
        choices.extend([Back(30_000), Back(600_000)]);
        choices.retain(|op| Self::preconditions(s, op));
        choices
    }

    fn hidden(&self) -> bool {
        self.hidden_since.is_some()
    }

    // MTG-294。時計が戻った結果、ディスク上の時刻順が逆転した状態で Kiroscribe を起動し直すと、
    // 再起動後の監視は過去の時計変更を知らないため、参加中・退出済み・再起動前の参加を区別できない。
    fn disk_order_inverted(&self) -> bool {
        let inverted = |log: &LogHistory, other: &LogHistory| {
            if !log.has_disk_active() {
                return false;
            }
            let reversed = |wall: i64, elapsed: i64| {
                (log.started_elapsed < elapsed && log.disk_started_wall > Some(wall))
                    || (log.started_elapsed > elapsed && log.disk_started_wall < Some(wall))
            };
            self.restarted_at
                .zip(self.restarted_elapsed)
                .is_some_and(|(at, elapsed)| reversed(at, elapsed))
                || other
                    .disk_exit_wall
                    .is_some_and(|at| reversed(at, other.exit_elapsed))
        };
        inverted(&self.store, &self.shared) || inverted(&self.shared, &self.store)
    }

    // MTG-089。ログが見つからない間は60秒ごとに探し直す。
    fn update_search(&mut self, op: Action) {
        let hidden = self.hidden();
        if hidden && (!op.rows(self.joined).is_empty() || matches!(op, Rotate)) {
            self.shared_updated = Some(self.elapsed);
            self.shared_wall = Some(if matches!(op, Rotate | JoinAndRotate) {
                self.wall_offset
            } else {
                row_time(self.wall_offset, 0)
            });
            if !matches!(op, PeerJoinWithoutState | PeerLeave | Rotate)
                || self.restarted_in_gap.is_some()
                || self.search_started.is_some()
            {
                self.shared_used = true;
            }
            if !self.joined || !matches!(op, PeerJoinWithoutState | PeerLeave) {
                self.search_started = None;
            }
        }
        if self
            .search_started
            .is_some_and(|start| self.elapsed - start >= 60_000)
        {
            self.search_started = hidden.then_some(self.elapsed);
        } else if !hidden
            && self.search_started.is_some()
            && self
                .mic_confirmed_since
                .is_some_and(|at| self.elapsed - at > CONFIRM)
        {
            // MTG-090。マイクで開始が確定した会議は 2 秒ごとに専用ログの復帰を調べる。
            self.search_started = None;
        }
        // MTG-052。起動時か20秒以上の消失で、書き込み先を再検索する。
        if matches!(op, RestartKiroscribe) {
            self.removed = false;
            // 再起動時にはディスクの更新時刻と Slack の起動時刻だけが残る。
            let updated = self.shared_wall.unwrap_or(-60_000);
            let launched = self.restarted_at.unwrap_or(-3_600_000);
            self.shared_used = hidden && updated >= launched;
            self.search_started = (hidden && !self.shared_used).then_some(self.elapsed);
        } else if let Some(since) = self.hidden_since {
            // 起動直後は、使用実績のある共有ログで次の書き込みを待つ。
            let launching = self.shared_used
                && self
                    .restarted_elapsed
                    .is_some_and(|at| self.elapsed - at < 20_000);
            // MTG-095。20 秒に達する回にログが戻った場合は、消失として扱わない。
            let restored = matches!(op, Restore | RestoreAndTestMic);
            let missing = if let Some(start) = self.restarted_in_gap {
                // 起動前の共有ログは、次の Slack の起動か更新まで再評価しない。
                self.restarted_elapsed
                    .is_some_and(|at| at > start && self.shared_updated < Some(at))
            } else {
                self.elapsed - since >= 20_000
                    && (self.shared_updated <= Some(since)
                        || self.shared_updated < self.restarted_elapsed)
            };
            if !(self.joined && self.joined_in_gap) && missing && !launching && !restored {
                self.search_started.get_or_insert(self.elapsed);
                self.removed |= self.joined && !self.joined_in_gap;
            }
        }
    }

    fn can_leave(&self, capture: bool) -> bool {
        if !self.joined {
            return false;
        }
        if !capture {
            return true;
        }
        // MTG-229。状態のない他者の参加と有効な録音セッションは区別できない。
        if self.peer_only && self.joined_in_gap && self.hidden() {
            return false;
        }
        // MTG-106。専用ログを外した会議は録音セッションだけでも継続する。
        !(self.removed && !self.joined_in_gap)
    }
}

impl ReferenceStateMachine for Model {
    type State = Self;
    type Transition = Action;

    fn init_state() -> BoxedStrategy<Self> {
        Just(Self::default()).boxed()
    }

    fn transitions(s: &Self) -> BoxedStrategy<Action> {
        // 操作の種類には大小がない。逐次テストの縮小では操作を列から取り除く。
        proptest::sample::select(Self::choices(s))
            .no_shrink()
            .boxed()
    }

    fn preconditions(s: &Self, op: &Action) -> bool {
        let previous_gap = s.joined_in_gap
            && s.hidden_since
                .is_some_and(|since| s.shared_updated <= Some(since));
        let stale_shared = !s.joined
            && s.restarted_in_gap.is_some()
            && s.shared.readable(s.restarted_elapsed)
            && s.shared.has_state()
            && !s.shared.peer_left;
        // MTG-290。古い共有参加が残る間は、4秒連続のマイク使用で開始が確定するため、
        // 確定に達する連続確認だけを除外し、4秒未満の確認は生成する。
        let confirms_stale_mic = stale_shared
            && s.candidate_since
                .is_some_and(|at| s.elapsed + POLL - at >= CONFIRM);
        match op {
            Restore => s.hidden(),
            Hide => !s.hidden(),
            // MTG-090・MTG-125。以前の消失中の共有参加を再検索している場合を除く。
            ToggleMic => s.joined && !(previous_gap && s.mic && s.search_started.is_some()),
            // MTG-090・MTG-290・MTG-125。再検索中は単発のマイク確認を行う。
            // 古い共有参加が残る場合は4秒未満の連続確認を許す。
            TestMic => {
                !s.joined
                    && (s.search_started.is_none() || s.candidate_since.is_none())
                    && !confirms_stale_mic
            }
            RestoreAndTestMic => {
                !s.joined
                    && s.hidden()
                    && (s.search_started.is_none() || s.candidate_since.is_none())
                    && !confirms_stale_mic
            }
            Leave | LeaveWithCapture => s.can_leave(matches!(op, LeaveWithCapture)),
            Join | RestoreAndJoin | JoinAndRotate => {
                !s.joined && (!matches!(op, RestoreAndJoin) || s.hidden())
            }
            // MTG-294。時計の戻り後にディスク上の時刻順が逆転した状態での再起動は、
            // 再起動後の監視が過去の時計変更を知らないため除外する。
            RestartKiroscribe => !s.disk_order_inverted(),
            SilentRestart | Back(_) | Forward | PeerJoinWithoutState | RestartSlack | PeerJoin
            | PeerLeave | Rotate | Wait | CaptureReadFailed => true,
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
            s.restarted_elapsed = Some(s.elapsed);
        }
        if matches!(op, RestoreAndJoin) {
            s.hidden_since = None;
        }
        let was_removed = s.store_removed;
        let restored_in_return_window = s.restarted_in_gap.is_some()
            && s.store.has_disk_active()
            && s.store
                .disk_started_wall
                .is_some_and(|at| at > s.wall_offset - POLL && at <= s.wall_offset + POLL);
        let restored_from_gap = matches!(op, RestoreAndTestMic)
            && !s.joined
            && was_removed
            && ((s.store.join.is_some_and(|age| age < 2)
                && s.store.has_state()
                && !s.store.peer_left)
                || restored_in_return_window);
        let hidden = s.hidden();
        if matches!(op, RestartKiroscribe) {
            s.store_removed = hidden;
        } else if matches!(op, Restore | RestoreAndJoin | RestoreAndTestMic) {
            s.store_removed = false;
        } else if s
            .hidden_since
            .is_some_and(|since| s.elapsed - since >= GRACE)
        {
            s.store_removed = true;
        }
        s.update_search(*op);
        let at = row_time(s.wall_offset, 0);
        let join_wall = row_time(s.wall_offset, 1);
        let had_store_exit = s.store.disk_exit_wall.is_some();
        let record = if hidden { &mut s.shared } else { &mut s.store };
        let not_started = Some(NotStarted {
            age: 0,
            wall: at,
            elapsed: s.elapsed,
        });
        match op {
            PeerJoin if !s.joined => {
                *record = LogHistory {
                    disk_exit_wall: Some(at),
                    exit_elapsed: s.elapsed,
                    not_started,
                    ..LogHistory::default()
                };
            }
            Join | RestoreAndJoin | JoinAndRotate | PeerJoin => {
                if !s.joined {
                    if !hidden {
                        s.restarted_in_gap = None;
                    }
                    s.removed = false;
                    s.mic = true;
                    s.joined = true;
                }
                s.joined_in_gap = hidden;
                s.unknown_state = false;
                record.join = Some(0);
                record.started = Some(0);
                record.not_started = None;
                record.peer_left = false;
                record.disk_join_wall = Some(join_wall);
                record.disk_started_wall = Some(at);
                record.started_elapsed = s.elapsed;
                record.disk_age = 0;
                if matches!(op, JoinAndRotate) {
                    record.rotate();
                }
                s.readable_since.get_or_insert(s.elapsed);
            }
            Leave | LeaveWithCapture | RestartSlack | SilentRestart => {
                if matches!(op, SilentRestart) {
                    s.store.join = None;
                    s.store.started = None;
                    s.store.peer_left = false;
                    s.shared.join = None;
                    s.shared.started = None;
                    s.shared.peer_left = false;
                } else if matches!(op, RestartSlack) {
                    let exit_wall = row_time(s.wall_offset, 0);
                    if hidden {
                        s.shared = LogHistory {
                            disk_exit_wall: Some(exit_wall),
                            exit_elapsed: s.elapsed,
                            ..LogHistory::default()
                        };
                        s.store.join = None;
                        s.store.started = None;
                        s.store.peer_left = false;
                    } else {
                        s.store = LogHistory {
                            disk_exit_wall: Some(exit_wall),
                            exit_elapsed: s.elapsed,
                            ..LogHistory::default()
                        };
                        s.shared.join = None;
                        s.shared.started = None;
                        s.shared.peer_left = false;
                    }
                } else {
                    let exit_wall = row_time(s.wall_offset, 1);
                    *record = LogHistory {
                        disk_exit_wall: Some(exit_wall),
                        exit_elapsed: s.elapsed,
                        not_started: not_started.map(|state| NotStarted {
                            wall: exit_wall,
                            ..state
                        }),
                        ..LogHistory::default()
                    };
                }
                if s.joined {
                    s.joined = false;
                    s.mic = false;
                    s.readable_since = None;
                }
            }
            // MTG-224。状態が未取得で確定前に退出の行を読むと、本人を区別できない。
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
                record.disk_join_wall = Some(at);
                // MTG-248。短い消失中は状態の行がないと共有期間にならない。
                if !hidden && !record.ended_by_state(s.restarted_elapsed) {
                    s.readable_since.get_or_insert(s.elapsed);
                }
            }
            // MTG-217。本人が未参加でも、追記先のログに参加と状態が残っていれば、
            // 他者の参加が最後の退出より後の行になる。
            PeerJoinWithoutState if record.join.is_some() && record.has_state() => {
                record.peer_left = false;
            }
            Rotate => {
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
                s.hidden_since = Some(s.elapsed);
            }
            Restore | RestoreAndTestMic => {
                s.hidden_since = None;
                if matches!(op, Restore) && !s.joined && s.store.disk_exit_wall.is_some() {
                    s.restarted_in_gap = None;
                }
                if s.joined && s.store.readable(s.restarted_elapsed) {
                    s.unknown_state &= !s.store.has_state();
                    s.readable_since.get_or_insert(s.elapsed);
                }
            }
            RestartKiroscribe => {
                s.restarted_in_gap = hidden.then_some(s.elapsed);
                if s.joined {
                    // MTG-215。起動時刻と同じ状態は、ディスクから再取得できない。
                    for log in [&mut s.store, &mut s.shared] {
                        if log.disk_started_wall <= s.restarted_at {
                            log.started = None;
                        }
                        if log.disk_join_wall <= s.restarted_at {
                            log.join = None;
                        }
                        if log.not_started.map(|state| state.wall) <= s.restarted_at {
                            log.not_started = None;
                        }
                    }
                    // MTG-255・MTG-096。初回に共有期間が分からないときは専用ログを使う。
                    let log = if hidden { &s.shared } else { &s.store };
                    s.unknown_state = !log.has_state();
                    s.readable_since = log.readable(s.restarted_elapsed).then_some(s.elapsed);
                }
            }
            _ => {}
        }
        // MTG-092・MTG-052。再検索中はマイクの使用だけが開始の根拠になる。
        if s.joined && s.search_started.is_some() && !s.mic {
            s.readable_since = None;
        }
        if !s.hidden() {
            match op {
                PeerJoinWithoutState => s.peer_only = s.store.started.is_none(),
                Join | RestoreAndJoin | JoinAndRotate | Leave | LeaveWithCapture | PeerJoin
                | PeerLeave | RestartSlack | SilentRestart => s.peer_only = false,
                _ => {}
            }
        }
        // MTG-007・008・040。ログとマイクの候補は同じ会議として数える。
        if matches!(op, RestartKiroscribe) {
            s.candidate_since = None;
            s.mic_confirmed_since = None;
            s.last_detected = 0;
        }
        let search_mic =
            s.search_started.is_some() && (s.mic || matches!(op, TestMic | RestoreAndTestMic));
        if search_mic {
            s.mic_confirmed_since.get_or_insert(s.elapsed);
        } else if s.search_started.is_none()
            // MTG-007・MTG-090。4 秒の回にもマイクの使用が続かなければ、開始は確定しない。
            || s.mic_confirmed_since
                .is_some_and(|at| s.elapsed - at <= CONFIRM)
        {
            s.mic_confirmed_since = None;
        }
        let stale_mic = !s.joined
            && s.restarted_in_gap.is_some()
            && s.shared.readable(s.restarted_elapsed)
            && s.shared.has_state()
            && !s.shared.peer_left
            && matches!(op, TestMic | RestoreAndTestMic);
        if !s.hidden()
            && !s.joined
            && (had_store_exit || s.store.disk_exit_wall.is_some())
            && !matches!(op, TestMic | RestoreAndTestMic)
        {
            s.restarted_in_gap = None;
        }
        let mic_candidate = search_mic || restored_from_gap || stale_mic;
        if s.joined || mic_candidate {
            let since = *s.candidate_since.get_or_insert(s.elapsed);
            if matches!(op, Join | JoinAndRotate | RestoreAndJoin) {
                s.readable_since = Some(since);
            }
            s.last_detected = s.elapsed;
        } else {
            s.candidate_since = None;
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
    read_delay: Option<i64>,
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
            read_delay: None,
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
        if op == RestoreAndJoin {
            fs::rename(&hidden, &self.log).unwrap();
        }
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
            Restore | RestoreAndTestMic => fs::rename(hidden, &self.log).unwrap(),
            _ => {}
        }
        // MTG-094。参加の追記と次の読み取りの間にもログを切り替える。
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
        )
        .with_pid(s.restarted_elapsed.unwrap_or_default() as u32);
        let mut obs = Observation {
            at_ms: self.wall,
            mic_users: vec![MicUser {
                id: "slack.exe".into(),
                in_use: s.mic || matches!(op, TestMic | RestoreAndTestMic),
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
        let mic = slack_mic_in_use(&obs, None);
        let update = if let Some(delay) = self.read_delay {
            self.watcher
                .poll_snapshot(now, mic, Some(&[process]), active, || now.offset(delay))
        } else {
            self.watcher
                .poll_with_processes_live(now, mic, &[process], active)
        };
        obs.slack = Some(update.view);
        match self.tracker.observe_live(&obs, None, now) {
            Some(MeetingEvent::Started {
                app: MeetingApp::SlackHuddle,
                capture_only: false,
            }) => {
                assert!(s.joined, "未参加で開始 {s:?}");
                assert!(
                    s.candidate_since
                        .is_some_and(|at| s.elapsed - at >= CONFIRM),
                    "開始の確定前に録音 {s:?}"
                );
                assert!(!self.recording, "録音中に再開始 {s:?}");
                self.recording = true;
            }
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle)) => {
                assert!(!s.joined, "参加中に停止 {s:?}");
                assert!(
                    self.recording && s.elapsed - s.last_detected >= GRACE,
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
        if !s.joined && s.elapsed - s.last_detected >= GRACE {
            assert!(!self.recording, "最後の検出から20秒後も録音中 {s:?}");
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
    fn clock_rollback_near_restore(waits in 0..=10usize, offset in 0..1_000i64,
        end in prop::sample::select(vec![RestartSlack, Leave]),
        restore in prop::sample::select(vec![Restore, RestoreAndTestMic])) {
        // 復帰直前の確認間隔に、補正前の参加時刻が重なるようにする。
        let rollback = 10_000 + POLL * waits as i64 + offset;
        let mut actions = vec![Join, Hide, end, RestartKiroscribe, Back(rollback)];
        actions.extend(std::iter::repeat_n(Wait, waits));
        actions.push(restore);
        replay(&actions);
    }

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
// 返り値は、各操作の後のモデル。
fn replay_generated(actions: &[Action]) -> Vec<Model> {
    let mut model = Model::default();
    let mut states = Vec::new();
    for op in actions {
        assert!(
            Model::choices(&model).contains(op),
            "生成できない操作 {op:?}"
        );
        model = Model::apply(model, op);
        states.push(model.clone());
    }
    replay(actions);
    states
}

// MTG-007・MTG-089。マイクの使用が 4 秒の回に途切れたら開始は確定せず、ログの探索が続く。
#[test]
fn mic_interrupted_at_the_confirmation_poll_does_not_confirm() {
    let states = replay_generated(&[
        Hide,
        PeerJoin,
        SilentRestart,
        RestartKiroscribe,
        Restore,
        Join,
        Back(30_000),
        SilentRestart,
        Join,
        ToggleMic,
    ]);
    // 12 秒と 14 秒にマイクを使い、4 秒の回（16 秒）には使っていない。
    assert_eq!(states[7].mic_confirmed_since, None);
    assert!(states[8].search_started.is_some());
}

// MTG-008・MTG-095。消失が 20 秒に達する回に戻ったログは消失として扱わず、
// 最後の参加の確認から 20 秒後の停止を期限どおりと判定する。
#[test]
fn restore_at_the_end_of_the_missing_log_grace_keeps_the_deadline() {
    let states = replay_generated(&[
        Join,
        Leave,
        JoinAndRotate,
        Hide,
        Wait,
        Wait,
        SilentRestart,
        Back(3_000),
        Back(3_000),
        TestMic,
        Back(3_000),
        Wait,
        Back(600_000),
        RestoreAndTestMic,
        RestartSlack,
        TestMic,
    ]);
    assert_eq!(states[13].search_started, None);
}

// MTG-007・MTG-219。未参加の状態が残る共有ログの他者の参加は再開の起点にせず、
// 本人の参加を確かめた回から 4 秒で録音の再開を求める。
#[test]
fn peer_join_after_explicit_end_does_not_start_the_confirmation() {
    let states = replay_generated(&[
        JoinAndRotate,
        Leave,
        Join,
        Hide,
        Restore,
        Hide,
        Leave,
        RestoreAndJoin,
        Hide,
        PeerJoinWithoutState,
        RestartKiroscribe,
        Restore,
        Wait,
        Wait,
    ]);
    assert_eq!(states[10].readable_since, None);
    assert_eq!(states[11].readable_since, Some(24_000));
}

#[test]
fn leave_after_restore_with_lingering_capture() {
    replay_generated(&[Hide, Join, Restore, Wait, LeaveWithCapture]);
}

#[test]
fn peer_without_state_or_capture() {
    replay_generated(&[PeerJoinWithoutState]);
}

// MTG-084・MTG-230。Slack 起動後に時計が戻っても、その後の参加は単調時計で起動後と判定し録音が始まる。
#[test]
fn join_at_slack_start_boundary() {
    for rollback in [3_001, 3_000] {
        let mut pc = Desktop::new();
        let mut s = Model::default();
        for op in [RestartSlack, Back(3_000), Back(rollback), Join, Wait, Wait] {
            if matches!(op, Join) {
                assert!(Model::preconditions(&s, &op));
            }
            s = Model::apply(s, &op);
            pc.step(&s, op);
        }
        assert!(pc.recording, "rollback={rollback}");
    }
}

// MTG-214・MTG-231。時計の戻りが無い単一の区間では、起動と同時の参加は無効で、1ミリ秒後なら録音が始まる。
#[test]
fn join_at_slack_start_boundary_without_rollback() {
    for (offset_ms, expected) in [(0i64, false), (1, true)] {
        let root = TempDir::new().unwrap();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let store_log = local
            .join("Packages/91750D7E.Slack_abcd012345678")
            .join("LocalCache/Roaming/Slack/logs/default/webapp-console.log");
        let shared_log = roaming.join("Slack/logs/default/webapp-console.log");
        for path in [&store_log, &shared_log] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            ready(path, BASE - 60_000);
        }
        let mut watcher = SlackWatcher::with_roots(local, roaming);
        let mut tracker = MeetingTracker::default();
        let started_ms = BASE + 1_000;
        let processes = [SlackProcess::from_image_path(Some(STORE), Some(started_ms))];
        let mut recording = false;
        let mut poll = |elapsed: i64, mic: bool| {
            let wall = BASE + elapsed;
            let now = Moment::simulated(wall, elapsed);
            let mut obs = Observation {
                at_ms: wall,
                mic_users: vec![MicUser {
                    id: "slack.exe".into(),
                    in_use: mic,
                }],
                capture: Some(CaptureSignal {
                    opened: true,
                    complete: true,
                    sessions: if mic {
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
            let active = tracker.slack_capture_active_live(obs.capture.as_ref(), now);
            let view = watcher
                .poll_with_processes_live(now, slack_mic_in_use(&obs, None), &processes, active)
                .view;
            obs.slack = Some(view);
            match tracker.observe_live(&obs, None, now) {
                Some(MeetingEvent::Started { .. }) => recording = true,
                Some(MeetingEvent::Ended(_)) => recording = false,
                _ => {}
            }
            tracker.set_recording_app(recording.then_some(MeetingApp::SlackHuddle));
        };
        poll(2_000, false);
        let at = DateTime::from_timestamp_millis(started_ms + offset_ms)
            .unwrap()
            .with_timezone(&Local);
        let mut file = OpenOptions::new().append(true).open(&store_log).unwrap();
        for row in ["huddleState STARTED,", "sh_room_join,"] {
            writeln!(
                file,
                "[{}] info: [HUDDLES] {row}",
                at.format("%m/%d/%y, %H:%M:%S:%3f")
            )
            .unwrap();
        }
        for step in [4_000, 6_000, 8_000] {
            poll(step, true);
        }
        assert_eq!(recording, expected, "offset_ms={offset_ms}");
    }
}

// MTG-084・MTG-230。Slack 起動後の参加中に時計が30秒戻り他者が参加しても、録音が途切れない。
#[test]
fn peer_join_after_restart_and_rollback_keeps_recording() {
    replay_generated(&[RestartSlack, Join, Wait, Wait, Back(30_000), PeerJoin]);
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

// 時計が戻った後に退出を記録せず Slack を再起動しても、未参加で開始しない。
#[test]
fn silent_restart_after_rollback() {
    replay_generated(&[Join, Back(30_000), SilentRestart]);
}

// 時計が戻った後に別のログへ退出を記録しても、終了猶予内に停止する。
#[test]
fn leave_in_other_log_after_rollback() {
    replay_generated(&[Join, Back(30_000), Hide, Leave]);
}

// 時計が戻った後に Slack を再起動しても、開始済みの録音が止まる。
#[test]
fn silent_restart_while_recording_after_rollback() {
    replay_generated(&[Join, Wait, Back(30_000), SilentRestart]);
}

// ログ消失中の再起動と退出の後に、復帰した専用ログの古い参加で録音が始まらない。
#[test]
fn restore_after_restart_and_leave() {
    replay_generated(&[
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

// ログ消失中の再起動後に復帰し、録音セッションを残して退出しても開始しない。
#[test]
fn leave_with_capture_after_restart_in_gap() {
    replay_generated(&[Hide, RestartKiroscribe, Join, Restore, LeaveWithCapture]);
}

// ログ消失中の再起動後に復帰し、録音セッションを残して退出しても終了が遅れない。
#[test]
fn late_stop_after_restart_in_gap() {
    replay_generated(&[
        Hide,
        Join,
        RestartKiroscribe,
        Restore,
        Wait,
        LeaveWithCapture,
    ]);
}

// 専用ログに退出を書いた後、消失中に再起動しても録音が始まらない。
#[test]
fn restart_after_store_exit() {
    replay_generated(&[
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

// 前世代の共有ログだけに古い参加が残る状態で消失中に再起動しても録音が始まらない。
#[test]
fn restart_after_store_exit_with_rotated_shared_join() {
    replay_generated(&[
        Hide,
        JoinAndRotate,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        Wait,
        Wait,
    ]);
}

// 消失中の再起動で再開した録音も、退出後に復帰した専用ログの古い参加で延長しない。
#[test]
fn restore_after_recording_resumes() {
    replay_generated(&[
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

// 共有の参加より前に時計が戻っても、復帰時に参加が有効なままになる。
#[test]
fn rollback_before_restore() {
    replay_generated(&[Hide, Join, Back(30_000)]);
}

// 時計が戻ってログが復帰しても、参加中の録音が止まらない。
#[test]
fn rollback_before_restore_while_recording() {
    replay_generated(&[Hide, Join, Wait, Back(30_000)]);
}

// 再検索中に再び専用ログが消えても、復帰後に通常版の場所の参加で録音が始まる。
#[test]
fn second_gap_during_search() {
    replay_generated(&[Hide, Forward, Restore, RestartSlack, Hide, Join]);
}

// 再検索中に再び専用ログが消えても、復帰後に参加中の録音が止まらない。
#[test]
fn second_gap_during_search_while_recording() {
    replay_generated(&[Hide, Forward, Restore, RestartSlack, Hide, Join, Wait, Wait]);
}

// 2回の消失にまたがる他者の出入りでも録音が止まらない。
#[test]
fn peer_rejoins_during_second_gap() {
    replay_generated(&[Hide, Join, PeerLeave, Restore, Hide, PeerJoinWithoutState]);
}

// 専用ログが再び消えて時計が進んでも、聞くだけの参加が途切れない。
#[test]
fn forward_during_second_gap_without_mic() {
    replay_generated(&[Hide, Join, Restore, Hide, ToggleMic, Forward]);
}

// 時計が戻った後に別のログへ Slack の再起動が記録されても録音が止まる。
#[test]
fn restart_in_other_log_after_rollback() {
    replay_generated(&[Join, Hide, Back(30_000), RestartSlack]);
}

// 退出済みの記録を読んだ直後に再参加しても、新しい参加から 4 秒で確定する。
#[test]
fn rejoin_after_stale_start() {
    replay_generated(&[Hide, Join, Restore, Leave, Hide, RestartKiroscribe, Join]);
}

#[test]
fn peer_join_without_state_before_rotation() {
    replay_generated(&[
        Hide,
        PeerJoinWithoutState,
        RestartKiroscribe,
        Restore,
        JoinAndRotate,
        PeerJoin,
        LeaveWithCapture,
    ]);
}

#[test]
fn peer_join_without_state_before_store_exit() {
    replay_generated(&[
        Hide,
        PeerJoinWithoutState,
        RestartKiroscribe,
        Restore,
        Join,
        Wait,
        LeaveWithCapture,
    ]);
}

#[test]
fn mic_resumes_after_peer_leave_in_gap() {
    replay_generated(&[
        RestartSlack,
        Join,
        ToggleMic,
        Hide,
        RestartKiroscribe,
        PeerLeave,
        ToggleMic,
        Wait,
    ]);
}

#[test]
fn clock_correction_after_silent_restart() {
    replay_generated(&[
        Join,
        SilentRestart,
        Back(30_000),
        RestartKiroscribe,
        Forward,
    ]);
}

#[test]
fn ordered_exit_after_slack_restart() {
    replay_generated(&[RestartSlack, Join, Hide, Leave, RestartKiroscribe]);
}

#[test]
fn listen_after_search() {
    replay_generated(&[
        RestartSlack,
        Hide,
        RestartKiroscribe,
        Restore,
        Join,
        Wait,
        Wait,
        ToggleMic,
    ]);
}

#[test]
fn listen_in_second_gap_during_search() {
    replay_generated(&[
        RestartSlack,
        Hide,
        RestartKiroscribe,
        Restore,
        Join,
        Wait,
        Wait,
        Hide,
        ToggleMic,
        Wait,
    ]);
}

#[test]
fn same_launch_time_after_rollback() {
    replay_generated(&[
        RestartSlack,
        Join,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Wait,
        Back(30_000),
        SilentRestart,
    ]);
}

#[test]
fn restore_after_two_rollbacks() {
    replay_generated(&[
        Join,
        Hide,
        RestartSlack,
        Back(30_000),
        RestartKiroscribe,
        Back(30_000),
        Restore,
    ]);
}

#[test]
fn peer_join_before_switching_to_listen_only() {
    replay_generated(&[
        SilentRestart,
        Join,
        Hide,
        RestartKiroscribe,
        PeerJoinWithoutState,
        ToggleMic,
        Restore,
    ]);
}

#[test]
fn rotated_exit_is_missing_when_the_store_log_returns() {
    replay_generated(&[
        SilentRestart,
        Join,
        Hide,
        Leave,
        Rotate,
        Rotate,
        RestartKiroscribe,
        Restore,
    ]);
}

#[test]
fn shared_join_precedes_peer_without_state_at_restart() {
    replay_generated(&[
        Join,
        Leave,
        PeerJoin,
        Hide,
        Join,
        Restore,
        PeerJoinWithoutState,
        RestartKiroscribe,
    ]);
    replay_generated(&[
        JoinAndRotate,
        LeaveWithCapture,
        Hide,
        Join,
        Restore,
        RestartKiroscribe,
        PeerJoinWithoutState,
    ]);
}

#[test]
fn clock_correction_preserves_the_exit_during_a_gap() {
    replay_generated(&[
        SilentRestart,
        Back(30_000),
        RestartKiroscribe,
        Join,
        Hide,
        LeaveWithCapture,
    ]);
    replay_generated(&[
        Join,
        Wait,
        Back(30_000),
        Rotate,
        Wait,
        RestartKiroscribe,
        Hide,
        Back(600_000),
        Leave,
        Back(30_000),
        Back(30_000),
        PeerJoin,
        CaptureReadFailed,
        PeerLeave,
        PeerJoinWithoutState,
        PeerLeave,
        Back(600_000),
        TestMic,
        Restore,
    ]);
}

#[test]
fn only_reversed_records_still_on_disk_block_restart() {
    let mut model = Model::default();
    for op in [Join, Hide, Back(30_000), Leave, Rotate] {
        model = Model::apply(model, &op);
    }
    assert!(model.disk_order_inverted());
    model = Model::apply(model, &Rotate);
    assert!(!model.disk_order_inverted());
    let mut model = Model::default();
    for op in [RestartSlack, Back(3_000), Back(3_000), Join] {
        model = Model::apply(model, &op);
    }
    assert!(Model::preconditions(&model, &RestartKiroscribe));
}

#[test]
fn rollback_just_before_restore() {
    for end in [RestartSlack, Leave] {
        for (ms, waits) in [(10_500, 0), (30_000, 10)] {
            let mut actions = vec![Join, Hide, end, RestartKiroscribe, Back(ms)];
            actions.extend(std::iter::repeat_n(Wait, waits));
            actions.push(Restore);
            if ms == 30_000 {
                replay_generated(&actions);
            } else {
                replay(&actions);
            }
        }
    }
}

#[test]
fn rotated_join_before_restart_does_not_resume_after_restore() {
    replay_generated(&[
        Wait,
        JoinAndRotate,
        Hide,
        RestartSlack,
        RestartSlack,
        RestartKiroscribe,
        RestartKiroscribe,
        Wait,
        Wait,
        RestartSlack,
        Wait,
        PeerLeave,
        PeerJoinWithoutState,
        Wait,
        Back(30_000),
        PeerLeave,
        Restore,
    ]);
}

#[test]
fn startup_rows_straddle_future_threshold() {
    replay(&[Join, SilentRestart, Back(7_300), RestartKiroscribe, Forward]);
}

#[test]
fn shared_exit_before_rollback_and_restart() {
    replay_generated(&[Join, Hide, Leave, Back(30_000), RestartKiroscribe, Restore]);
    replay_generated(&[Join, Hide, Leave, Back(30_000), Restore, RestartKiroscribe]);
}

#[test]
fn listen_after_long_gap() {
    let mut actions = vec![Hide];
    actions.extend([Wait; 10]);
    actions.extend([Restore, Join, Wait, Wait, Hide, ToggleMic, Wait]);
    replay_generated(&actions);
}

#[test]
fn restart_with_delayed_first_read() {
    for delay in [0, 1] {
        let mut pc = Desktop::new();
        pc.read_delay = Some(delay);
        let mut s = Model::default();
        for op in [
            Join,
            Leave,
            PeerJoin,
            Hide,
            Join,
            Restore,
            PeerJoinWithoutState,
            RestartKiroscribe,
            Wait,
            Wait,
        ] {
            s = Model::apply(s, &op);
            pc.step(&s, op);
        }
        assert!(pc.recording);
    }
}

#[test]
fn peer_leave_after_state_at_launch() {
    replay_generated(&[
        RestartSlack,
        Back(3_000),
        Back(3_000),
        Join,
        RestartKiroscribe,
        PeerLeave,
    ]);
}

#[test]
fn listening_after_restart_with_a_future_launch() {
    replay(&[
        Rotate,
        PeerLeave,
        Join,
        PeerLeave,
        Leave,
        Hide,
        Back(7_400),
        RestartSlack,
        PeerJoin,
        Join,
        Leave,
        Back(30_000),
        Back(7_400),
        RestartKiroscribe,
        Back(4_100),
        Wait,
        PeerLeave,
        Join,
        Rotate,
        Wait,
        PeerLeave,
        ToggleMic,
        PeerJoinWithoutState,
    ]);
}

#[test]
fn exit_during_search_after_rollback() {
    replay_generated(&[
        RestartSlack,
        Join,
        LeaveWithCapture,
        Join,
        Leave,
        Hide,
        RestartKiroscribe,
        Restore,
        Join,
        Back(30_000),
        PeerLeave,
        LeaveWithCapture,
    ]);
}

#[test]
fn exit_after_rejoining_in_a_restored_log() {
    replay_generated(&[
        RestartSlack,
        Hide,
        RestartKiroscribe,
        Back(600_000),
        Restore,
        Join,
        PeerLeave,
        Wait,
        LeaveWithCapture,
    ]);
}

#[test]
fn relaunch_before_rotated_file_returns() {
    replay_generated(&[
        Join,
        SilentRestart,
        CaptureReadFailed,
        CaptureReadFailed,
        SilentRestart,
        Rotate,
        Hide,
        CaptureReadFailed,
        PeerLeave,
        Back(30_000),
        RestartKiroscribe,
        SilentRestart,
        CaptureReadFailed,
        Wait,
        PeerLeave,
    ]);
}

#[test]
fn shared_join_after_store_exit_in_initial_files() {
    replay_generated(&[
        JoinAndRotate,
        Leave,
        JoinAndRotate,
        Leave,
        Wait,
        Wait,
        CaptureReadFailed,
        Forward,
        RestartKiroscribe,
        Hide,
        Join,
        PeerLeave,
        Back(30_000),
        CaptureReadFailed,
        ToggleMic,
        Wait,
        Back(30_000),
        RestartKiroscribe,
    ]);
}

#[test]
fn mic_confirmation_continues_across_shared_rotation() {
    let mut pc = Desktop::new();
    let mut s = Model::default();
    for op in [
        PeerJoin,
        PeerJoin,
        Hide,
        SilentRestart,
        SilentRestart,
        Back(3_000),
        Back(5_800),
        PeerJoinWithoutState,
        Rotate,
        Join,
        Back(5_800),
        Back(600_000),
        PeerJoinWithoutState,
        Back(600_000),
        PeerLeave,
        Back(7_400),
        Wait,
        RestartKiroscribe,
        Forward,
        Rotate,
        Back(5_800),
        SilentRestart,
        Wait,
        Back(4_100),
    ] {
        s = Model::apply(s, &op);
        pc.step(&s, op);
        if s.elapsed == 40_000 {
            assert!(pc.recording);
        }
    }
    Desktop::teardown(pc, s);
}

#[test]
fn peer_leave_after_restart_does_not_revive_an_absent_join() {
    replay(&[
        RestartKiroscribe,
        JoinAndRotate,
        Back(3_000),
        Wait,
        Leave,
        Join,
        ToggleMic,
        Hide,
        SilentRestart,
        Back(7_400),
        Back(7_400),
        RestartKiroscribe,
        PeerLeave,
        Wait,
    ]);
}

fn replay_with_delay(actions: &[Action], delay: i64) {
    let mut pc = Desktop::new();
    pc.read_delay = Some(delay);
    let mut s = Model::default();
    for &op in actions {
        s = Model::apply(s, &op);
        pc.step(&s, op);
    }
    Desktop::teardown(pc, s);
}

#[test]
fn restored_rows_keep_their_original_clock() {
    for prefix in [vec![], vec![Hide, Restore]] {
        let mut actions = prefix;
        actions.extend([Join, SilentRestart, Back(3_000), Hide]);
        actions.extend([Wait; 10]);
        actions.extend([PeerLeave, Restore]);
        replay_generated(&actions);
        actions.remove(actions.len() - 2);
        actions.extend([Wait; 35]);
        replay_generated(&actions);
    }
}

#[test]
fn restored_rows_before_launch_during_first_read() {
    for delay in [80, 1, 10, 11, 12] {
        replay_with_delay(
            &[Join, SilentRestart, Back(7_010), RestartKiroscribe],
            delay,
        );
    }
}

#[test]
fn restored_rows_after_shared_exit_and_peer_join() {
    for repeat in [false, true] {
        let mut actions = vec![Join, Leave, Back(30_000), Join];
        if repeat {
            actions.extend([Hide, Restore]);
        }
        actions.extend([
            Hide,
            Leave,
            PeerJoinWithoutState,
            RestartKiroscribe,
            Restore,
        ]);
        replay_generated(&actions);
    }
}

#[test]
fn restored_rows_with_join_after_launch() {
    for restart in [SilentRestart, RestartSlack] {
        replay_with_delay(
            &[
                Hide,
                RestartKiroscribe,
                Back(30_000),
                restart,
                RestoreAndJoin,
            ],
            80,
        );
    }
}

#[test]
fn restored_rows_with_rejoin_before_listening() {
    replay_with_delay(
        &[
            Hide,
            RestartKiroscribe,
            Back(30_000),
            Join,
            Leave,
            RestoreAndJoin,
            Wait,
            Wait,
            ToggleMic,
        ],
        80,
    );
}

#[test]
fn mic_test_before_join_after_restart() {
    replay_generated(&[
        RestartSlack,
        Back(30_000),
        Join,
        Leave,
        Hide,
        PeerLeave,
        RestartKiroscribe,
        TestMic,
        JoinAndRotate,
        Rotate,
    ]);
    replay_generated(&[
        SilentRestart,
        Hide,
        Back(30_000),
        PeerJoin,
        RestartKiroscribe,
        TestMic,
        JoinAndRotate,
        Back(3_000),
    ]);
}

#[test]
fn mic_test_at_the_end_of_the_missing_log_grace() {
    replay_generated(&[
        JoinAndRotate,
        Hide,
        Wait,
        Wait,
        Wait,
        SilentRestart,
        Forward,
        Back(3_000),
        Forward,
        Wait,
        Wait,
        TestMic,
    ]);
}

#[test]
fn restored_rows_in_first_interval_after_restart() {
    replay_generated(&[
        Back(600_000),
        PeerJoin,
        SilentRestart,
        Hide,
        Back(600_000),
        RestartKiroscribe,
        RestoreAndJoin,
    ]);
    replay_generated(&[
        Join,
        Hide,
        LeaveWithCapture,
        Back(30_000),
        RestartKiroscribe,
        RestoreAndJoin,
        ToggleMic,
    ]);
}

#[test]
fn join_written_after_an_older_state_in_the_same_file() {
    replay_generated(&[
        PeerJoin,
        Hide,
        Join,
        Back(30_000),
        Restore,
        PeerJoinWithoutState,
        RestartKiroscribe,
        CaptureReadFailed,
    ]);
}

#[test]
fn shared_exit_ends_store_join_without_state_after_rotation() {
    replay_generated(&[
        JoinAndRotate,
        Rotate,
        PeerJoinWithoutState,
        RestartKiroscribe,
        Hide,
        LeaveWithCapture,
    ]);
}

#[test]
fn restored_exit_does_not_end_a_shared_join_after_peer_leave() {
    replay_generated(&[
        RestartSlack,
        Hide,
        Join,
        RestartKiroscribe,
        CaptureReadFailed,
        Rotate,
        Rotate,
        SilentRestart,
        Rotate,
        Join,
        RestartKiroscribe,
        ToggleMic,
        Back(30_000),
        PeerLeave,
    ]);
}

#[test]
fn restored_join_without_state_after_historical_exit() {
    replay_generated(&[
        Join,
        Hide,
        LeaveWithCapture,
        Restore,
        JoinAndRotate,
        Back(600_000),
        PeerJoinWithoutState,
        Rotate,
        Hide,
        RestartKiroscribe,
        ToggleMic,
    ]);
}

#[test]
fn restore_with_mic_test_after_rollback() {
    for actions in [
        vec![
            Join,
            Hide,
            Leave,
            RestartKiroscribe,
            Back(10_500),
            RestoreAndTestMic,
        ],
        vec![
            Join,
            Hide,
            RestartSlack,
            RestartKiroscribe,
            Back(10_500),
            RestoreAndTestMic,
        ],
        vec![
            Join,
            SilentRestart,
            Hide,
            RestartKiroscribe,
            Back(10_500),
            RestoreAndTestMic,
        ],
        vec![
            Join,
            Hide,
            Leave,
            Back(10_000),
            RestartKiroscribe,
            RestoreAndTestMic,
        ],
        vec![
            SilentRestart,
            Join,
            Hide,
            Leave,
            Rotate,
            Rotate,
            RestartKiroscribe,
            Back(14_500),
            RestoreAndTestMic,
        ],
    ] {
        replay_with_delay(&actions, 80);
        replay(&actions);
    }
    let mut double_gap = vec![
        Join,
        Hide,
        Leave,
        Restore,
        Hide,
        RestartKiroscribe,
        Back(30_000),
    ];
    double_gap.extend([Wait; 8]);
    double_gap.push(RestoreAndTestMic);
    replay_generated(&double_gap);
    replay_with_delay(&double_gap, 80);
}

#[test]
fn restore_and_join_after_rollback_confirms_in_four_seconds() {
    for actions in [
        vec![
            Join,
            Hide,
            Leave,
            RestartKiroscribe,
            Back(10_500),
            RestoreAndJoin,
            Wait,
            Wait,
        ],
        vec![
            Join,
            Hide,
            Leave,
            RestartKiroscribe,
            Back(10_500),
            RestoreAndJoin,
            ToggleMic,
            Wait,
        ],
    ] {
        replay_with_delay(&actions, 80);
    }
}

#[test]
fn invalid_utf8_prefix_before_initial_rows() {
    let mut pc = Desktop::new();
    pc.read_delay = Some(80);
    let mut file = OpenOptions::new().append(true).open(&pc.log).unwrap();
    file.write_all(&[0xFF; 40]).unwrap();
    writeln!(file).unwrap();
    drop(file);
    let mut s = Model::default();
    for op in [Join, SilentRestart, Back(7_010), RestartKiroscribe] {
        s = Model::apply(s, &op);
        pc.step(&s, op);
    }
    Desktop::teardown(pc, s);
}

#[test]
fn stale_shared_join_boundaries_in_recording_model() {
    // 消失中の再起動後に他者の参加行だけが増えても録音を始めない。
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        PeerJoinWithoutState,
        Wait,
        Wait,
    ]);
    // 終了が切り替わって消えた専用ログが戻っても、音声未使用なら録音を始めない。
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Rotate,
        Rotate,
        Hide,
        RestartKiroscribe,
        Restore,
        Wait,
        Wait,
    ]);
    // 単発のマイク確認の後に待機すれば録音を始めず、直後に再参加すればマイク確認から 4 秒で確定する。
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        TestMic,
        Wait,
        Wait,
    ]);
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        TestMic,
        Join,
        Wait,
    ]);
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        RestoreAndTestMic,
        Join,
        Wait,
    ]);
    // 専用ログの復帰直後にマイクの確認を続けても、古い共有参加の制限が不要な場合は生成・再生できる。
    replay_generated(&[
        Join,
        Hide,
        Leave,
        RestartKiroscribe,
        RestoreAndTestMic,
        TestMic,
        Wait,
        Wait,
    ]);
}

// 古い共有参加が残る場合でも、4秒の確定前までは連続したマイク確認を生成・再生できる。
#[test]
fn restore_and_retest_mic_with_stale_shared_join() {
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        RestoreAndTestMic,
        TestMic,
        Wait,
        Wait,
    ]);
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        RestoreAndTestMic,
        TestMic,
        Join,
    ]);
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        TestMic,
        TestMic,
        Wait,
        Wait,
    ]);
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        TestMic,
        RestoreAndTestMic,
        Wait,
        Wait,
    ]);
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        PeerLeave,
        TestMic,
        Join,
        Wait,
    ]);
}

// MTG-290。他者の退出の後に状態の行の無い参加が追記されたら、古い共有参加はマイクの確認から
// 4秒で開始が確定する。
#[test]
fn peer_join_without_state_after_peer_leave_confirms_stale_shared_join() {
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        PeerLeave,
        PeerJoinWithoutState,
        TestMic,
        Join,
        Wait,
    ]);
}

// 同じ状況でも、4秒の確定前までは連続したマイク確認を生成・再生できる。
#[test]
fn retest_mic_after_peer_join_without_state_following_peer_leave() {
    replay_generated(&[
        Hide,
        Join,
        Restore,
        Leave,
        Hide,
        RestartKiroscribe,
        PeerLeave,
        PeerJoinWithoutState,
        TestMic,
        TestMic,
    ]);
}

// MTG-292。専用ログに他者の退出と状態の行の無い他者の参加が残る場合は、
// 復帰直後のマイクの確認から4秒で開始が確定する。
#[test]
fn restored_store_log_with_peer_join_after_peer_leave_confirms_from_mic_test() {
    replay_generated(&[
        Join,
        Hide,
        Leave,
        Restore,
        PeerLeave,
        PeerJoinWithoutState,
        Hide,
        RestartKiroscribe,
        RestoreAndTestMic,
        Join,
        Wait,
    ]);
}
