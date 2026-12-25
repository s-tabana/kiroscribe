//! Slack のデスクトップ版のログを読み、ハドルへの参加を判定する。
//!
//! ログは 2 秒ごとに開き、前回の続きから最後の改行まで読んで、すぐ閉じる。
//! 開いているあいだは、読み取り・書き込み・削除を共有し、Slack がファイルを回すのを妨げない。
//! 行から残すのは、参加と退出の別、`huddleState` の状態の名前、行の時刻だけ。
//! チームやチャンネルの ID、参加者の数、ほかの行は、読んだらすぐ捨てる。
//! `huddleState` の状態の名前は、参加中の判定に使う（退出の行のあとと、マイクへの切り替えを含む）。

use crate::meetings::{DEFAULT_END_GRACE_MS, DEFAULT_START_CONFIRM_MS};
use crate::time::Moment;
use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 動いている Slack の場所以外で、ログを探す間隔（ミリ秒）。
/// 読めるログが無い間は、すべての場所をこの間隔で探す。
pub const SEARCH_INTERVAL_MS: i64 = 60_000;
/// 参加中でないのに Slack がマイクを使い続けたら、マイクの使用で判定するまでの時間（ミリ秒）。
pub const MIC_FALLBACK_MS: i64 = 60_000;
/// ログのファイルが一時的に見つからなくなってから、参加の状態を消すまでの猶予（ミリ秒）。
pub const MISSING_GRACE_MS: i64 = 20_000;
/// 会議の開始が確定した後の、参加中かマイクの使用中になった時刻。時計が戻っても、確定済みのままにする。
const START_CONFIRMED: i64 = i64::MIN;
/// 単調時計と PC の時計の差がこの値を超えたら、時計の変更とみなす（ミリ秒）。
const CLOCK_JUMP_THRESHOLD_MS: u64 = 500;
/// 単調時計を渡さない呼び出しで時計が戻ったときに補う 1 回の調査間隔（ミリ秒）。
const DEFAULT_POLL_STEP_MS: i64 = 2_000;

const LOG_FILE_NAME: &str = "webapp-console.log";
const ROTATED_FILE_NAME: &str = "webapp-console1.log";
const STORE_PACKAGE: &str = "91750D7E.Slack";
const MSIX_PACKAGE: &str = "com.tinyspeck.slackdesktop";

/// ログの行から残す種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackLineKind {
    /// `sh_room_join,`
    Join,
    /// `sh_room_leave,`
    Leave,
    /// `huddleState` の行。状態の名前は、参加中の判定に使う。
    HuddleState,
}

impl SlackLineKind {
    pub fn name(self) -> &'static str {
        match self {
            SlackLineKind::Join => "join",
            SlackLineKind::Leave => "leave",
            SlackLineKind::HuddleState => "huddleState",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "join" => Some(Self::Join),
            "leave" => Some(Self::Leave),
            "huddleState" => Some(Self::HuddleState),
            _ => None,
        }
    }
}

/// 残した 1 行。本文は持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackKept {
    pub kind: SlackLineKind,
    /// 行の先頭の時刻。`[MM/DD/YY, HH:MM:SS:mmm]`。無い行では `None`。
    pub at_text: Option<String>,
}

/// ログで判定しているか、マイクの使用で判定しているか。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlackMode {
    #[default]
    Log,
    Microphone,
}

impl SlackMode {
    pub fn name(self) -> &'static str {
        match self {
            SlackMode::Log => "log",
            SlackMode::Microphone => "microphone",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "log" => Some(Self::Log),
            "microphone" => Some(Self::Microphone),
            _ => None,
        }
    }
}

/// マイクの使用へ切り替えた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackFallbackReason {
    /// ログが見つからない。
    NotFound,
    /// ログはあるが、対応する Slack の起動時刻を確認できない。
    StartUnavailable,
    /// 参加か退出の行の先頭が、時刻の形に合わない。
    BadTimestamp,
    /// 参加中でないのに、Slack がマイクを 60 秒続けて使っている。
    MicWhileIdle,
}

impl SlackFallbackReason {
    pub fn name(self) -> &'static str {
        match self {
            SlackFallbackReason::NotFound => "notFound",
            SlackFallbackReason::StartUnavailable => "startUnavailable",
            SlackFallbackReason::BadTimestamp => "badTimestamp",
            SlackFallbackReason::MicWhileIdle => "micWhileIdle",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "notFound" => Some(Self::NotFound),
            "startUnavailable" => Some(Self::StartUnavailable),
            "badTimestamp" => Some(Self::BadTimestamp),
            "micWhileIdle" => Some(Self::MicWhileIdle),
            _ => None,
        }
    }
}

/// 1 回の読み取りで分かった、Slack の様子。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlackView {
    pub mode: SlackMode,
    pub reason: Option<SlackFallbackReason>,
    /// 最後の参加または退出。`huddleState` では置き換えない。参加中に保留している退出は含まない。
    pub room: Option<SlackKept>,
    /// 直近に残した行（参加、退出、`huddleState` のどれか）。
    pub last_line: Option<SlackKept>,
    /// 直近の `huddleState` の状態の名前。
    pub huddle_state: Option<String>,
    /// 参加の行の時刻より前から、`slack.exe` が動いている。
    pub slack_running_before_join: bool,
    /// 参加中の専用ログを外した後もハドルが続いている。
    pub removed_huddle: bool,
}

impl SlackView {
    /// ログの参加または退出。`running_before_join` は、参加の行の時刻より前から slack.exe が動いているか。
    pub fn log_room(kind: SlackLineKind, at_text: &str, running_before_join: bool) -> Self {
        let kept = SlackKept {
            kind,
            at_text: Some(at_text.to_string()),
        };
        Self {
            room: Some(kept.clone()),
            last_line: Some(kept),
            slack_running_before_join: running_before_join,
            ..Self::default()
        }
    }

    /// `huddleState` の状態の名前を設定する。
    pub fn with_huddle_state(mut self, state: impl Into<String>) -> Self {
        self.huddle_state = Some(state.into());
        self
    }

    /// ログが見つからないため、マイクの使用で判定する。
    pub fn microphone(reason: SlackFallbackReason) -> Self {
        Self {
            mode: SlackMode::Microphone,
            reason: Some(reason),
            ..Self::default()
        }
    }

    /// 参加の行には `STARTED` か、状態が未取得のときの録音セッションが必要。
    /// 退出の行の後も、両方を確認できる間は参加中とする。
    pub fn in_huddle_with_capture(&self, slack_capture_active: bool) -> bool {
        if self.mode != SlackMode::Log || !self.slack_running_before_join {
            return false;
        }
        match self.room.as_ref().map(|line| line.kind) {
            Some(SlackLineKind::Join) => match self.huddle_state.as_deref() {
                Some("STARTED") => true,
                Some(_) => false,
                None => slack_capture_active,
            },
            Some(SlackLineKind::Leave) => {
                slack_capture_active && self.huddle_state.as_deref() == Some("STARTED")
            }
            _ => false,
        }
    }

    pub fn uses_microphone(&self) -> bool {
        self.mode == SlackMode::Microphone
    }

    pub fn mode_name(&self) -> &'static str {
        self.mode.name()
    }

    pub fn reason_name(&self) -> Option<&'static str> {
        self.reason.map(SlackFallbackReason::name)
    }
}

/// デバッグ用のログに残せる Slack の場所の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SlackLogLocation {
    Store,
    Msix,
    Regular,
}

/// 1 回分の読み取りの結果。判定方法やログの場所が変わった回だけ、その変更を返す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackUpdate {
    pub view: SlackView,
    pub switched_to_microphone: Option<SlackFallbackReason>,
    pub returned_to_log: bool,
    /// 判定の様子に出すログの場所が変わった回の、変わった後の種類。
    pub switched_log_location: Option<SlackLogLocation>,
}

/// 実行ファイルのパスから判定したインストール先と起動時刻。
#[derive(Default, Clone, PartialEq)]
pub struct SlackProcess {
    pid: u32,
    install: Option<SlackInstall>,
    started_ms: Option<i64>,
}

impl SlackProcess {
    /// 実行ファイルのパスをインストール先に変換し、起動時刻（UNIX ミリ秒）と合わせる。
    pub fn from_image_path(path: Option<&str>, started_ms: Option<i64>) -> Self {
        Self {
            pid: 0,
            install: path.map(SlackInstall::from_image_path),
            started_ms,
        }
    }

    /// 起動時刻が同じプロセスを識別する。
    pub fn with_pid(mut self, pid: u32) -> Self {
        self.pid = pid;
        self
    }

    #[cfg(any(feature = "e2e", test))]
    pub fn simulated(started_ms: i64) -> Self {
        Self {
            pid: 0,
            install: None,
            started_ms: Some(started_ms),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum SlackInstall {
    /// パッケージ ファミリ名の発行元 ID。版やアーキテクチャが変わっても同じログを使う。
    Store(String),
    Msix(String),
    /// パッケージに含まれない実行ファイル。`%APPDATA%\Slack` のログに対応する。
    Regular,
}

impl SlackInstall {
    fn from_package_folder(folder: &str) -> Option<Self> {
        let (name, rest) = folder.split_once('_')?;
        let publisher = rest.rsplit('_').next()?;
        if name.eq_ignore_ascii_case(STORE_PACKAGE) {
            Some(Self::Store(publisher.to_ascii_lowercase()))
        } else if name.eq_ignore_ascii_case(MSIX_PACKAGE) {
            Some(Self::Msix(publisher.to_ascii_lowercase()))
        } else {
            None
        }
    }

    fn dedicated_log(&self, packages: &Path) -> Option<PathBuf> {
        let (package, publisher) = match self {
            Self::Store(publisher) => (STORE_PACKAGE, publisher),
            Self::Msix(publisher) => (MSIX_PACKAGE, publisher),
            Self::Regular => return None,
        };
        let family = packages.join(format!("{package}_{publisher}"));
        Some(package_log(&family))
    }

    fn from_image_path(path: &str) -> Self {
        // パッケージのインストール先は Name_Version_Architecture_ResourceId_PublisherId の形式。
        path.rsplit(['\\', '/'])
            .skip(1)
            .filter(|folder| folder.bytes().filter(|&byte| byte == b'_').count() == 4)
            .find_map(Self::from_package_folder)
            .unwrap_or(Self::Regular)
    }

    fn location(&self) -> SlackLogLocation {
        match self {
            Self::Store(_) => SlackLogLocation::Store,
            Self::Msix(_) => SlackLogLocation::Msix,
            Self::Regular => SlackLogLocation::Regular,
        }
    }
}

#[derive(Clone)]
enum LogRoots {
    /// `%LOCALAPPDATA%` と `%APPDATA%`。
    System {
        local_app_data: PathBuf,
        app_data: PathBuf,
    },
    /// このフォルダの `webapp-console.log` だけを読む（E2E の作業フォルダ）。
    Directory(PathBuf),
}

/// 1 つの場所のログと、そこから読んだ参加の状態。ほかの場所のログとは独立に読む。
#[derive(Default)]
struct SlackLog {
    path: PathBuf,
    install: Option<SlackInstall>,
    /// 最後に読んだファイルの識別。`None` は、まだ読んでいない。
    identity: Option<FileId>,
    /// 切り替わる前のファイルの識別。別の場所に移った場合も照合する。
    previous: Option<FileId>,
    /// 通常版の場所から移ったファイルで読んだ行か。
    moved_state: bool,
    moved_join: bool,
    offset: u64,
    /// 最後に新しい行が書かれた時刻（単調時計）。初めて読んだ回は、ファイルの更新の時刻を使う。
    updated_ms: Option<i64>,
    /// 更新時刻を取得した回。内容に変更がない間は更新しない。
    updated_read_ticks: i64,
    /// 動いている Slack が書いていたことがあるか。`None` は、Slack が動いている間に確かめていない。
    used: Option<bool>,
    /// ログでの判定に戻った後の参加か退出の行に、先頭が時刻の形に合わないものがある。
    malformed: bool,
    /// ファイルが最初に見つからなくなった時刻（単調時計）。
    missing_since_ms: Option<i64>,
    last_seen_ms: i64,
    /// 単調時計の値が 0 の回に存在を確認済みか。
    seen_at_zero: bool,
    /// 通常版の場所では起動時の最後の終了、専用ログでは反映を待つ終了の時刻。
    startup_end: Option<i64>,
    room: Option<SlackKept>,
    /// 参加中に読んだ、自分の退出かほかの人の退出かが分からない行。参加中でなくなったら `room` にする。
    pending_leave: Option<SlackKept>,
    last_line: Option<SlackKept>,
    huddle_state: Option<String>,
    /// 直近の状態の行の時刻（UNIX ミリ秒）。時刻の無い行では `None`。
    state_at_ms: Option<i64>,
    /// 直近の状態の行の単調時刻。
    state_ticks: Option<i64>,
    /// 直近の状態の行を読んだ回の単調時刻。
    state_read_ticks: Option<i64>,
    /// 監視を開始した回に読んだ状態か。
    initial_state: bool,
    /// 終了を反映した状態は、時計が戻っても共有の行に戻さない。
    local_state: bool,
    store_end: bool,
    /// `STARTED` 以外の、終了を示す `huddleState` の行。反映を待つ間は保持する。
    ended: Option<EndedState>,
    /// 最後に受けた参加の行の時刻（UNIX ミリ秒）。退出では消さない。
    join_at_ms: Option<i64>,
    /// 最後に受けた参加の行の単調時刻。
    join_ticks: Option<i64>,
    /// 最後に受けた参加の行を読んだ回の単調時刻。
    join_read_ticks: Option<i64>,
    /// 監視開始時にファイルにあった参加か。
    initial_join: bool,
    /// 復帰時の音声使用で追記扱いした状態行の、元の換算結果。開始確定前に音声が途切れたら戻す。
    return_state: Option<(FileId, ReadStamp)>,
    /// 復帰時の音声使用で追記扱いした参加行の、元の換算結果。開始確定前に音声が途切れたら戻す。
    return_join: Option<(FileId, ReadStamp)>,
    /// 復帰時の仮換算で共有期間を閉じた回の単調時刻。
    return_period_until: Option<i64>,
    slack_running_before_join: bool,
    /// 直近の `huddleState` の行の時刻より前から `slack.exe` が動いているか（時刻の無い行では真）。
    slack_running_before_huddle_state: bool,
    /// 専用ログ消失中の起動時に読んだ共有ログの参加が、開始確定まで音声使用を待っているか。
    awaiting_startup_gap_audio: bool,
    /// 専用ログ消失中の起動時に読んだ共有ログの参加が、音声使用で開始確定済みか。
    startup_gap_confirmed: bool,
}

impl SlackLog {
    fn at(path: PathBuf, install: Option<SlackInstall>) -> Option<Self> {
        path.is_file().then(|| Self {
            path,
            install,
            ..Self::default()
        })
    }

    fn join_observed(&self, startup: i64) -> Option<i64> {
        if self.initial_join {
            Some(startup)
        } else {
            self.join_read_ticks
        }
    }

    fn package(&self) -> Option<&SlackInstall> {
        self.install
            .as_ref()
            .filter(|i| **i != SlackInstall::Regular)
    }

    fn view(&self) -> SlackView {
        SlackView {
            room: self
                .room
                .clone()
                .filter(|_| !self.awaiting_startup_gap_audio),
            last_line: self.last_line.clone(),
            huddle_state: self
                .huddle_state
                .clone()
                .filter(|_| self.slack_running_before_huddle_state),
            slack_running_before_join: self.slack_running_before_join,
            ..SlackView::default()
        }
    }

    /// Slack が動いていないときに、ログがある根拠にするか。使っていないと確かめたログは除く。
    fn is_evidence(&self) -> bool {
        self.used != Some(false)
    }

    /// `huddleState` が未取得で、録音セッションから参加中とみなしているか。
    fn in_huddle_by_capture(&self, slack_capture_active: bool) -> bool {
        let view = self.view();
        view.huddle_state.is_none() && view.in_huddle_with_capture(slack_capture_active)
    }
}

/// 参加中でないことを示す `huddleState` の行。
struct EndedState {
    at_ms: i64,
    at_ticks: i64,
    /// 行を読んだ回の単調時刻。
    read_ticks: i64,
    /// 行を読んだ回の、書ける Slack の最も早い起動時刻（単調時計）。その Slack の終了後も保持する。
    launched_ticks: Option<i64>,
    /// 終了の行を読んだときに書き手を特定できた Store 版。
    store: Option<SlackInstall>,
    /// 起動時の初回読み取りではなく、監視中に新しく読んだ終了の行か。
    live: bool,
}

fn clock_changed(start: Moment, end: Moment) -> bool {
    let expected = start.wall_ms.saturating_add(end.since(start));
    end.wall_ms.abs_diff(expected) > CLOCK_JUMP_THRESHOLD_MS
}

fn is_future_tick(ticks: i64, read: i64) -> bool {
    ticks.saturating_sub(read) > CLOCK_JUMP_THRESHOLD_MS as i64
}

/// `later` が `earlier` より後の行かを判定する。
/// 起動前の時計の戻りで未来に写った行は、起動後に監視中に書かれた行より前とみなす。
fn is_later_row(
    earlier_ticks: i64,
    earlier_read: Option<i64>,
    later_ticks: i64,
    later_read: i64,
    startup_ticks: i64,
) -> bool {
    if earlier_read == Some(startup_ticks) && later_read == startup_ticks {
        return later_ticks > earlier_ticks;
    }
    let earlier_future = earlier_read.is_some_and(|r| is_future_tick(earlier_ticks, r));
    let later_future = is_future_tick(later_ticks, later_read);
    match (earlier_future, later_future) {
        (false, true) => earlier_ticks <= startup_ticks || earlier_read == Some(startup_ticks),
        (true, false) => later_ticks > startup_ticks,
        _ => later_ticks > earlier_ticks,
    }
}

/// PC の時計と単調時計の対応区間。時計が大きく変わると新しい区間を追加する。
#[derive(Clone, Copy)]
struct ClockEpoch {
    /// この区間が始まる直前の単調時刻（最初の区間は `i64::MIN`）。
    start_ticks: i64,
    /// 区間内の換算基準。単調時刻は直前の区間の上限にも使う。
    first: Moment,
    /// この区間での最新の確認時刻。
    end: Moment,
}

impl ClockEpoch {
    fn map(&self, wall_ms: i64) -> i64 {
        self.first
            .ticks
            .saturating_add(wall_ms.saturating_sub(self.first.wall_ms))
    }
}

/// 専用のログが無いパッケージ版が、通常版の場所のログに書けた期間。
///
/// この期間の行は、通常版とパッケージ版のどちらも書けた共有の行とみなす。
/// 専用のログが消えて戻っても、それまでの期間は変えない。
struct SharedPeriod {
    package: SlackInstall,
    /// 消失前の最後の確認時刻（単調時計）。初回の発見前は `i64::MIN`。
    from_ms: i64,
    /// 専用のログの最初の行の時刻か、見つけた時刻（単調時計）。見つかるまでは `i64::MAX`。
    until_ms: i64,
    /// 開いている期間中に専用ログが無いことを最後に確かめた時刻（単調時計）。
    last_absent_ms: i64,
    /// 専用ログの消失によって開いた期間か（起動時点で専用ログのフォルダだけがあった場合を含む）。
    gap: bool,
    /// 専用のログを、ほかに読めるログが無いときに見つけた（Kiroscribe の起動時を含む）。
    /// いつからあったログかは分からない。
    uncertain: bool,
}

impl SharedPeriod {
    fn open(package: &SlackInstall, from_ms: i64, absent_ms: i64, gap: bool) -> Self {
        Self {
            package: package.clone(),
            from_ms,
            until_ms: i64::MAX,
            last_absent_ms: absent_ms,
            gap,
            uncertain: false,
        }
    }

    fn absent_window(&self, startup: i64) -> Option<(i64, i64)> {
        let start = self.from_ms.max(startup);
        (self.gap && start < self.last_absent_ms).then_some((start, self.last_absent_ms))
    }

    fn is_open(&self, package: &SlackInstall) -> bool {
        self.package == *package && self.until_ms == i64::MAX
    }
}

/// 参加か状態の行。共有の期間と起動時刻は、ログの発見や Slack の再起動を反映して毎回調べる。
#[derive(Clone, Copy)]
struct LogRow<'a> {
    log: &'a SlackLog,
    at_ticks: i64,
    read_ticks: Option<i64>,
    watcher: &'a SlackWatcher,
    local: bool,
    moved: bool,
}

impl LogRow<'_> {
    fn period(&self, other: Option<&SlackInstall>) -> Option<&SharedPeriod> {
        let owner = self.log.install.as_ref()?;
        self.watcher.shared_periods.iter().rfind(|period| {
            let pair = [&SlackInstall::Regular, &period.package];
            // 起動前の行が未来に見えても、専用ログの初回発見より前の行として扱う。
            let at = match self.read_ticks {
                Some(r)
                    if is_future_tick(self.at_ticks, r)
                        && period.from_ms == i64::MIN
                        && (period.gap || period.uncertain) =>
                {
                    self.watcher.startup_ticks().saturating_sub(1)
                }
                Some(r) if period.gap && is_future_tick(self.at_ticks, r) => r,
                _ => self.at_ticks,
            };
            !self.local
                && (self.moved || *owner == SlackInstall::Regular || period.from_ms == i64::MIN)
                && pair.contains(&owner)
                && other.map_or(!period.uncertain, |other| {
                    other != owner && pair.contains(&other)
                })
                && (period.from_ms..period.until_ms).contains(&at)
        })
    }

    fn can_write(&self, process: &SlackProcess) -> bool {
        let (Some(install), Some(owner)) = (&process.install, &self.log.install) else {
            return true;
        };
        // 専用ログを一度も見つけていない版は、別の版との共有が終わっても通常版の場所に書く。
        let periods = &self.watcher.shared_periods;
        let unfound = || periods.iter().all(|p| p.package != *install);
        install == owner
            || *owner == SlackInstall::Regular && unfound()
            || self.period(Some(install)).is_some_and(|p| !p.uncertain)
    }

    fn start(&self, processes: &[SlackProcess]) -> Option<i64> {
        processes
            .iter()
            .filter(|p| self.can_write(p))
            .filter_map(|p| p.started_ms)
            .min()
    }

    fn start_ticks(&self, poll: &Poll) -> Option<i64> {
        poll.processes
            .iter()
            .filter(|p| self.can_write(p))
            .filter_map(|p| {
                let (launch, seen) = self.watcher.process_launch_info(p)?;
                // 起動前の時刻同士は元の順序を保つ。監視中の終了には初回確認までの起動を使う。
                let old = self
                    .read_ticks
                    .is_some_and(|r| is_future_tick(self.at_ticks, r));
                Some(if old || poll.store_only().is_none() {
                    launch
                } else {
                    seen.unwrap_or(launch).min(launch)
                })
            })
            .min()
    }

    fn running(&self, poll: &Poll) -> Option<bool> {
        let mut any = false;
        for process in poll.starts.iter().filter(|p| self.can_write(p)) {
            let Some(started_ms) = process.started_ms else {
                continue;
            };
            any = true;
            let (launched_ticks, launch_seen) = self
                .watcher
                .process_launch_info(process)
                .unwrap_or((started_ms, None));
            let row_read = self.read_ticks.unwrap_or(self.at_ticks);
            if is_later_row(
                launched_ticks,
                launch_seen,
                self.at_ticks,
                row_read,
                self.watcher.startup_ticks(),
            ) {
                return Some(true);
            }
        }
        any.then_some(false)
    }

    fn started(&self, poll: &Poll) -> bool {
        self.log.huddle_state.as_deref() == Some("STARTED") && self.running(poll) != Some(false)
    }

    fn ended_by(&self, other: &SlackLog, poll: &Poll) -> Option<(i64, i64, i64, bool)> {
        let exit = other.ended.as_ref()?;
        let at_ms = exit.at_ms;
        let at_ticks = exit.at_ticks;
        let peer = other.install.as_ref()?;
        // 専用ログで参加していても、消失中の退出は通常版の場所に書かれる。
        let mut end = self.watcher.row_at(other, at_ms, at_ticks);
        end.read_ticks = Some(exit.read_ticks);
        let period = end
            .period(self.log.install.as_ref())
            .filter(|p| p.from_ms != i64::MIN || (!p.uncertain && exit.live))
            .or_else(|| self.period(Some(peer)))?;
        let single = period.gap
            && !self.watcher.regular_seen
            && exit.store.as_ref() == Some(&period.package)
            && poll.store_only() == Some(&period.package);
        let joined_at = self
            .read_ticks
            .filter(|&r| {
                is_future_tick(self.at_ticks, r) && !is_future_tick(at_ticks, exit.read_ticks)
            })
            .unwrap_or(self.at_ticks);
        // 参加の後に起動した Slack の行は、その Slack の終了後も、この参加の終わりを示さない。
        let later = |at| {
            let after = if joined_at == self.at_ticks {
                at >= joined_at
            } else {
                at > self.watcher.startup_ticks()
            };
            after && at <= at_ticks
        };
        // 状態のない専用ログの参加には、消失中に監視できた共有ログの終了を使う。
        // 起動前の終了だけでは、専用ログの状態が失われた時期を特定できない。
        let shared_join = single
            && (self.log.install == Some(SlackInstall::Regular)
                || (exit.live && self.log.huddle_state.is_none()))
            && self
                .log
                .room
                .as_ref()
                .is_some_and(|r| r.kind == SlackLineKind::Join)
            && self.log.state_ticks.is_none_or(|at| at < self.at_ticks)
            && self.log.join_ticks == Some(self.at_ticks);
        ((self.started(poll) || shared_join)
            && is_later_row(
                self.at_ticks,
                self.read_ticks,
                at_ticks,
                exit.read_ticks,
                self.watcher.startup_ticks(),
            )
            && !exit.launched_ticks.is_some_and(later))
        .then_some((at_ms, at_ticks, exit.read_ticks, single))
    }
}

/// 1 回の読み取りの入力と、その回に起きたこと。
struct Poll<'a> {
    wall_ms: i64,
    read_ticks: i64,
    now_ms: i64,
    slack_mic: bool,
    processes: &'a [SlackProcess],
    slack_capture_active: bool,
    /// 継続中の参加の判定に限り、種類ごとに起動時刻を補う。
    starts: &'a [SlackProcess],
    switched: Option<SlackFallbackReason>,
}

impl Poll<'_> {
    fn store_only(&self) -> Option<&SlackInstall> {
        let package = self.processes.first()?.install.as_ref()?;
        let same = |p: &SlackProcess| p.started_ms.is_some() && p.install.as_ref() == Some(package);
        (matches!(package, SlackInstall::Store(_)) && self.processes.iter().all(same))
            .then_some(package)
    }
}

/// プロセス ID と起動時刻の組に対し、初回に確かめた前後関係を保持する。
#[derive(Clone, Copy)]
struct Launch {
    key: (u32, i64),
    ticks: i64,
    seen: i64,
    last_seen: i64,
}

/// ファイルごとに最後の参加・状態・終了の換算結果を保持する。
/// 同じ壁時計時刻の追記は、ファイル内の位置で区別する。
struct FileHistory {
    id: FileId,
    bound: Option<(u64, i64)>,
    join: Option<ReadStamp>,
    state: Option<ReadStamp>,
    exit: Option<ReadStamp>,
}

#[derive(Clone, Copy)]
struct ReadStamp {
    position: u64,
    wall_ms: i64,
    ticks: i64,
    observed: i64,
}

impl FileHistory {
    fn timing(&self, position: u64, wall_ms: i64) -> Option<(i64, i64)> {
        [self.join, self.state, self.exit]
            .into_iter()
            .flatten()
            .find(|r| r.position == position && r.wall_ms == wall_ms)
            .map(|r| (r.ticks, r.observed))
    }
}

/// 起動時（初回確認）に観測した事実。読み取りの時刻やその後の変化とは独立に保持する。
#[derive(Default)]
struct StartupFacts {
    /// 初回確認開始時の既存ログ（現在・前世代）のファイル識別とバイトサイズ。
    file_sizes: Vec<(FileId, u64)>,
    /// 起動時点で専用ログのフォルダが存在し、ログ本体が無かった稼働中のパッケージ版があるか。
    dedicated_log_gap: bool,
    /// 起動時点の共有ログ（通常版の場所）に、本人の有効な参加の行が残っていたか。
    shared_had_join: bool,
}

/// 見つかったログを場所ごとに読み、参加の状態を持つ。会議の検出のスレッドだけが使う。
pub struct SlackWatcher {
    roots: LogRoots,
    logs: Vec<SlackLog>,
    shared_periods: Vec<SharedPeriod>,
    starts: Vec<SlackProcess>,
    clock_epochs: Vec<ClockEpoch>,
    process_ticks: Vec<Launch>,
    /// 起動時（初回確認）に観測した事実。
    startup: StartupFacts,
    /// 専用ログのフォルダが存在するのにログ本体が無いパッケージ版と、最後に不在を確かめた単調時刻。
    gap_packages: Vec<(SlackInstall, i64)>,
    /// ファイルごとの既読位置と行の換算結果。消失後や世代交代後も直近の32件を残す。
    file_bounds: Vec<FileHistory>,
    last_step_ms: i64,
    last_poll_ms: i64,
    /// 判定の様子に出しているログの場所。
    shown: Option<PathBuf>,
    /// 最後に判定の様子に出したログのインストール先。ログが見つからない間も保持する。
    last_shown_install: Option<SlackInstall>,
    last_search_ms: Option<i64>,
    mode: SlackMode,
    reason: Option<SlackFallbackReason>,
    /// 時刻の無い行で切り替えたとき、Slack が動いていなかった。どの Slack の行かは、起動した回に確かめる。
    switched_while_stopped: bool,
    /// ログで最後に参加中と判定した時刻（単調時計）。
    /// 起動時刻を読めないプロセスがあるときに、直前の起動時刻を終了の猶予（20 秒）まで使うために持つ。
    last_in_huddle_ms: Option<i64>,
    /// 起動後に通常版を一度でも確認した場合は、終了の行の書き手を限定しない。
    regular_seen: bool,
    /// 起動時にマイクが未使用なら、専用ログを初めて読むまで終了を調べる。
    checking_startup: bool,
    lingering_capture: bool,
    /// 参加中になった時刻（単調時計）。マイクでの判定では、Slack がマイクを使っている間を参加中とする。
    /// 会議の開始の確定まで続いたら [`START_CONFIRMED`] にし、参加中でなくなったら消す。
    in_huddle_since_ms: Option<i64>,
    mic_since_ms: Option<i64>,
    removed_huddle: bool,
}

impl SlackWatcher {
    /// 環境変数の `%LOCALAPPDATA%` と `%APPDATA%` から探す。
    pub fn system() -> Self {
        Self::with_roots(env_path("LOCALAPPDATA"), env_path("APPDATA"))
    }

    /// テストと、場所の探索の確認用。`local_app_data` は `%LOCALAPPDATA%`、`app_data` は `%APPDATA%` に当たる。
    pub fn with_roots(local_app_data: impl Into<PathBuf>, app_data: impl Into<PathBuf>) -> Self {
        Self::new(LogRoots::System {
            local_app_data: local_app_data.into(),
            app_data: app_data.into(),
        })
    }

    /// 作業フォルダなど、ログの場所を差し替えたとき。`dir` の直下の `webapp-console.log` を読む。
    pub fn override_dir(dir: impl Into<PathBuf>) -> Self {
        Self::new(LogRoots::Directory(dir.into()))
    }

    fn new(roots: LogRoots) -> Self {
        Self {
            roots,
            logs: Vec::new(),
            shared_periods: Vec::new(),
            starts: Vec::new(),
            clock_epochs: Vec::new(),
            process_ticks: Vec::new(),
            startup: StartupFacts::default(),
            gap_packages: Vec::new(),
            file_bounds: Vec::new(),
            last_step_ms: DEFAULT_POLL_STEP_MS,
            last_poll_ms: 0,
            shown: None,
            last_shown_install: None,
            last_search_ms: None,
            mode: SlackMode::Log,
            reason: None,
            switched_while_stopped: false,
            last_in_huddle_ms: None,
            regular_seen: false,
            checking_startup: false,
            lingering_capture: false,
            in_huddle_since_ms: None,
            mic_since_ms: None,
            removed_huddle: false,
        }
    }

    fn record_clock(&mut self, now: Moment) {
        if let Some(last) = self.clock_epochs.last_mut() {
            if !clock_changed(last.first, now) {
                last.end = now;
                return;
            }
            let start_ticks = last.end.ticks;
            self.clock_epochs.push(ClockEpoch {
                start_ticks,
                first: now,
                end: now,
            });
            if self.clock_epochs.len() > 64 {
                self.clock_epochs.remove(0);
            }
        } else {
            self.clock_epochs.push(ClockEpoch {
                start_ticks: i64::MIN,
                first: now,
                end: now,
            });
        }
    }

    fn startup_ticks(&self) -> i64 {
        self.clock_epochs
            .first()
            .map_or(i64::MIN, |epoch| epoch.first.ticks)
    }

    // 換算の基準は変えず、完了時の壁時計を同じ区間の単調時刻に写して上限とする。
    fn read_limit(&self, end: Moment) -> i64 {
        self.clock_epochs
            .last()
            .filter(|e| !clock_changed(e.first, end))
            .map_or(end.ticks, |e| e.map(end.wall_ms))
    }

    // 復帰と同じ回の追記は、補正後の時刻が監視開始前に見えることがある。
    fn written_on_return(&self, period: &SharedPeriod, rows: &Rows, at_ms: i64) -> bool {
        let Some(current) = self.clock_epochs.last() else {
            return false;
        };
        let after = |at| {
            let ticks = current.map(at);
            period.last_absent_ms < ticks && ticks <= rows.read_ticks
        };
        rows.audio_active && after(at_ms) && rows.modified_ms.is_some_and(after)
    }

    // 起動時に無かったファイルの既存行は、起動時の時計で照合する。
    fn restored_bound(&self, period: &SharedPeriod, rows: &Rows, at_ms: i64) -> Option<i64> {
        if self.written_on_return(period, rows, at_ms) {
            return None;
        }
        self.historical_restored_bound(period, rows, at_ms)
    }

    fn historical_restored_bound(
        &self,
        period: &SharedPeriod,
        rows: &Rows,
        at_ms: i64,
    ) -> Option<i64> {
        let start = self.clock_epochs.first()?.first;
        (period.gap
            && period.from_ms == i64::MIN
            && !self.removed_huddle
            && rows.modified_ms? <= start.wall_ms
            && at_ms <= start.wall_ms)
            .then_some(start.ticks)
    }

    fn first_package_ticks(&self, period: &SharedPeriod, rows: &Rows) -> Option<i64> {
        let (byte, at) = first_stamp(&rows.current)?;
        let bound = match rows.curr_bound {
            Some(limit) => prior_read(Some(limit), byte),
            None => self.restored_bound(period, rows, at),
        };
        let absent = period.absent_window(self.startup_ticks());
        let ticks = bound
            .and_then(|_| self.remembered(rows.identity, byte, at))
            .unwrap_or_else(|| {
                self.to_ticks_with_cap(at, bound, None, absent, Some(rows.read_ticks))
            })
            .0;
        (period.last_absent_ms.max(period.from_ms)..period.until_ms)
            .contains(&ticks)
            .then_some(ticks)
    }

    fn to_ticks(&self, at_ms: i64) -> i64 {
        self.to_ticks_upto(at_ms, None)
    }

    fn to_ticks_upto(&self, at_ms: i64, max_ticks: Option<i64>) -> i64 {
        self.to_ticks_with_cap(at_ms, max_ticks, None, None, None).0
    }

    /// 記録の単調時刻と、記録が存在していたと確かめた時刻を返す。
    /// 監視中の追記と新しいプロセスでは、現在の区間に読み取り完了までを含める。
    fn to_ticks_with_cap(
        &self,
        at_ms: i64,
        file_bound: Option<i64>,
        epoch_cap: Option<i64>,
        absent_window: Option<(i64, i64)>,
        read_until: Option<i64>,
    ) -> (i64, i64) {
        let Some(current) = self.clock_epochs.last() else {
            return (at_ms, at_ms);
        };
        let map = |epoch: &ClockEpoch| epoch.map(at_ms);
        // ファイルの識別は再利用される。時計の区間が一つなら既読位置で換算を制限しない。
        if self.clock_epochs.len() == 1 {
            return (map(current), read_until.unwrap_or(current.end.ticks));
        }
        let read = read_until.or(file_bound).unwrap_or(current.end.ticks);
        let search_limit = match (file_bound, epoch_cap) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let in_absent =
            |mapped: i64| absent_window.is_some_and(|(lo, hi)| mapped > lo && mapped <= hi);
        for (i, epoch) in self.clock_epochs.iter().enumerate().rev() {
            let mapped = map(epoch);
            let upper = self
                .clock_epochs
                .get(i + 1)
                .map_or(read, |next| next.first.ticks);
            if mapped >= epoch.start_ticks
                && mapped <= upper
                && search_limit.is_none_or(|limit| mapped <= limit)
                && !in_absent(mapped)
            {
                return (mapped, read);
            }
        }
        if let Some(limit) = file_bound {
            if let Some(epoch) = self
                .clock_epochs
                .iter()
                .rev()
                .find(|epoch| epoch.start_ticks <= limit)
            {
                return (map(epoch).min(limit), read);
            }
        }
        let mapped = map(current);
        if let Some((lo, _)) = absent_window.filter(|_| in_absent(mapped)) {
            return (lo, read);
        }
        // 起動前の記録がどの区間にも入らない場合は、起動時と同じ基準で比較する。
        if read_until.is_none() && is_future_tick(mapped, current.end.ticks) {
            return (map(&self.clock_epochs[0]), self.startup_ticks());
        }
        (mapped, read)
    }

    fn history(&mut self, id: FileId) -> &mut FileHistory {
        if let Some(i) = self.file_bounds.iter().position(|entry| entry.id == id) {
            return &mut self.file_bounds[i];
        }
        if self.file_bounds.len() == 32 {
            self.file_bounds.remove(0);
        }
        self.file_bounds.push(FileHistory {
            id,
            bound: None,
            join: None,
            state: None,
            exit: None,
        });
        self.file_bounds.last_mut().unwrap()
    }

    fn record_file_bound(&mut self, id: FileId, offset: u64, max_ticks: i64) {
        let entry = self.history(id);
        let (pos, ticks) = entry.bound.unwrap_or((offset, max_ticks));
        entry.bound = Some((pos.max(offset), ticks.max(max_ticks)));
    }

    fn file_bound(&self, id: FileId) -> Option<(u64, i64)> {
        self.file_bounds.iter().find(|entry| entry.id == id)?.bound
    }

    fn remembered(&self, id: FileId, position: u64, wall_ms: i64) -> Option<(i64, i64)> {
        self.file_bounds
            .iter()
            .find(|entry| entry.id == id)?
            .timing(position, wall_ms)
    }

    fn sync_process_ticks(
        &mut self,
        starts: Option<&[SlackProcess]>,
        now: Moment,
        read_until: i64,
    ) {
        let Some(starts) = starts else {
            self.process_ticks
                .retain(|p| now.ticks.saturating_sub(p.last_seen) < DEFAULT_END_GRACE_MS);
            return;
        };
        let mut next = Vec::new();
        for process in starts {
            let Some(started) = process.started_ms else {
                continue;
            };
            let key = (process.pid, started);
            let launch = self
                .process_ticks
                .iter()
                .find(|p| p.key == key)
                .copied()
                .unwrap_or_else(|| {
                    let (ticks, _) =
                        self.to_ticks_with_cap(started, None, None, None, Some(read_until));
                    let seen = if ticks <= read_until {
                        now.ticks.max(ticks)
                    } else {
                        now.ticks
                    };
                    Launch {
                        key,
                        ticks,
                        seen,
                        last_seen: now.ticks,
                    }
                });
            next.push(Launch {
                last_seen: now.ticks,
                ..launch
            });
        }
        self.process_ticks = next;
    }

    fn process_launch_info(&self, process: &SlackProcess) -> Option<(i64, Option<i64>)> {
        let started = process.started_ms?;
        self.process_ticks
            .iter()
            .find(|p| p.key == (process.pid, started))
            .map(|p| (p.ticks, Some(p.seen)))
            .or_else(|| Some((self.to_ticks(started), None)))
    }

    fn process_launch_ticks(&self, process: &SlackProcess) -> Option<i64> {
        self.process_launch_info(process).map(|(ticks, _)| ticks)
    }

    fn is_launching(&self, process: &SlackProcess, now_ticks: i64) -> bool {
        self.process_launch_info(process).is_some_and(|(at, seen)| {
            now_ticks.saturating_sub(at.min(seen.unwrap_or(at))) < MISSING_GRACE_MS
        })
    }

    fn has_missing_package(&self) -> bool {
        !self.gap_packages.is_empty()
            || self.shared_periods.iter().any(|period| {
                period.gap
                    && period.until_ms == i64::MAX
                    && !self
                        .logs
                        .iter()
                        .any(|log| log.package() == Some(&period.package))
            })
    }

    /// 専用のログが消えている間の起動で、共有のログに残る以前の参加しか根拠が無いとき、
    /// 開始が確定するまでマイクか録音セッションの使用を要求する。
    fn awaits_startup_gap_audio(&self, log: &SlackLog, poll: &Poll) -> bool {
        log.install == Some(SlackInstall::Regular)
            && self.startup.dedicated_log_gap
            && (log.initial_join || (log.initial_state && self.startup.shared_had_join))
            && !log.startup_gap_confirmed
            && !(poll.slack_mic || poll.slack_capture_active)
    }

    /// 起動時点の既存ファイルサイズと専用ログの欠損を 1 か所で記録する。
    fn record_startup_facts(&mut self, processes: &[SlackProcess], now_ticks: i64) {
        for log in candidate_logs(&self.roots) {
            for path in [log.path.with_file_name(ROTATED_FILE_NAME), log.path] {
                if let Ok(file) = open_shared(&path) {
                    if let (Ok(id), Ok(meta)) = (file_identity(&file), file.metadata()) {
                        self.startup.file_sizes.push((id, meta.len()));
                    }
                }
            }
        }
        self.record_startup_gaps(processes, now_ticks);
        self.startup.dedicated_log_gap = !self.gap_packages.is_empty();
    }

    /// 起動時点で共有ログにあった行を通常の参加判定に通し、本人の有効な参加が残っていたかを記録する。
    fn record_startup_row(&mut self, index: usize, line: &str, poll: &Poll) {
        if self.logs[index].install != Some(SlackInstall::Regular) {
            return;
        }
        let Some(kind) = classify(line) else {
            return;
        };
        self.refresh_running_times(index, poll);
        let view = self.logs[index].view();
        match kind {
            SlackLineKind::Join => {
                if view.in_huddle_with_capture(false) {
                    self.startup.shared_had_join = true;
                }
            }
            SlackLineKind::HuddleState => {
                if !view.in_huddle_with_capture(true) {
                    self.startup.shared_had_join = false;
                }
            }
            SlackLineKind::Leave => {}
        }
    }

    fn record_startup_gaps(&mut self, processes: &[SlackProcess], now_ticks: i64) {
        let LogRoots::System { local_app_data, .. } = &self.roots else {
            return;
        };
        let packages = local_app_data.join("Packages");
        for process in processes {
            let Some(package) = process
                .install
                .as_ref()
                .filter(|i| **i != SlackInstall::Regular)
            else {
                continue;
            };
            let known = self.logs.iter().any(|l| l.package() == Some(package))
                || self.shared_periods.iter().any(|p| p.package == *package)
                || self.gap_packages.iter().any(|(p, _)| p == package);
            if !known
                && package
                    .dedicated_log(&packages)
                    .is_some_and(|p| p.with_file_name("").is_dir() && !p.is_file())
            {
                self.gap_packages.push((package.clone(), now_ticks));
            }
        }
    }

    /// ログを 1 回読む。`slack_capture_active` は、その回の読み取りで slack.exe の録音セッションが Active か。
    ///
    /// 真のときは、`huddleState` が `STARTED` か、未取得ですでに参加中なら、退出の行だけでは参加中をやめない。
    pub fn poll_with_processes(
        &mut self,
        now_ms: i64,
        slack_mic: bool,
        processes: &[SlackProcess],
        slack_capture_active: bool,
    ) -> SlackUpdate {
        let ticks = match self.clock_epochs.last().map(|epoch| epoch.end) {
            Some(prev) => {
                let delta = now_ms.saturating_sub(prev.wall_ms);
                if delta >= 0 {
                    if delta > 0 {
                        self.last_step_ms = delta.min(DEFAULT_START_CONFIRM_MS);
                    }
                    prev.ticks.saturating_add(delta)
                } else {
                    prev.ticks.saturating_add(self.last_step_ms)
                }
            }
            None => now_ms,
        };
        self.poll_with_processes_live(
            Moment::simulated(now_ms, ticks),
            slack_mic,
            processes,
            slack_capture_active,
        )
    }

    /// ログを 1 回読む。経過時間は単調時計で測り、ログの行の時刻は PC の時計と合わせて判定する。
    pub fn poll_with_processes_live(
        &mut self,
        now: Moment,
        slack_mic: bool,
        processes: &[SlackProcess],
        slack_capture_active: bool,
    ) -> SlackUpdate {
        // 再生では次回の確認までに追記された行を今回の読み取りに含める。
        let read_at = if self.last_search_ms.is_some() {
            now.offset(DEFAULT_POLL_STEP_MS)
        } else {
            now
        };
        self.poll_snapshot(
            now,
            slack_mic,
            (!processes.is_empty()).then_some(processes),
            slack_capture_active,
            || read_at,
        )
    }

    /// 一覧を取得できなかった回は None、終了を確認した回は空の一覧を渡す。
    pub fn poll_snapshot(
        &mut self,
        now: Moment,
        slack_mic: bool,
        snapshot: Option<&[SlackProcess]>,
        slack_capture_active: bool,
        read_clock: impl Fn() -> Moment,
    ) -> SlackUpdate {
        let processes = snapshot.unwrap_or_default();
        let startup = self.clock_epochs.is_empty();
        self.record_clock(now);
        let now_ms = now.ticks;
        let (prev_mode, prev_reason) = (self.mode, self.reason);
        let mut previous = self.view();
        if slack_mic && self.shown_log().is_some_and(|l| l.store_end) {
            previous.huddle_state = None;
        }
        let recent = |at| now_ms.saturating_sub(at) < DEFAULT_END_GRACE_MS;
        let continuing = prev_mode == SlackMode::Log
            && (previous.in_huddle_with_capture(slack_capture_active)
                || self.last_in_huddle_ms.is_some_and(recent));
        let mut starts = processes.to_vec();
        for q in self.starts.iter().filter(|q| q.started_ms.is_some()) {
            let unknown = !processes.iter().any(|r| r.install == q.install);
            let same = |p: &SlackProcess| {
                p.install == q.install || q.install.is_none() || p.install.is_none() && unknown
            };
            let missing = |p: &&SlackProcess| same(p) && p.started_ms.is_none();
            for p in processes.iter().filter(missing) {
                let mut prior = q.clone();
                prior.install = prior.install.or_else(|| p.install.clone());
                if !starts.contains(&prior) {
                    starts.push(prior);
                }
            }
        }
        // 初回の確認開始時のファイルサイズと専用ログの欠損を、読み取り時刻に依らず記録する。
        if startup {
            self.record_startup_facts(processes, now_ms);
        }
        let process_time = read_clock();
        if clock_changed(now, process_time) {
            self.record_clock(process_time);
        }
        let read_ticks = self.read_limit(process_time);
        self.sync_process_ticks(snapshot.map(|_| starts.as_slice()), now, read_ticks);
        let mut poll = Poll {
            wall_ms: now.wall_ms,
            read_ticks,
            now_ms,
            slack_mic,
            processes,
            slack_capture_active,
            starts: if continuing { &starts } else { processes },
            switched: None,
        };
        if self.last_search_ms.is_none() {
            self.checking_startup = !slack_mic;
        }
        self.record_startup_gaps(processes, now_ms);
        self.find_logs(&poll, &read_clock);
        let mut read: Vec<_> = (0..self.logs.len())
            .filter_map(|index| Some((index, self.read(index, now_ms)?)))
            .collect();
        let read_end = read_clock();
        if clock_changed(process_time, read_end) {
            self.record_clock(read_end);
        }
        poll.read_ticks = self.read_limit(read_end);
        for (_, rows) in &mut read {
            rows.audio_active = slack_mic || slack_capture_active;
            rows.read_ticks = poll.read_ticks;
        }
        self.update_gaps(&read, now_ms, poll.read_ticks);
        self.last_poll_ms = now_ms;
        self.refresh_used(&poll);
        self.refresh_not_found(&read, &mut poll);
        self.regular_seen |= processes
            .iter()
            .any(|p| p.install == Some(SlackInstall::Regular));
        // 残った録音セッションが終了した回は、保留中の終了を新しい参加より先に反映する。
        if !self.regular_seen && self.lingering_capture && !slack_mic && !slack_capture_active {
            self.end_shared_huddles(&poll);
        }
        self.lingering_capture = !slack_mic && slack_capture_active;
        let read_package = read.iter().any(|(i, _)| self.logs[*i].package().is_some());
        for (index, rows) in read {
            // 初めて読んだログの過去の行は、マイクでの判定からログでの判定に戻す根拠にしない。
            let first = self.logs[index].identity.replace(rows.identity).is_none();
            let initial_sizes = if startup {
                self.startup.file_sizes.as_slice()
            } else {
                &[]
            };
            let mut entries = rows.entries(initial_sizes);
            // 消失していた専用ログの初回読み取りでは、ファイルが無かった区間へ古い行が写らないようにする。
            let gap = first
                .then(|| self.logs[index].package())
                .flatten()
                .and_then(|package| {
                    self.shared_periods
                        .iter()
                        .rfind(|p| p.package == *package && p.gap)
                });
            let absent_window = gap.and_then(|p| p.absent_window(self.startup_ticks()));
            // 初回の直後に戻ったログと、更新時刻が未来に見えるログは、
            // 起動前から残る記録の順序を保つ。
            let initial_file = !self.removed_huddle
                && gap.is_some_and(|p| {
                    p.from_ms == i64::MIN
                        && (p.last_absent_ms == self.startup_ticks()
                            || rows.modified_ms.is_some_and(|at| at > read_end.wall_ms))
                });
            // 同一ログの前の行は後の行より後に書かれないため、後ろから単調時刻の上限を引き継ぐ。
            let mut next_ticks: Option<i64> = None;
            let mut hist_next_ticks: Option<i64> = None;
            for entry in entries.iter_mut().rev() {
                if let Stamp::Present { at_ms, .. } = stamp_at_start(&entry.line) {
                    let (id, pos) = (entry.file, entry.position);
                    let return_row = entry.bound.is_none()
                        && gap.is_some_and(|p| self.written_on_return(p, &rows, at_ms))
                        // 音声の使用は新しい参加を裏付ける。古い退出の時刻は変更しない。
                        && (classify(&entry.line) == Some(SlackLineKind::Join)
                            || state_name(&entry.line).as_deref() == Some("STARTED"));
                    let appended = entry.appended || return_row;
                    let prior = entry.bound.and_then(|_| self.remembered(id, pos, at_ms));
                    let resolve = |as_appended: bool, cap: Option<i64>| {
                        let live = (!first
                            || as_appended
                            || startup
                            || self.logs[index].package().is_none())
                        .then_some(poll.read_ticks);
                        let bound = entry.bound.or_else(|| {
                            gap.filter(|_| !as_appended)
                                .and_then(|p| self.historical_restored_bound(p, &rows, at_ms))
                        });
                        let (ticks, read_at) =
                            self.to_ticks_with_cap(at_ms, bound, cap, absent_window, live);
                        // 初回の読み取り前からある行と Slack の起動には同じ観測時刻を使う。
                        let during_gap =
                            absent_window.is_some_and(|(lo, hi)| lo < ticks && ticks <= hi);
                        let observed = if (startup && (entry.initial || ticks > read_at))
                            || ((initial_file || during_gap)
                                && !as_appended
                                && gap.is_some_and(|p| p.from_ms == i64::MIN))
                        {
                            self.startup_ticks()
                        } else {
                            read_at
                        };
                        (ticks, observed)
                    };
                    let (ticks, observed) = prior.unwrap_or_else(|| resolve(appended, next_ticks));
                    entry.stamp = Some(ReadStamp {
                        position: pos,
                        wall_ms: at_ms,
                        ticks,
                        observed,
                    });
                    if return_row && prior.is_none() {
                        let (hist_ticks, hist_observed) = resolve(false, hist_next_ticks);
                        if (hist_ticks, hist_observed) != (ticks, observed) {
                            entry.fallback = Some(ReadStamp {
                                position: pos,
                                wall_ms: at_ms,
                                ticks: hist_ticks,
                                observed: hist_observed,
                            });
                        }
                        if !is_future_tick(hist_ticks, hist_observed) {
                            hist_next_ticks =
                                Some(hist_next_ticks.map_or(hist_ticks, |n| n.min(hist_ticks)));
                        }
                    } else if !is_future_tick(ticks, observed) {
                        hist_next_ticks = Some(hist_next_ticks.map_or(ticks, |n| n.min(ticks)));
                    }
                    if !is_future_tick(ticks, observed) {
                        next_ticks = Some(next_ticks.map_or(ticks, |n| n.min(ticks)));
                    }
                }
            }
            let return_until = gap.filter(|p| p.from_ms == i64::MIN).map(|_| poll.now_ms);
            let mut lines = entries.into_iter().peekable();
            while let Some(entry) = lines.next() {
                let timing = entry.stamp.map(|stamp| (stamp.ticks, stamp.observed));
                if entry.stamp.is_some() {
                    match classify(&entry.line) {
                        Some(SlackLineKind::Join) => self.history(entry.file).join = entry.stamp,
                        Some(SlackLineKind::HuddleState) => {
                            let history = self.history(entry.file);
                            history.state = entry.stamp;
                            if state_name(&entry.line).is_some_and(|name| name != "STARTED") {
                                history.exit = entry.stamp;
                            }
                        }
                        _ => {}
                    }
                }
                self.ingest_line(
                    index,
                    &entry.line,
                    LineOrigin {
                        first,
                        moved: entry.moved,
                        initial: entry.initial,
                    },
                    timing,
                    &mut poll,
                );
                if entry.initial {
                    self.record_startup_row(index, &entry.line, &poll);
                }
                let fallback = entry.fallback.map(|stamp| (entry.file, stamp));
                let log = &mut self.logs[index];
                match classify(&entry.line) {
                    Some(SlackLineKind::HuddleState) if state_name(&entry.line).is_some() => {
                        log.return_state = fallback;
                        if fallback.is_some() {
                            log.return_period_until = return_until;
                        }
                    }
                    Some(SlackLineKind::Join)
                        if log.join_ticks == entry.stamp.map(|s| s.ticks)
                            && log.join_read_ticks == entry.stamp.map(|s| s.observed) =>
                    {
                        log.return_join = fallback;
                        if fallback.is_some() {
                            log.return_period_until = return_until;
                        }
                    }
                    _ => {}
                }
                if entry.moved && !lines.peek().is_some_and(|next| next.moved) {
                    // 移動前に読んだ参加の続きなら、元の場所にも最後の退出を反映する。
                    let log = &self.logs[index];
                    let leave = log.room.as_ref().filter(|r| r.kind == SlackLineKind::Leave);
                    if let (Some(at), Some(leave)) = (log.join_at_ms, leave) {
                        let leave = leave.clone();
                        for r in &mut self.logs {
                            if r.install == Some(SlackInstall::Regular) && r.join_at_ms == Some(at)
                            {
                                r.pending_leave = Some(leave.clone());
                            }
                        }
                    }
                }
            }
        }
        let mut reverted_until = None;
        if !(slack_mic || slack_capture_active) && self.in_huddle_since_ms != Some(START_CONFIRMED)
        {
            let mut reverted_stamps = Vec::new();
            for log in &mut self.logs {
                let mut reverted = false;
                if let Some((file, stamp)) = log.return_state.take() {
                    log.state_ticks = Some(stamp.ticks);
                    log.state_read_ticks = Some(stamp.observed);
                    reverted_stamps.push((file, true, stamp));
                    reverted = true;
                }
                if let Some((file, stamp)) = log.return_join.take() {
                    log.join_ticks = Some(stamp.ticks);
                    log.join_read_ticks = Some(stamp.observed);
                    reverted_stamps.push((file, false, stamp));
                    reverted = true;
                }
                if reverted {
                    if let (Some(until), Some(package)) =
                        (log.return_period_until.take(), log.package())
                    {
                        if let Some(period) = self
                            .shared_periods
                            .iter_mut()
                            .rfind(|p| p.package == *package && p.gap && p.from_ms == i64::MIN)
                        {
                            period.until_ms = until;
                            reverted_until = Some(until);
                        }
                    }
                }
            }
            for (file, is_state, stamp) in reverted_stamps {
                let history = self.history(file);
                if is_state {
                    history.state = Some(stamp);
                } else {
                    history.join = Some(stamp);
                }
            }
        }
        if (read_package || reverted_until.is_some()) && !self.regular_seen {
            self.reconcile_store_startup_at(&poll, reverted_until.unwrap_or(poll.now_ms));
        }
        // Store 版で本人の終了を読んだ回は、残った録音セッションだけでは継続しない。
        if self.removed_huddle
            && !self.regular_seen
            && !slack_mic
            && poll.store_only().is_some()
            && self.logs.iter().any(|log| {
                log.ended.as_ref().is_some_and(|end| {
                    end.read_ticks >= poll.now_ms
                        && (end.live || end.at_ticks >= self.startup_ticks())
                }) && log.huddle_state.as_deref() == Some("NOT_STARTED")
            })
        {
            self.removed_huddle = false;
        }
        self.checking_startup &= !read_package;
        // すべての場所の終了を反映してから、表示を決める。
        if !slack_mic {
            self.end_shared_huddles(&poll);
        }
        for index in 0..self.logs.len() {
            self.refresh_running(index, &poll);
            let log = &mut self.logs[index];
            if !log.in_huddle_by_capture(slack_capture_active) {
                log.room = log.pending_leave.take().or(log.room.take());
            }
        }
        let joined = self
            .logs
            .iter()
            .position(|log| log.view().in_huddle_with_capture(slack_capture_active));
        let in_huddle = joined.is_some() && self.mode == SlackMode::Log;
        if in_huddle {
            self.last_in_huddle_ms = Some(now_ms);
        } else if self.is_not_found_fallback()
            || self
                .last_in_huddle_ms
                .is_some_and(|at| now_ms.saturating_sub(at) >= DEFAULT_END_GRACE_MS)
        {
            self.last_in_huddle_ms = None;
        }
        self.show(joined);
        let held = self.removed_huddle && self.mic_since_ms == Some(START_CONFIRMED);
        let audio = slack_mic || held && slack_capture_active;
        self.consider_mic(in_huddle, audio, &mut poll);
        let present = in_huddle || (self.mode == SlackMode::Microphone && audio);
        self.removed_huddle &= present;
        let since = self.in_huddle_since_ms.unwrap_or(now_ms);
        let confirmed = now_ms.saturating_sub(since) >= DEFAULT_START_CONFIRM_MS;
        self.in_huddle_since_ms =
            present.then_some(if confirmed { START_CONFIRMED } else { since });
        for (index, log) in self.logs.iter_mut().enumerate() {
            if in_huddle && joined == Some(index) {
                log.startup_gap_confirmed |= confirmed;
            } else {
                log.startup_gap_confirmed = false;
            }
        }
        if self.in_huddle_since_ms == Some(START_CONFIRMED) {
            for log in &mut self.logs {
                log.return_state = None;
                log.return_join = None;
                log.return_period_until = None;
            }
        }
        // 専用ログが消失中にマイクで確定した会議も、録音セッションが続く間は維持する。
        if self.is_not_found_fallback()
            && self.has_missing_package()
            && present
            && confirmed
            && self.mic_since_ms != Some(START_CONFIRMED)
        {
            self.removed_huddle = true;
            self.mic_since_ms = Some(START_CONFIRMED);
        }
        let was_mic = prev_mode == SlackMode::Microphone;
        if self.mode == SlackMode::Log || (was_mic && self.reason == prev_reason) {
            poll.switched = None;
        }
        let switched_to_microphone = poll.switched;
        self.starts = starts;
        SlackUpdate {
            view: self.view(),
            switched_to_microphone,
            returned_to_log: was_mic && self.mode == SlackMode::Log,
            switched_log_location: self.take_log_switch(),
        }
    }

    /// 20 秒以上見つからないログを外し、新しく見つかった場所のログを加える。
    ///
    /// 読めるログがある間は、動いている Slack のログを毎回、ほかの場所を 60 秒ごとに調べる。
    /// 読めるログが無い間は、マイクで確定した会議の専用ログを除き、60 秒ごとに調べる。
    fn find_logs(&mut self, poll: &Poll, read_clock: &impl Fn() -> Moment) {
        let had_logs = self.logs.len();
        let not_found = self.is_not_found_fallback();
        let mut removed_bounds: Vec<(FileId, u64, i64)> = Vec::new();
        let periods = &mut self.shared_periods;
        self.logs.retain(|log| {
            let Some(since) = log.missing_since_ms.filter(|_| !log.path.is_file()) else {
                return true;
            };
            if poll.now_ms.saturating_sub(since) < MISSING_GRACE_MS {
                return log.identity.is_some() || !not_found;
            }
            if let Some(id) = log.identity {
                removed_bounds.push((id, log.offset, log.last_seen_ms));
            }
            if let Some(prev) = log.previous {
                removed_bounds.push((prev, u64::MAX, log.last_seen_ms));
            }
            if let Some(package) = log.package() {
                if !periods.iter().any(|p| p.is_open(package)) {
                    periods.push(SharedPeriod::open(
                        package,
                        log.last_seen_ms,
                        poll.now_ms,
                        true,
                    ));
                }
                let view = log.view();
                if (poll.slack_mic || poll.slack_capture_active)
                    && view.in_huddle_with_capture(poll.slack_capture_active)
                {
                    self.removed_huddle |= self.mode == SlackMode::Log;
                    self.mic_since_ms = Some(START_CONFIRMED);
                }
            }
            false
        });
        for (id, offset, max_ticks) in removed_bounds {
            self.record_file_bound(id, offset, max_ticks);
        }
        let initial = self.logs.is_empty();
        let searched_ms = self.last_search_ms.unwrap_or(poll.now_ms);
        let due = self.logs.len() < had_logs
            || self.last_search_ms.is_none()
            || poll.now_ms.saturating_sub(searched_ms) >= SEARCH_INTERVAL_MS;
        // マイクでの参加中は、聞くだけに切り替わる前に専用ログの復帰を調べる。
        let check_gap = not_found && self.has_missing_package() && self.removed_huddle;
        let checked_running = !due && (check_gap || self.has_log(poll));
        let found = if due {
            self.last_search_ms = Some(poll.now_ms);
            candidate_logs(&self.roots)
        } else if !checked_running {
            Vec::new()
        } else {
            poll.processes
                .iter()
                .filter_map(|p| {
                    let k = p.install.as_ref()?;
                    own_log(&self.roots, k).or_else(|| own_log(&self.roots, &SlackInstall::Regular))
                })
                .collect()
        };
        if due || checked_running {
            let absent = |package: &SlackInstall| {
                let checked = due
                    || poll
                        .processes
                        .iter()
                        .any(|p| p.install.as_ref() == Some(package));
                checked
                    && !found
                        .iter()
                        .chain(&self.logs)
                        .any(|log| log.package() == Some(package))
            };
            Self::update_absent_times(
                &mut self.shared_periods,
                &mut self.gap_packages,
                poll.now_ms,
                absent,
            );
        }
        for log in found {
            // Windows では、フォルダ名の大文字と小文字が違うパスも同じファイルを指す。
            let known = self.logs.iter().any(|known| {
                log.path == known.path || (log.install.is_some() && log.install == known.install)
            });
            if !known {
                if let Some(package) = log.package().cloned() {
                    let open = self.shared_periods.iter().position(|p| p.is_open(&package));
                    let pos = match open {
                        Some(pos) => pos,
                        None => {
                            let gap_pos = self.gap_packages.iter().position(|(p, _)| *p == package);
                            let (gap, absent_ms) = match gap_pos {
                                Some(i) => (true, self.gap_packages.remove(i).1),
                                None => (false, searched_ms),
                            };
                            self.shared_periods.push(SharedPeriod::open(
                                &package,
                                i64::MIN,
                                absent_ms,
                                gap,
                            ));
                            self.shared_periods.len() - 1
                        }
                    };
                    let period = &mut self.shared_periods[pos];
                    period.uncertain = initial;
                    period.until_ms = poll.now_ms;
                } else if !due
                    && !poll.processes.iter().any(|p| p.install == log.install)
                    && !read_first(&log.path, |_| {}).is_ok_and(|(_, c)| {
                        self.has_row(
                            &c.previous,
                            &c.current,
                            self.last_poll_ms,
                            false,
                            self.read_limit(read_clock()),
                        )
                    })
                {
                    continue;
                }
                self.logs.push(log);
            }
        }
    }

    /// 1 つの場所のログを、前回の続きから読む。読めなかったときは、前の位置のまま次の回にやり直す。
    fn read(&mut self, index: usize, now_ms: i64) -> Option<Rows> {
        let first = self.logs[index].identity.is_none();
        let mut moved = false;
        let mut previous_id = None;
        let chunk = if first {
            read_first(&self.logs[index].path, |id| {
                previous_id = Some(id);
                let regular = |r: &SlackLog| {
                    r.install == Some(SlackInstall::Regular)
                        && (r.identity == Some(id) || r.previous == Some(id))
                };
                if self.logs[index].package().is_some() && self.logs.iter().any(regular) {
                    moved = true;
                }
            })
        } else {
            self.read_next(index)
        };
        let modified_ms = chunk.as_ref().ok().and_then(|(_, c)| c.modified_ms);
        let mtime_ticks = first.then(|| modified_ms.map(|at| self.to_ticks(at)));
        let prev_bound = previous_id.and_then(|id| self.file_bound(id));
        let curr_bound = first
            .then(|| chunk.as_ref().ok().and_then(|(id, _)| self.file_bound(*id)))
            .flatten();
        let rotated_prev = chunk.as_ref().ok().and_then(|(identity, _)| {
            let log = &self.logs[index];
            log.identity
                .filter(|&old| old != *identity)
                .map(|old| (old, log.last_seen_ms))
        });
        if let Some((old_id, max_ticks)) = rotated_prev {
            self.record_file_bound(old_id, u64::MAX, max_ticks);
        }
        let log = &mut self.logs[index];
        match chunk {
            Ok((identity, chunk)) => {
                if !first && (log.identity != Some(identity) || chunk.rotated) {
                    // 切り替え後にファイルの識別が再利用されても、以前の世代の既読位置は使わない。
                    self.file_bounds.retain(|entry| entry.id != identity);
                }
                if log.identity != Some(identity) {
                    log.previous = log.identity.or(previous_id);
                }
                let prev_offset = log.offset;
                log.offset = chunk.next_offset;
                let has_content = chunk.has_content();
                if first || has_content {
                    log.updated_read_ticks = now_ms;
                }
                if let Some(ticks) = mtime_ticks {
                    log.updated_ms = ticks;
                } else if has_content {
                    log.updated_ms = Some(now_ms);
                }
                if !first {
                    previous_id = log.identity;
                }
                Some(Rows {
                    previous_id,
                    audio_active: false,
                    read_ticks: now_ms,
                    current_offset: if first || chunk.rotated {
                        0
                    } else {
                        prev_offset
                    },
                    modified_ms,
                    moved,
                    prev_offset,
                    prev_bound,
                    curr_bound,
                    previous: chunk.previous,
                    current: chunk.current,
                    identity,
                })
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::NotFound {
                    let since = *log.missing_since_ms.get_or_insert(now_ms);
                    log.last_seen_ms = if log.last_seen_ms == 0 && !log.seen_at_zero {
                        since
                    } else {
                        log.last_seen_ms.min(since)
                    };
                }
                None
            }
        }
    }

    fn update_absent_times(
        periods: &mut [SharedPeriod],
        gaps: &mut [(SlackInstall, i64)],
        now: i64,
        absent: impl Fn(&SlackInstall) -> bool,
    ) {
        let open = periods
            .iter_mut()
            .filter(|p| p.until_ms == i64::MAX)
            .map(|p| (&p.package, &mut p.last_absent_ms));
        for (package, last) in open.chain(gaps.iter_mut().map(|(k, t)| (&*k, t))) {
            if absent(package) {
                *last = now;
            }
        }
    }

    /// 20 秒未満の消失は、通常版の場所で期間内の状態を読んだ場合だけ共有とする。
    fn update_gaps(&mut self, read: &[(usize, Rows)], now: i64, read_ticks: i64) {
        let regular = read
            .iter()
            .find(|(i, _)| self.logs[*i].install == Some(SlackInstall::Regular));
        for (i, log) in self.logs.iter().enumerate() {
            let Some(package) = log.package().filter(|_| log.missing_since_ms.is_some()) else {
                continue;
            };
            let from = log.last_seen_ms;
            if !self.shared_periods.iter().any(|p| p.is_open(package))
                && regular.is_some_and(|(_, r)| {
                    self.has_row(&r.previous, &r.current, from, true, read_ticks)
                })
                && self.rotated(i).is_none()
            {
                self.shared_periods
                    .push(SharedPeriod::open(package, from, now, true));
            }
        }
        for (i, rows) in read {
            let package = self.logs[*i].package().cloned();
            let path = self.logs[*i].path.clone();
            // 共有期間の終わりと参加の判定には同じ読み取り結果を使う。
            if self.logs[*i].identity.is_none() {
                let period = self
                    .shared_periods
                    .iter()
                    .rposition(|p| Some(&p.package) == package.as_ref() && p.until_ms == now);
                if let Some(pos) = period {
                    if let Some(ticks) = self.first_package_ticks(&self.shared_periods[pos], rows) {
                        self.shared_periods[pos].until_ms = ticks;
                    }
                }
            }
            if self.logs[*i].missing_since_ms.take().is_some() {
                if let Some(pos) = self
                    .shared_periods
                    .iter()
                    .position(|p| package.as_ref().is_some_and(|k| p.is_open(k)))
                {
                    let last_poll = self.last_poll_ms;
                    let old_id = self.logs[*i].identity;
                    let seen_ms = self.logs[*i].last_seen_ms;
                    let first_ticks = first_row_with_id(&path).map(|(id, byte_pos, at)| {
                        let bound = prior_read(
                            old_id
                                .filter(|old| *old == id)
                                .map(|_| (rows.prev_offset, seen_ms)),
                            byte_pos,
                        );
                        self.to_ticks_upto(at, bound)
                    });
                    let period = &mut self.shared_periods[pos];
                    period.until_ms = first_ticks
                        .filter(|at| (last_poll.max(period.from_ms)..now).contains(at))
                        .unwrap_or(now);
                }
            }
            self.logs[*i].last_seen_ms = now;
            self.logs[*i].seen_at_zero = now == 0;
        }
    }

    fn read_next(&self, index: usize) -> io::Result<(FileId, Chunk)> {
        let log = &self.logs[index];
        let file = open_shared(&log.path)?;
        let id = file_identity(&file)?;
        if log.identity == Some(id) && file.metadata()?.len() >= log.offset {
            return Ok((id, read_until_last_newline(&file, log.offset)?));
        }
        // 回ったファイルの残りを読んでから、新しいファイルを頭から読む。
        // 通常版とパッケージ版が書いていたファイルは、もう一方の場所へ移ることがある。
        let previous = match self.rotated(index) {
            Some(rotated) => read_bytes(&rotated, log.offset)?,
            None => Vec::new(),
        };
        let current = read_until_last_newline(&file, 0)?;
        Ok((
            id,
            Chunk {
                rotated: true,
                previous,
                ..current
            },
        ))
    }

    fn rotated(&self, index: usize) -> Option<File> {
        let find = |log: &SlackLog| {
            open_shared(&log.path.with_file_name(ROTATED_FILE_NAME))
                .ok()
                .filter(|file| file_identity(file).ok() == self.logs[index].identity)
        };
        // 消失中に別の場所へ移ったファイルも、元の読み取り位置から読む。
        let periods = &self.shared_periods;
        let open = periods.iter().filter(|p| p.until_ms == i64::MAX);
        let mut missing = open.filter_map(|p| own_log(&self.roots, &p.package));
        self.logs
            .iter()
            .find_map(find)
            .or_else(|| missing.find_map(|l| find(&l)))
    }

    /// 動いている Slack が書くログに印を付ける。
    /// Slack が動いていない間に時刻の無い行で切り替えていたら、起動した Slack が書くログの行でない限りやめる。
    fn refresh_used(&mut self, poll: &Poll) {
        let mut undecided = false;
        let known = poll.processes.iter().any(|p| p.install.is_some());
        for index in 0..self.logs.len() {
            let log = &self.logs[index];
            let written = poll.processes.iter().any(|p| self.writes(p, log));
            undecided |= log.malformed && self.awaits_first_row(log, poll);
            self.switched_while_stopped &= !(log.malformed && written);
            if !poll.processes.is_empty() {
                let in_use = written || !known && self.is_in_use(log, poll.processes);
                self.logs[index].used = Some(in_use || log.used == Some(true));
            }
        }
        let bad_timestamp = self.reason == Some(SlackFallbackReason::BadTimestamp);
        if self.switched_while_stopped && bad_timestamp && known && !undecided {
            self.return_to_log();
        }
    }

    /// 動いている Slack が書くログがあるか、起動した直後の Slack がこれから作る。
    ///
    /// これから作るログを待つのは、もう一方の Slack のログが使われていたときに限る。
    fn has_log(&self, poll: &Poll) -> bool {
        let launching = poll
            .processes
            .iter()
            .any(|p| self.is_launching(p, poll.now_ms));
        self.logs.iter().any(|log| match poll.processes {
            [] => log.is_evidence(),
            running => self.is_in_use(log, running) || (launching && log.used == Some(true)),
        })
    }

    /// 専用のログのフォルダが無いパッケージ版が、起動した直後で、通常版の場所の `log` にこれから書くか。
    /// `log` が一時的に見つからない間は、起動から 20 秒を過ぎても待つ。
    fn awaits_first_row(&self, log: &SlackLog, poll: &Poll) -> bool {
        let LogRoots::System { local_app_data, .. } = &self.roots else {
            return false;
        };
        let packages = local_app_data.join("Packages");
        log.install == Some(SlackInstall::Regular)
            && poll
                .processes
                .iter()
                .filter(|p| self.is_launching(p, poll.now_ms) || log.missing_since_ms.is_some())
                .filter_map(|process| process.install.as_ref()?.dedicated_log(&packages))
                .any(|dedicated| !dedicated.with_file_name("").is_dir())
    }

    /// 動いている Slack が書くログが無ければ、マイクでの判定に切り替える。
    /// ログを読めたら、ログの不在によるマイクでの判定をやめる。停止中は、使っていない既知のログを除く。
    /// `slack.exe` が動いていて、どのログにも対応する起動時刻を読めない間は、マイクでの判定を保つ。
    fn refresh_not_found(&mut self, read: &[(usize, Rows)], poll: &mut Poll) {
        if !self.is_not_found_fallback() {
            let awaits = |log| self.awaits_first_row(log, poll);
            if !self.has_log(poll) && !self.logs.iter().any(awaits) {
                self.switch_to_mic(SlackFallbackReason::NotFound, poll);
            }
            return;
        }
        let found: Vec<_> = read
            .iter()
            .map(|(index, _)| &self.logs[*index])
            .filter(|log| match poll.processes {
                [] => log.is_evidence(),
                running => self.is_in_use(log, running) || self.awaits_first_row(log, poll),
            })
            .collect();
        if found.is_empty() {
            return;
        }
        // 退出だけの追記や、切り替えで状態が消えたログでは参加の継続を判断できない。
        let awaiting_state = self.has_missing_package() || self.removed_huddle;
        if awaiting_state
            && poll.slack_capture_active
            && poll.store_only().is_some()
            && found.iter().all(|log| {
                log.huddle_state.is_none()
                    || (log.huddle_state.as_deref() == Some("STARTED")
                        && !log.slack_running_before_join)
            })
            && !read.iter().any(|(_, rows)| {
                raw_lines(&rows.previous)
                    .chain(raw_lines(&rows.current))
                    .any(|(_, _, line)| {
                        is_state(&line) || classify(&line) == Some(SlackLineKind::Join)
                    })
            })
        {
            return;
        }
        let start = |log| {
            self.row_at(log, poll.wall_ms, poll.now_ms)
                .start(poll.processes)
        };
        if poll.processes.is_empty() || found.into_iter().any(|log| start(log).is_some()) {
            self.return_to_log();
            Self::update_absent_times(
                &mut self.shared_periods,
                &mut self.gap_packages,
                poll.now_ms,
                |package| own_log(&self.roots, package).is_none(),
            );
            // ログが見つからない間に確定した会議は、マイクの使用が終わるまで続け、その後はログで判定する。
            if self.in_huddle_since_ms == Some(START_CONFIRMED) {
                self.mic_since_ms = Some(START_CONFIRMED);
            }
        } else {
            self.switch_to_mic(SlackFallbackReason::StartUnavailable, poll);
        }
    }

    fn ingest_line(
        &mut self,
        index: usize,
        line: &str,
        origin: LineOrigin,
        timing: Option<(i64, i64)>,
        poll: &mut Poll,
    ) {
        let LineOrigin {
            first,
            moved,
            initial,
        } = origin;
        let Some(kind) = classify(line) else {
            return;
        };
        if !first {
            self.shown = Some(self.logs[index].path.clone());
        }
        let (at_ms, at_text) = match stamp_at_start(line) {
            Stamp::Present { at_ms, text } => (Some(at_ms), Some(text)),
            Stamp::Absent | Stamp::Malformed => (None, None),
        };
        let at_ticks = timing.map(|(at, _)| at);
        let read_ticks = timing.map_or(poll.now_ms, |(_, read)| read);
        let kept = SlackKept { kind, at_text };
        let previous = self.logs[index].last_line.replace(kept.clone());
        if kind == SlackLineKind::HuddleState {
            if let Some(name) = state_name(line) {
                let log = &self.logs[index];
                let previous_end = log.package().zip(log.ended.as_ref());
                let regular = Some(SlackInstall::Regular);
                let running = poll.processes.iter().any(|q| q.install == regular);
                let shared = |p: &SharedPeriod| !p.uncertain || running;
                let local = !moved
                    && previous_end.is_some_and(|(package, end)| {
                        self.logs.iter().any(|r| {
                            let joined = r.join_at_ms.zip(r.join_ticks).filter(|(_, ticks)| {
                                is_later_row(
                                    *ticks,
                                    r.join_observed(self.startup_ticks()),
                                    end.at_ticks,
                                    end.read_ticks,
                                    self.startup_ticks(),
                                )
                            });
                            let prior = end.launched_ticks.filter(|t| *t <= end.at_ticks);
                            r.install == regular
                                && (r.local_state && r.state_ticks == Some(end.at_ticks)
                                    || joined.is_some_and(|(at, ticks)| {
                                        let row = self.row(r, at);
                                        prior.is_none_or(|t| t < ticks)
                                            && row.period(Some(package)).is_some_and(shared)
                                    }))
                        })
                    });
                let ended = name != "STARTED";
                if let Some((at_ms, at_ticks)) = at_ms.zip(at_ticks).filter(|_| ended) {
                    let pending = self
                        .logs
                        .iter()
                        .filter_map(|l| self.state_row(l))
                        .any(|r| r.ended_by(log, poll).is_some());
                    // 初回は過去の最後の終了を使い、前の確認で保留した終了だけを残す。
                    if first || !pending {
                        let mut row = self.row_at(log, at_ms, at_ticks);
                        row.read_ticks = Some(read_ticks);
                        row.local = log.package().is_some() && !moved;
                        row.moved = moved;
                        let launched_ticks = row.start_ticks(poll);
                        self.logs[index].ended = Some(EndedState {
                            at_ms,
                            at_ticks,
                            read_ticks,
                            launched_ticks,
                            store: poll.store_only().cloned(),
                            live: !first,
                        });
                    }
                }
                let log = &self.logs[index];
                let leave = previous.filter(|l| ended && l.kind == SlackLineKind::Leave);
                let startup_end = if self.checking_startup && log.install == regular {
                    // アンケートや招待の時刻で、直前の終了を上書きしない。
                    let end = match name.as_str() {
                        "NOT_STARTED" | "ENDING" => at_ms,
                        _ => leave.as_ref().and_then(|l| {
                            match stamp_at_start(l.at_text.as_deref()?) {
                                Stamp::Present { at_ms, .. } => Some(at_ms),
                                _ => None,
                            }
                        }),
                    };
                    // 後の状態の時刻が戻っていれば、時計が戻る前の終了を使わない。
                    end.or(log.startup_end)
                        .filter(|end| at_ms.is_none_or(|at| *end <= at))
                } else if local && !ended {
                    // Slack の再起動前の状態は未取得のままにする。
                    let exit = if first && self.checking_startup {
                        self.logs
                            .iter()
                            .find(|r| r.install == regular)
                            .and_then(|r| r.startup_end)
                    } else {
                        log.startup_end
                    };
                    at_ms.zip(at_ticks).and_then(|(at, ticks)| {
                        let mut row = self.row_at(log, at, ticks);
                        row.local = true;
                        exit.filter(|exit| *exit > at && row.running(poll) != Some(false))
                    })
                } else {
                    None
                };
                let log = &mut self.logs[index];
                log.startup_end = startup_end;
                log.store_end = false;
                log.huddle_state = Some(name);
                log.state_at_ms = at_ms;
                log.state_ticks = at_ticks;
                log.state_read_ticks = at_ticks.map(|_| read_ticks);
                log.initial_state = initial;
                log.local_state = local;
                log.moved_state = moved;
                // 判定に使わなかった退出の行も、直後に `STARTED` 以外の行があれば、この Slack の退出として使う。
                if let Some(leave) = leave {
                    log.room = Some(leave);
                }
            }
            return;
        }
        let Some((at_ms, at_ticks)) = at_ms.zip(at_ticks) else {
            self.logs[index].malformed = true;
            // マイクでの判定中は、Slack が動いていない間の行で、切り替えの理由を変えない。
            let held = self.mode == SlackMode::Microphone && poll.processes.is_empty();
            if !held && self.is_in_use(&self.logs[index], poll.processes) {
                self.switched_while_stopped = poll.processes.is_empty();
                self.switch_to_mic(SlackFallbackReason::BadTimestamp, poll);
            }
            return;
        };
        // 共有の行による参加とは別の Slack が書いたことがあるため、参加の判定に使わない。
        let after_split = self.is_after_split(&self.logs[index], at_ticks, poll);
        if !first && self.mode == SlackMode::Log && after_split {
            return;
        }
        if self.mode == SlackMode::Microphone && !self.is_not_found_fallback() {
            let (log, joined) = (&self.logs[index], kind == SlackLineKind::Join);
            if !first && joined && self.is_readable_join(log, at_ms, at_ticks, poll.processes) {
                self.return_to_log();
            } else if self.reason != Some(SlackFallbackReason::MicWhileIdle)
                || self.mic_since_ms != Some(START_CONFIRMED)
                || first && log.package().is_none()
            {
                return;
            }
        }
        let log = &mut self.logs[index];
        // 会議の開始が確定する前の退出の行を保留すると、参加していない録音で会議が始まる。
        if kind == SlackLineKind::Leave
            && self.in_huddle_since_ms == Some(START_CONFIRMED)
            && log.in_huddle_by_capture(poll.slack_capture_active)
        {
            log.pending_leave = Some(kept);
            return;
        }
        log.pending_leave = None;
        log.room = Some(kept);
        if kind == SlackLineKind::Join {
            log.join_at_ms = Some(at_ms);
            log.join_ticks = Some(at_ticks);
            log.initial_join = initial;
            log.join_read_ticks = Some(if log.initial_join {
                poll.read_ticks
            } else {
                read_ticks
            });
            log.moved_join = moved;
        }
    }

    /// 動いている Slack が書くログか。
    ///
    /// Slack が動いていないときと、どの Slack のプロセスか分からないときは、更新の時刻が最も新しいログとする。
    fn is_in_use(&self, log: &SlackLog, processes: &[SlackProcess]) -> bool {
        if log.install.is_none() || processes.iter().any(|process| self.writes(process, log)) {
            return true;
        }
        (processes.is_empty() || processes.iter().any(|p| p.install.is_none()))
            && self
                .newest_log()
                .is_some_and(|newest| newest.path == log.path)
    }

    /// 現在の書き込み先では、起動や最後の消失より前の更新を除く。
    fn writes(&self, process: &SlackProcess, log: &SlackLog) -> bool {
        if process.install == log.install {
            return process.install.is_some();
        }
        let Some(install) = &process.install else {
            return false;
        };
        let last = self.shared_periods.iter().rfind(|p| p.package == *install);
        if log.install != Some(SlackInstall::Regular) || last.is_some_and(|p| !p.is_open(install)) {
            return false;
        }
        let active_shared = last.is_some()
            && log.huddle_state.as_deref() == Some("STARTED")
            && log.room.is_some()
            && log.join_at_ms.is_some_and(|at| {
                let join = self.row(log, at);
                let after = |row: LogRow| {
                    row.can_write(process)
                        && process.started_ms.is_some_and(|started| {
                            let (launched, seen) =
                                self.process_launch_info(process).unwrap_or((started, None));
                            is_later_row(
                                launched,
                                seen,
                                row.at_ticks,
                                row.read_ticks.unwrap_or(row.at_ticks),
                                self.startup_ticks(),
                            )
                        })
                };
                after(join) && self.state_row(log).is_some_and(after)
            });
        log.updated_ms.is_none_or(|at| {
            self.process_launch_info(process)
                .is_none_or(|(launch, seen)| {
                    launch == at
                        || is_later_row(
                            launch,
                            seen,
                            at,
                            log.updated_read_ticks,
                            self.startup_ticks(),
                        )
                })
                && (active_shared || last.is_none_or(|p| p.from_ms < at))
                && (log.used != Some(false) || at <= self.last_poll_ms)
        })
    }

    fn has_row(
        &self,
        previous: &[u8],
        current: &[u8],
        from_ticks: i64,
        state: bool,
        read_ticks: i64,
    ) -> bool {
        raw_lines(previous)
            .chain(raw_lines(current))
            .any(|(_, _, line)| {
                (!state || is_state(&line))
                    && matches!(
                        stamp_at_start(&line),
                        Stamp::Present { at_ms, .. } if self.to_ticks_with_cap(at_ms, None, None, None, Some(read_ticks)).0 >= from_ticks
                    )
            })
    }

    fn row<'a>(&'a self, log: &'a SlackLog, at_ms: i64) -> LogRow<'a> {
        if log.join_at_ms == Some(at_ms) {
            let at_ticks = log.join_ticks.unwrap_or_else(|| self.to_ticks(at_ms));
            let mut row = self.row_at(log, at_ms, at_ticks);
            row.read_ticks = log.join_observed(self.startup_ticks());
            row
        } else {
            self.row_at(log, at_ms, self.to_ticks(at_ms))
        }
    }

    fn row_at<'a>(&'a self, log: &'a SlackLog, at_ms: i64, at_ticks: i64) -> LogRow<'a> {
        LogRow {
            log,
            at_ticks,
            read_ticks: None,
            watcher: self,
            local: false,
            moved: log.moved_join && log.join_at_ms == Some(at_ms),
        }
    }

    fn state_row<'a>(&'a self, log: &'a SlackLog) -> Option<LogRow<'a>> {
        let mut row = self.row_at(log, log.state_at_ms?, log.state_ticks?);
        row.read_ticks = log.state_read_ticks;
        row.local = log.local_state;
        row.moved = log.moved_state;
        Some(row)
    }

    /// 共有の参加中は、分割後に別の Slack が書いた可能性のある参加・退出を使わない。
    fn is_after_split(&self, log: &SlackLog, at_ticks: i64, poll: &Poll) -> bool {
        let has_join = log.room.as_ref().map(|r| r.kind) == Some(SlackLineKind::Join);
        let joined = has_join
            || (log.room.as_ref().map(|r| r.kind) == Some(SlackLineKind::Leave)
                && poll.slack_capture_active);
        let running = log
            .join_at_ms
            .and_then(|at| self.row(log, at).running(poll));
        let Some(row) = self.state_row(log) else {
            return false;
        };
        let after = |p: &SlackProcess| {
            let period = row.period(p.install.as_ref());
            period.is_some_and(|p| (has_join || !p.uncertain) && at_ticks >= p.until_ms)
                && self
                    .process_launch_ticks(p)
                    .is_none_or(|at| at < row.at_ticks)
        };
        joined && running == Some(true) && row.started(poll) && poll.processes.iter().any(after)
    }

    /// 専用ログの初回読み取り時に、通常版の場所に残る状態と照合する。
    #[cfg(test)]
    fn reconcile_store_startup(&mut self, poll: &Poll) {
        self.reconcile_store_startup_at(poll, poll.now_ms);
    }

    fn reconcile_store_startup_at(&mut self, poll: &Poll, until_ms: i64) {
        let Some(package) = poll.store_only() else {
            return;
        };
        let Some(period) = self
            .shared_periods
            .iter()
            .find(|p| p.package == *package && p.from_ms == i64::MIN && p.until_ms != i64::MAX)
        else {
            return;
        };
        let Some(regular) = self
            .logs
            .iter()
            .find(|l| l.install == Some(SlackInstall::Regular))
        else {
            return;
        };
        let Some(index) = self.logs.iter().position(|l| l.package() == Some(package)) else {
            return;
        };
        let store = &self.logs[index];
        let Some(join) = store.join_ticks else { return };
        if period.gap
            && period.until_ms == until_ms
            && !poll.slack_mic
            && !poll.slack_capture_active
            && regular.previous.is_some()
            && regular.huddle_state.is_none()
            && regular.updated_ms.is_some_and(|at| at > join)
        {
            // 共有ログの前世代にも状態が残っていない場合は、古い専用ログだけでは再開しない。
            self.logs[index].room = None;
        } else if poll.slack_capture_active
            && regular.initial_state
            && regular.huddle_state.as_deref() == Some("STARTED")
            && regular.state_ticks.is_some_and(|at| {
                store.state_ticks.is_some_and(|old| {
                    // 同じファイルの追記順は、時計を戻しても変わらない。
                    let later_in_file = || {
                        self.file_bounds
                            .iter()
                            .find(|entry| Some(entry.id) == store.identity)
                            .and_then(|h| h.state.zip(h.join))
                            .is_some_and(|(state, row)| {
                                state.position < row.position
                                    && state.ticks == old
                                    && row.ticks == join
                            })
                    };
                    old < at && (at < join || (join < old && later_in_file()))
                })
            })
            && store.huddle_state.as_deref() == Some("NOT_STARTED")
        {
            // 共有ログの参加後に専用ログへ移った参加には、移る前の終了を適用しない。
            self.logs[index].huddle_state = None;
        }
    }

    fn refresh_running_times(&mut self, index: usize, poll: &Poll) {
        let log = &self.logs[index];
        let running = |row: LogRow| row.running(poll) == Some(true);
        let before_join = log.join_at_ms.is_some_and(|at| running(self.row(log, at)));
        self.logs[index].slack_running_before_huddle_state =
            log.store_end && log.local_state && !poll.slack_mic
                || self.state_row(log).is_none_or(running);
        self.logs[index].slack_running_before_join = before_join;
    }

    fn refresh_running(&mut self, index: usize, poll: &Poll) {
        self.refresh_running_times(index, poll);
        self.logs[index].awaiting_startup_gap_audio =
            self.awaits_startup_gap_audio(&self.logs[index], poll);
    }

    /// 書き手が複数考えられる場合は、録音セッションの終了まで待つ。
    fn end_shared_huddles(&mut self, poll: &Poll) {
        if !poll.slack_capture_active {
            for log in &mut self.logs {
                if log.package().is_some() && log.startup_end.take().is_some() {
                    log.local_state = false;
                }
            }
        }
        // 同時に読んだ再参加には、専用ログに残る以前の終了を適用しない。
        let last = |l: &SlackLog| poll.slack_capture_active && l.package().is_none();
        let regular = self.logs.iter().position(last);
        let order = (0..self.logs.len()).filter(|i| Some(*i) != regular);
        for index in order.chain(regular) {
            let current = &self.logs[index];
            let Some(row) = self
                .state_row(current)
                .filter(|row| row.started(poll))
                .or_else(|| current.join_at_ms.map(|at| self.row(current, at)))
            else {
                continue;
            };
            let ended = self.logs.iter().enumerate().find_map(|(i, log)| {
                let (at_ms, at_ticks, read_ticks, single) = row.ended_by(log, poll)?;
                (single || !poll.slack_capture_active).then_some((i, at_ms, at_ticks, read_ticks))
            });
            if let Some((peer, at_ms, at_ticks, read_ticks)) = ended {
                let other = &mut self.logs[peer];
                other.store_end |= Some(peer) == regular;
                // 同じ専用ログで終了の後に読んだ参加は、共有ログの終了と独立に照合する。
                if other.huddle_state.as_deref() != Some("STARTED") {
                    other.local_state = true;
                }
                let rejoined = other.store_end && !other.local_state;
                let startup_ticks = self.startup_ticks();
                let log = &mut self.logs[index];
                if rejoined {
                    log.ended = None;
                }
                log.huddle_state = Some("NOT_STARTED".into());
                log.state_at_ms = Some(at_ms);
                log.state_ticks = Some(at_ticks);
                log.state_read_ticks = Some(read_ticks);
                log.initial_state = false;
                log.local_state = true;
                if log.join_ticks.is_none_or(|join| {
                    !is_later_row(
                        at_ticks,
                        Some(read_ticks),
                        join,
                        log.join_observed(startup_ticks).unwrap_or(join),
                        startup_ticks,
                    )
                }) {
                    (
                        log.room,
                        log.join_at_ms,
                        log.join_ticks,
                        log.join_read_ticks,
                        log.pending_leave,
                    ) = (None, None, None, None, None);
                }
            }
        }
    }

    /// 判定の様子に出すログを決める。
    /// 参加中のログ、最後に行を読んだログ、更新の時刻が最も新しいログの順に選ぶ。
    fn show(&mut self, joined: Option<usize>) {
        let shown = joined.map(|index| &self.logs[index]);
        self.shown = shown
            .or_else(|| self.shown_log())
            .or_else(|| self.newest_log())
            .map(|log| log.path.clone());
    }

    /// 更新の時刻が最も新しいログ。
    fn newest_log(&self) -> Option<&SlackLog> {
        self.logs.iter().max_by_key(|log| modified(&log.path))
    }

    fn shown_log(&self) -> Option<&SlackLog> {
        self.logs
            .iter()
            .find(|log| self.shown.as_ref() == Some(&log.path))
    }

    /// 判定の様子に出すログの場所が変わった回に、その種類を返す。
    fn take_log_switch(&mut self) -> Option<SlackLogLocation> {
        let log = self.shown_log().filter(|log| log.identity.is_some())?;
        let install = log.install.clone()?;
        if self.last_shown_install.as_ref() == Some(&install) {
            return None;
        }
        let location = install.location();
        self.last_shown_install.replace(install).map(|_| location)
    }

    fn view(&self) -> SlackView {
        SlackView {
            mode: self.mode,
            reason: self.reason,
            removed_huddle: self.removed_huddle,
            ..self.shown_log().map(SlackLog::view).unwrap_or_default()
        }
    }

    fn is_not_found_fallback(&self) -> bool {
        self.mode == SlackMode::Microphone && self.reason == Some(SlackFallbackReason::NotFound)
    }

    fn return_to_log(&mut self) {
        self.mode = SlackMode::Log;
        self.reason = None;
        self.switched_while_stopped = false;
        for log in &mut self.logs {
            log.malformed = false;
        }
    }

    fn switch_to_mic(&mut self, reason: SlackFallbackReason, poll: &mut Poll) {
        if self.mode == SlackMode::Microphone && self.reason == Some(reason) {
            return;
        }
        self.mode = SlackMode::Microphone;
        self.reason = Some(reason);
        poll.switched = Some(reason);
    }

    /// `at_ms` の参加の行が、マイクでの判定からログでの判定に戻す根拠になるか。
    fn is_readable_join(
        &self,
        log: &SlackLog,
        at_ms: i64,
        at_ticks: i64,
        processes: &[SlackProcess],
    ) -> bool {
        self.is_in_use(log, processes)
            && self.row_at(log, at_ms, at_ticks).start(processes).is_some()
    }

    /// `since_ms` からのマイクの使用が終わったときに、ログでの判定に戻すか。
    /// ログが見つからない間に確定した会議か、切り替えた後に参加の行を読んだ場合に戻す。
    /// Slack が動いていないときは、動いていた Slack が書いたログを優先し、更新の時刻が最も新しいものを見る。
    fn returns_after_mic(&self, since_ms: i64, processes: &[SlackProcess]) -> bool {
        let switched = |at: &i64| *at >= since_ms + MIC_FALLBACK_MS;
        let logs = self.logs.iter().filter(|log| log.is_evidence());
        let last = logs.max_by_key(|log| (log.used, modified(&log.path)));
        let joined = |log: &SlackLog| {
            log.join_at_ms
                .zip(log.join_ticks)
                .filter(|(_, ticks)| switched(ticks))
                .is_some_and(|(at, ticks)| match processes {
                    [] => last.is_some_and(|last| last.path == log.path),
                    running => self.is_readable_join(log, at, ticks, running),
                })
        };
        since_ms == START_CONFIRMED || self.logs.iter().any(joined)
    }

    /// 参加中でないのに Slack がマイクを 60 秒使ったら、マイクでの判定に切り替える。
    /// 切り替えた後に参加の行を読んでいれば、マイクの使用が終わったときにログでの判定に戻す。
    fn consider_mic(&mut self, in_huddle: bool, audio: bool, poll: &mut Poll) {
        if in_huddle || !audio {
            let since = self.mic_since_ms.take();
            if self.reason == Some(SlackFallbackReason::MicWhileIdle)
                && since.is_some_and(|since| self.returns_after_mic(since, poll.processes))
            {
                self.return_to_log();
            }
            return;
        }
        // ほかの人の行でログでの判定に戻っても続けられるよう、マイクでの判定中も数える。
        let since = *self.mic_since_ms.get_or_insert(poll.now_ms);
        if self.mode == SlackMode::Log && poll.now_ms.saturating_sub(since) >= MIC_FALLBACK_MS {
            self.switch_to_mic(SlackFallbackReason::MicWhileIdle, poll);
        }
    }
}

/// 1 つの場所のログから、1 回に読んだ行。
struct Rows {
    audio_active: bool,
    read_ticks: i64,
    previous_id: Option<FileId>,
    current_offset: u64,
    /// 初回に開いたファイルの更新時刻。
    modified_ms: Option<i64>,
    /// 前の世代の行が通常版の場所から移ったファイルのものか。
    moved: bool,
    /// 今回の読み取り前のオフセット。
    prev_offset: u64,
    /// 前の世代のファイルの既読位置と単調時刻の上限。
    prev_bound: Option<(u64, i64)>,
    /// 現在のファイルが過去に読まれていた場合の、読んだ位置と単調時刻の上限。
    curr_bound: Option<(u64, i64)>,
    previous: Vec<u8>,
    current: Vec<u8>,
    /// 切り替えを判定するまで、ログには読み取り前の識別を残す。
    identity: FileId,
}

fn prior_read(bound: Option<(u64, i64)>, pos: u64) -> Option<i64> {
    bound.and_then(|(seen, limit)| (pos < seen).then_some(limit))
}

/// 変換前のバイト位置を保ったまま、改行単位で行を切り出す。
fn raw_lines(bytes: &[u8]) -> impl Iterator<Item = (u64, u64, std::borrow::Cow<'_, str>)> {
    let mut pos = 0u64;
    bytes.split_inclusive(|&b| b == b'\n').map(move |slice| {
        let start = pos;
        let len = slice.len() as u64;
        pos += len;
        let trimmed = slice
            .iter()
            .rposition(|b| !matches!(b, b'\r' | b'\n'))
            .map_or(&[][..], |last| &slice[..=last]);
        (start, len, String::from_utf8_lossy(trimmed))
    })
}

#[derive(Clone, Copy, Default)]
struct LineOrigin {
    first: bool,
    moved: bool,
    initial: bool,
}

struct Entry<'a> {
    line: std::borrow::Cow<'a, str>,
    file: FileId,
    position: u64,
    moved: bool,
    bound: Option<i64>,
    appended: bool,
    initial: bool,
    stamp: Option<ReadStamp>,
    fallback: Option<ReadStamp>,
}

impl Rows {
    /// 世代ごとにファイル先頭からの変換前のバイト位置で既読の行と追記を区別する。
    fn entries(&self, initial_sizes: &[(FileId, u64)]) -> Vec<Entry<'_>> {
        let mut entries = Vec::new();
        for (bytes, file, base, moved, limit) in [
            (
                self.previous.as_slice(),
                self.previous_id.unwrap_or(self.identity),
                self.prev_offset,
                self.moved,
                self.prev_bound,
            ),
            (
                self.current.as_slice(),
                self.identity,
                self.current_offset,
                false,
                self.curr_bound,
            ),
        ] {
            let initial_size = initial_sizes
                .iter()
                .find(|(id, _)| *id == file)
                .map_or(0, |(_, len)| *len);
            for (rel_pos, raw_len, line) in raw_lines(bytes) {
                let pos = base + rel_pos;
                let bound = prior_read(limit, pos);
                entries.push(Entry {
                    line,
                    file,
                    position: pos,
                    moved,
                    bound,
                    appended: limit.is_some() && bound.is_none(),
                    // 確認中に改行が書かれた行は追記として扱う。
                    initial: pos + raw_len <= initial_size,
                    stamp: None,
                    fallback: None,
                });
            }
        }
        entries
    }
}

fn env_path(key: &str) -> PathBuf {
    std::env::var_os(key).map(PathBuf::from).unwrap_or_default()
}

/// 最初の、時刻のある行の識別・位置・時刻（UNIX ミリ秒）。
fn first_row_with_id(path: &Path) -> Option<(FileId, u64, i64)> {
    let file = open_shared(path).ok()?;
    let id = file_identity(&file).ok()?;
    let chunk = read_until_last_newline(&file, 0).ok()?;
    first_stamp(&chunk.current).map(|(pos, at)| (id, pos, at))
}

fn first_stamp(bytes: &[u8]) -> Option<(u64, i64)> {
    for (pos, _, line) in raw_lines(bytes) {
        if let Some(at_ms) = line
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
            .and_then(|(inside, _)| parse_stamp(inside))
        {
            return Some((pos, at_ms));
        }
    }
    None
}

/// 初めて読むログ。今のファイルに参加か `huddleState` の行が無ければ、前のファイルも読む。
/// 退出の行や新しい `huddleState` が残るよう、前のファイル、今のファイルの順に並べる。
fn read_first(path: &Path, previous_file: impl FnOnce(FileId)) -> io::Result<(FileId, Chunk)> {
    let file = open_shared(path)?;
    let id = file_identity(&file)?;
    let mut current = read_until_last_newline(&file, 0)?;
    current.modified_ms = file
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|at| i64::try_from(at.as_millis()).ok());
    let joined = |line: &str| classify(line) == Some(SlackLineKind::Join);
    if raw_lines(&current.current).any(|(_, _, line)| joined(&line))
        && raw_lines(&current.current).any(|(_, _, line)| is_state(&line))
    {
        return Ok((id, current));
    }
    let Ok(file) = open_shared(&path.with_file_name(ROTATED_FILE_NAME)) else {
        return Ok((id, current));
    };
    let previous = file_identity(&file)?;
    if previous == id {
        return Ok((id, current));
    }
    let prev = read_until_last_newline(&file, 0)?.current;
    previous_file(previous);
    current.previous = prev;
    Ok((id, current))
}

/// `install` の Slack が、自分の場所に持つログ。
fn own_log(roots: &LogRoots, install: &SlackInstall) -> Option<SlackLog> {
    let LogRoots::System {
        local_app_data,
        app_data,
    } = roots
    else {
        return None;
    };
    let path = install
        .dedicated_log(&local_app_data.join("Packages"))
        .unwrap_or_else(|| regular_log(app_data));
    SlackLog::at(path, Some(install.clone()))
}

/// 見つかったログを、更新の時刻の古い順に返す。
fn candidate_logs(roots: &LogRoots) -> Vec<SlackLog> {
    let local_app_data = match roots {
        LogRoots::Directory(dir) => {
            return SlackLog::at(dir.join(LOG_FILE_NAME), None)
                .into_iter()
                .collect();
        }
        LogRoots::System { local_app_data, .. } => local_app_data,
    };
    let mut found: Vec<_> = fs::read_dir(local_app_data.join("Packages"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let install = SlackInstall::from_package_folder(&entry.file_name().to_string_lossy())?;
            SlackLog::at(package_log(&entry.path()), Some(install))
        })
        .chain(own_log(roots, &SlackInstall::Regular))
        .collect();
    found.sort_by_key(|log| modified(&log.path));
    found
}

fn modified(path: &Path) -> Option<SystemTime> {
    path.metadata().and_then(|meta| meta.modified()).ok()
}

fn regular_log(app_data: &Path) -> PathBuf {
    app_data.join("Slack/logs/default").join(LOG_FILE_NAME)
}

fn package_log(package_dir: &Path) -> PathBuf {
    regular_log(&package_dir.join("LocalCache/Roaming"))
}

fn classify(line: &str) -> Option<SlackLineKind> {
    if !line.contains("[HUDDLES]") {
        return None;
    }
    [
        ("sh_room_join,", SlackLineKind::Join),
        ("sh_room_leave,", SlackLineKind::Leave),
        ("huddleState", SlackLineKind::HuddleState),
    ]
    .into_iter()
    .find_map(|(key, kind)| line.contains(key).then_some(kind))
}

fn is_state(line: &str) -> bool {
    classify(line) == Some(SlackLineKind::HuddleState) && state_name(line).is_some()
}

enum Stamp {
    Present { at_ms: i64, text: String },
    Absent,
    Malformed,
}

fn stamp_at_start(line: &str) -> Stamp {
    let Some(rest) = line.strip_prefix('[') else {
        return Stamp::Absent;
    };
    let Some((inside, _)) = rest.split_once(']') else {
        return Stamp::Malformed;
    };
    match parse_stamp(inside) {
        Some(at_ms) => Stamp::Present {
            at_ms,
            text: format!("[{inside}]"),
        },
        None => Stamp::Malformed,
    }
}

/// `[MM/DD/YY, HH:MM:SS:mmm]` の中身を、PC のローカル時刻として UNIX ミリ秒にする。
fn parse_stamp(inside: &str) -> Option<i64> {
    let (date, time) = inside.split_once(", ")?;
    let mut dates = date.split('/');
    let month = fixed_digits(dates.next()?, 2)?;
    let day = fixed_digits(dates.next()?, 2)?;
    let year = fixed_digits(dates.next()?, 2)?;
    if dates.next().is_some() {
        return None;
    }
    let mut times = time.split(':');
    let hour = fixed_digits(times.next()?, 2)?;
    let minute = fixed_digits(times.next()?, 2)?;
    let second = fixed_digits(times.next()?, 2)?;
    let millis = fixed_digits(times.next()?, 3)?;
    if times.next().is_some() {
        return None;
    }
    let naive = NaiveDate::from_ymd_opt(2000 + year as i32, month, day)?
        .and_hms_milli_opt(hour, minute, second, millis)?;
    Local
        .from_local_datetime(&naive)
        .single()
        .map(|local| local.timestamp_millis())
}

fn fixed_digits(text: &str, len: usize) -> Option<u32> {
    if text.len() != len || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn state_name(line: &str) -> Option<String> {
    let rest = line.split("huddleState").nth(1)?;
    let mut name = String::new();
    for ch in rest.trim_start().chars() {
        if name.len() >= 64 || !(ch.is_ascii_alphanumeric() || ch == '_') {
            break;
        }
        name.push(ch);
    }
    (!name.is_empty()).then_some(name)
}

struct Chunk {
    rotated: bool,
    modified_ms: Option<i64>,
    previous: Vec<u8>,
    current: Vec<u8>,
    next_offset: u64,
}

impl Chunk {
    fn has_content(&self) -> bool {
        raw_lines(&self.previous)
            .chain(raw_lines(&self.current))
            .any(|(_, _, line)| !line.trim().is_empty())
    }
}

fn read_until_last_newline(file: &File, offset: u64) -> io::Result<Chunk> {
    let mut bytes = read_bytes(file, offset)?;
    match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(pos) => {
            bytes.truncate(pos + 1);
            Ok(Chunk {
                rotated: false,
                modified_ms: None,
                previous: Vec::new(),
                current: bytes,
                next_offset: offset + pos as u64 + 1,
            })
        }
        None => Ok(Chunk {
            rotated: false,
            modified_ms: None,
            previous: Vec::new(),
            current: Vec::new(),
            next_offset: offset,
        }),
    }
}

fn read_bytes(file: &File, offset: u64) -> io::Result<Vec<u8>> {
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn open_shared(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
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

/// 同じ Windows セッションで動いている `slack.exe` のインストール先と起動時刻。
pub fn running_slack_processes() -> Option<Vec<SlackProcess>> {
    #[cfg(windows)]
    {
        windows_processes::list("slack.exe")
    }
    #[cfg(not(windows))]
    {
        Some(Vec::new())
    }
}

#[cfg(any(windows, test))]
struct ProcessEntry {
    pid: u32,
    session_id: Option<u32>,
}

#[cfg(any(windows, test))]
fn read_session_processes(
    entries: Vec<ProcessEntry>,
    session_id: u32,
    mut read: impl FnMut(u32) -> Option<SlackProcess>,
) -> Vec<SlackProcess> {
    entries
        .into_iter()
        .filter(|entry| entry.session_id == Some(session_id))
        .filter_map(|entry| read(entry.pid))
        .collect()
}

#[cfg(windows)]
mod windows_processes {
    use super::{read_session_processes, ProcessEntry, SlackProcess};
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, FILETIME, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE,
    };
    use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSEnumerateProcessesExW, WTSFreeMemoryExW, WTSTypeProcessInfoLevel0,
        WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub(super) fn list(executable: &str) -> Option<Vec<SlackProcess>> {
        let session = process_session(std::process::id())?;
        let entries =
            enumerate_session(executable, session).or_else(|| enumerate_snapshot(executable))?;
        let mut path = vec![0u16; 32_768];
        Some(read_session_processes(entries, session, |pid| {
            let details = read_process(pid, executable, session, &mut path)?;
            Some(
                SlackProcess::from_image_path(details.path.as_deref(), details.started_ms)
                    .with_pid(pid),
            )
        }))
    }

    fn process_session(pid: u32) -> Option<u32> {
        let mut session = 0;
        (unsafe { ProcessIdToSessionId(pid, &mut session) } != 0).then_some(session)
    }

    fn enumerate_session(executable: &str, session: u32) -> Option<Vec<ProcessEntry>> {
        struct WtsProcesses {
            pointer: *mut WTS_PROCESS_INFOW,
            count: u32,
        }

        impl Drop for WtsProcesses {
            fn drop(&mut self) {
                unsafe {
                    WTSFreeMemoryExW(WTSTypeProcessInfoLevel0, self.pointer.cast(), self.count);
                }
            }
        }

        let mut level = 0;
        let mut pointer = std::ptr::null_mut();
        let mut count = 0;
        // 現在のセッションに限れば、別のユーザーのプロセスを列挙する管理者権限は不要。
        if unsafe {
            WTSEnumerateProcessesExW(
                WTS_CURRENT_SERVER_HANDLE,
                &mut level,
                session,
                &mut pointer,
                &mut count,
            )
        } == 0
        {
            return None;
        }
        if pointer.is_null() {
            return Some(Vec::new());
        }
        let processes = WtsProcesses {
            pointer: pointer.cast(),
            count,
        };
        let entries =
            unsafe { std::slice::from_raw_parts(processes.pointer, processes.count as usize) };
        let name: Vec<u16> = executable.encode_utf16().collect();
        Some(
            entries
                .iter()
                .filter_map(|entry| {
                    if entry.pProcessName.is_null() {
                        return None;
                    }
                    // WTS が返すプロセス名は、終端が NUL の UTF-16 文字列。
                    let matches = unsafe {
                        CompareStringOrdinal(
                            entry.pProcessName,
                            -1,
                            name.as_ptr(),
                            name.len() as i32,
                            1,
                        )
                    } == CSTR_EQUAL;
                    matches.then_some(ProcessEntry {
                        pid: entry.ProcessId,
                        session_id: Some(entry.SessionId),
                    })
                })
                .collect(),
        )
    }

    fn enumerate_snapshot(executable: &str) -> Option<Vec<ProcessEntry>> {
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return None;
        }
        let mut processes = Vec::new();
        loop {
            let exe = &entry.szExeFile;
            let end = exe.iter().position(|&unit| unit == 0).unwrap_or(exe.len());
            if String::from_utf16_lossy(&exe[..end]).eq_ignore_ascii_case(executable) {
                processes.push(ProcessEntry {
                    pid: entry.th32ProcessID,
                    session_id: process_session(entry.th32ProcessID),
                });
            }
            if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
                break;
            }
        }
        Some(processes)
    }

    #[derive(Default)]
    struct ProcessDetails {
        path: Option<String>,
        started_ms: Option<i64>,
    }

    fn read_process(
        pid: u32,
        executable: &str,
        session: u32,
        path: &mut [u16],
    ) -> Option<ProcessDetails> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            // 列挙できた同じセッションの PID は、アクセス拒否なら起動中の可能性を残す。
            return (io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32))
                .then(ProcessDetails::default);
        }
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        let handle = process.as_raw_handle();
        if process_session(pid).is_some_and(|observed| observed != session) {
            return None;
        }
        let mut size = path.len() as u32;
        let exe_path = (unsafe {
            QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut size)
        } != 0)
            .then(|| String::from_utf16_lossy(&path[..size as usize]));
        // 列挙と OpenProcess の間に PID が再利用された場合に備え、同じハンドルから名前と時刻を読む。
        if exe_path
            .as_deref()
            .is_some_and(|path| !crate::meetings::exe_name(path).eq_ignore_ascii_case(executable))
        {
            return None;
        }
        let started_ms = process_started_ms(handle);
        let mut exit_code = 0;
        if unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0
            && exit_code != STILL_ACTIVE as u32
        {
            return None;
        }
        Some(ProcessDetails {
            path: exe_path,
            started_ms,
        })
    }

    fn process_started_ms(handle: HANDLE) -> Option<i64> {
        let mut created = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Some(crate::mic_store::filetime_to_unix_ms(ticks))
    }

    /// テストプロセスを同じセッションに列挙し、実行ファイルのパスと起動時刻を読む。
    // [MTG-239]
    #[cfg(test)]
    #[test]
    fn reads_the_current_windows_process_image_start_and_session() {
        let pid = std::process::id();
        let session = process_session(pid).expect("テストプロセスのセッション ID");
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy();
        let entries = enumerate_session(&name, session).expect("現在のセッションのプロセス一覧");
        let entry = entries
            .iter()
            .find(|entry| entry.pid == pid)
            .expect("一覧のテストプロセス");
        assert_eq!(entry.session_id, Some(session));
        assert!(list(&name).unwrap().iter().any(|p| p.pid == pid));
        assert!(enumerate_snapshot(&name)
            .unwrap()
            .iter()
            .any(|entry| entry.pid == pid && entry.session_id == Some(session)));

        let mut buffer = vec![0u16; 32_768];
        let details = read_process(entry.pid, &name, session, &mut buffer).unwrap();
        let actual = std::fs::canonicalize(details.path.unwrap()).unwrap();
        assert_eq!(actual, std::fs::canonicalize(exe).unwrap());
        let started = details.started_ms.expect("テストプロセスの起動時刻");
        assert!(started > 0 && started <= chrono::Utc::now().timestamp_millis());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl SlackView {
        /// テストだけが使う。録音セッションは見ていないものとして、参加中かを返す。
        ///
        /// 参加の行があり、その時刻より前から `slack.exe` が動いているときは参加中。
        /// 退出の行のあとに続ける条件は [`Self::in_huddle_with_capture`]。
        pub fn in_huddle(&self) -> bool {
            self.in_huddle_with_capture(false)
        }
    }

    impl SlackWatcher {
        /// テストだけが使う。録音セッションは見ていないものとして、ログを 1 回読む。
        ///
        /// `now_ms` は調べた時刻、`slack_mic` は Slack がマイクを使っているか、
        /// `slack_exe_started_ms` は動いている `slack.exe` のうち最も早い起動時刻（UNIX ミリ秒。無ければ `None`）。
        pub fn poll(
            &mut self,
            now_ms: i64,
            slack_mic: bool,
            slack_exe_started_ms: Option<i64>,
        ) -> SlackUpdate {
            self.poll_with_capture(now_ms, slack_mic, slack_exe_started_ms, false)
        }

        fn poll_with_capture(
            &mut self,
            now_ms: i64,
            slack_mic: bool,
            slack_exe_started_ms: Option<i64>,
            slack_capture_active: bool,
        ) -> SlackUpdate {
            let process = slack_exe_started_ms.map(SlackProcess::simulated);
            self.poll_with_processes(now_ms, slack_mic, process.as_slice(), slack_capture_active)
        }
    }
    use std::time::Duration;

    fn join_line() -> String {
        "[11/28/26, 13:22:33:760] info: [HUDDLES] (TSECRET123) sh_room_join, channelId: CSECRET456, participants: 1\n".into()
    }

    fn started_join_lines() -> String {
        format!("{}{}", state_line_named("STARTED"), join_line())
    }

    fn join_line_at(stamp: &str) -> String {
        format!(
            "[{stamp}] info: [HUDDLES] (TSECRET123) sh_room_join, channelId: CSECRET456, participants: 1\n"
        )
    }

    fn leave_line_at(stamp: &str) -> String {
        format!(
            "[{stamp}] info: [HUDDLES] (TSECRET123) sh_room_leave, channelId: CSECRET456, participants: 0\n"
        )
    }

    fn state_line_at(stamp: &str, name: &str) -> String {
        format!(
            "[{stamp}] info: [HUDDLES] updateActiveHuddleReference huddleState {name}, substate OTHER\n"
        )
    }

    fn leave_line() -> String {
        "[11/28/26, 13:40:26:408] info: [HUDDLES] (TSECRET123) sh_room_leave, channelId: CSECRET456, participants: 0\n".into()
    }

    fn state_line() -> String {
        "[HUDDLES] updateActiveHuddleReference huddleState STARTED, substate OTHER, optimisticState NONE\n".into()
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn watcher(path: &Path) -> SlackWatcher {
        SlackWatcher::override_dir(path)
    }

    fn assert_no_secrets(view: &SlackView) {
        let dump = format!("{view:?}");
        assert!(!dump.contains("SECRET"), "{dump}");
        assert!(!dump.contains("channelId"), "{dump}");
        assert!(!dump.contains("participants"), "{dump}");
    }

    /// 参加と退出の行を見分け、ID は残さない。時刻は PC のローカル時刻として読む。
    // [MTG-050][MTG-053][LOG-048][SEC-016]
    #[test]
    fn join_and_leave_lines_keep_only_the_kind_and_the_time() {
        let folder = dir();
        fs::write(folder.path().join(LOG_FILE_NAME), started_join_lines()).unwrap();
        let mut slack = watcher(folder.path());
        let update = slack.poll(0, false, Some(0));
        assert!(update.view.in_huddle());
        assert_eq!(update.view.room.as_ref().unwrap().kind, SlackLineKind::Join);
        assert_eq!(
            update.view.room.as_ref().unwrap().at_text.as_deref(),
            Some("[11/28/26, 13:22:33:760]")
        );
        let expected = Local
            .from_local_datetime(
                &NaiveDate::from_ymd_opt(2026, 11, 28)
                    .unwrap()
                    .and_hms_milli_opt(13, 22, 33, 760)
                    .unwrap(),
            )
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(parse_stamp("11/28/26, 13:22:33:760"), Some(expected));
        assert_no_secrets(&update.view);

        fs::write(
            folder.path().join(LOG_FILE_NAME),
            format!("{}{}", started_join_lines(), leave_line()),
        )
        .unwrap();
        let mut again = watcher(folder.path());
        let left = again.poll(0, false, Some(0));
        assert!(!left.view.in_huddle());
        assert_eq!(left.view.room.as_ref().unwrap().kind, SlackLineKind::Leave);
        assert_no_secrets(&left.view);
    }

    /// 参加の行より前から slack.exe が動いていなければ、候補にしない。招待（参加の行が無い）もしない。
    // [MTG-214][MTG-223]
    #[test]
    fn a_join_without_an_earlier_slack_process_is_not_a_huddle() {
        let folder = dir();
        fs::write(folder.path().join(LOG_FILE_NAME), started_join_lines()).unwrap();
        let mut slack = watcher(folder.path());
        let late = slack.poll(0, false, Some(i64::MAX));
        assert!(!late.view.in_huddle());
        assert!(!late.view.slack_running_before_join);
        assert_eq!(late.view.huddle_state, None);
        assert_eq!(late.view.mode, SlackMode::Log);

        let mut missing = watcher(folder.path());
        let none = missing.poll(0, false, None);
        assert!(!none.view.in_huddle());

        fs::write(folder.path().join(LOG_FILE_NAME), state_line()).unwrap();
        let mut invite = watcher(folder.path());
        let only_state = invite.poll(0, false, Some(0));
        assert!(!only_state.view.in_huddle());
        assert_eq!(only_state.view.huddle_state.as_deref(), Some("STARTED"));
        assert_eq!(
            only_state.view.last_line.as_ref().unwrap().kind,
            SlackLineKind::HuddleState
        );
        assert_no_secrets(&only_state.view);
    }

    /// 起動したときは末尾の参加と退出を使い、無ければ 1 つ前のファイルも見る。続きは前回の位置から読む。
    // [MTG-094][MTG-096]
    #[test]
    fn startup_reads_the_tail_and_the_previous_file_and_later_reads_continue() {
        let folder = dir();
        fs::write(folder.path().join(ROTATED_FILE_NAME), started_join_lines()).unwrap();
        fs::write(folder.path().join(LOG_FILE_NAME), "info: ready\n").unwrap();
        let mut slack = watcher(folder.path());
        assert!(
            slack.poll(0, false, Some(0)).view.in_huddle(),
            "前のファイルの参加と STARTED を使う"
        );

        let current = folder.path().join(LOG_FILE_NAME);
        fs::write(folder.path().join(ROTATED_FILE_NAME), leave_line()).unwrap();
        fs::write(&current, started_join_lines()).unwrap();
        let mut fresh = watcher(folder.path());
        assert!(
            fresh.poll(0, false, Some(0)).view.in_huddle(),
            "今のファイルに参加と huddleState があれば、前のファイルは見ない"
        );

        let mut extra = started_join_lines();
        extra.push_str(&leave_line());
        fs::write(&current, &extra).unwrap();
        fs::rename(&current, folder.path().join(ROTATED_FILE_NAME)).unwrap();
        fs::write(&current, state_line()).unwrap();
        let rotated = fresh.poll(2_000, false, Some(0));
        assert!(
            !rotated.view.in_huddle(),
            "回ったファイルの残りを読んでから、新しいファイルを読む"
        );
        assert_eq!(rotated.view.huddle_state.as_deref(), Some("STARTED"));
        assert_eq!(
            rotated.view.last_line.as_ref().unwrap().kind,
            SlackLineKind::HuddleState
        );
        fs::rename(&current, folder.path().join("moved.log")).unwrap();
    }

    /// 起動時は、今のファイルに参加の行が無いとき、前のファイルの参加と STARTED も読む。
    /// 今のファイルの退出は残し、STARTED で録音セッションが Active の間は参加中のままにする。
    /// 今のファイルのあとの状態の名前が STARTED でなければ、前のファイルの STARTED では残さない。
    // [MTG-220][MTG-222][MTG-096][MTG-097]
    #[test]
    fn startup_holds_a_leave_when_join_and_started_are_only_in_the_previous_file() {
        let folder = dir();
        let mut previous = join_line();
        previous.push_str(&state_line_named("STARTED"));
        fs::write(folder.path().join(ROTATED_FILE_NAME), previous).unwrap();
        fs::write(folder.path().join(LOG_FILE_NAME), leave_line()).unwrap();

        let mut slack = watcher(folder.path());
        let held = slack.poll_with_capture(0, true, Some(0), true);
        assert!(
            held.view.in_huddle_with_capture(true),
            "前のファイルの参加と STARTED で、今のファイルの退出を保留する"
        );
        assert!(
            !held.view.in_huddle(),
            "録音セッションを見ない判定では、退出の行で参加中をやめる"
        );
        assert!(held.view.slack_running_before_join);
        assert_eq!(held.view.huddle_state.as_deref(), Some("STARTED"));
        assert_eq!(held.view.room.as_ref().unwrap().kind, SlackLineKind::Leave);
        assert_no_secrets(&held.view);

        let mut current = leave_line();
        current.push_str(&state_line_named("NOT_STARTED"));
        fs::write(folder.path().join(LOG_FILE_NAME), current).unwrap();
        let mut ended = watcher(folder.path());
        let over = ended.poll_with_capture(0, false, Some(0), true);
        assert!(
            !over.view.in_huddle_with_capture(true),
            "今のファイルの STARTED 以外は、前のファイルの STARTED より新しい"
        );
        assert_eq!(over.view.huddle_state.as_deref(), Some("NOT_STARTED"));
        assert!(
            over.view.slack_running_before_join,
            "参加の行は前のファイルから読む"
        );
    }

    /// 起動時は、今のファイルに参加の行と huddleState の行の両方があれば前のファイルを読まない。
    /// 前のファイルの不正な行や古い STARTED を拾わず、今のファイルの退出を録音セッション Active で保留しない。
    // [MTG-096]
    #[test]
    fn startup_skips_previous_file_when_current_file_has_join_and_huddle_state() {
        let folder = dir();
        let mut previous = String::from("[HUDDLES] sh_room_join, channelId: C1, participants: 1\n");
        previous.push_str(&state_line_named("STARTED"));
        fs::write(folder.path().join(ROTATED_FILE_NAME), previous).unwrap();
        let mut current = join_line();
        current.push_str(&state_line_named("NOT_STARTED"));
        current.push_str(&leave_line());
        fs::write(folder.path().join(LOG_FILE_NAME), current).unwrap();

        let mut slack = watcher(folder.path());
        let polled = slack.poll_with_capture(0, true, Some(0), true);
        assert_eq!(
            polled.switched_to_microphone, None,
            "参加の行と huddleState の行が両方あるため、前のファイルを読まない"
        );
        assert!(!polled.returned_to_log);
        assert_eq!(polled.view.huddle_state.as_deref(), Some("NOT_STARTED"));
        assert!(
            !polled.view.in_huddle_with_capture(true),
            "前のファイルの STARTED で今のファイルの退出を保留しない"
        );
        assert_eq!(
            polled.view.room.as_ref().unwrap().kind,
            SlackLineKind::Leave
        );
        assert!(polled.view.slack_running_before_join);
    }

    /// 見つからない間は 60 秒ごとに探し、複数あるときは更新が新しいログを使う。
    // [MTG-049][MTG-052][MTG-088][MTG-089]
    #[test]
    fn missing_logs_are_retried_and_the_newest_log_wins() {
        let folder = dir();
        let mut slack = watcher(folder.path());
        let missing = slack.poll(0, false, Some(0));
        assert_eq!(
            missing.switched_to_microphone,
            Some(SlackFallbackReason::NotFound)
        );
        assert!(missing.view.uses_microphone());
        fs::write(folder.path().join(LOG_FILE_NAME), started_join_lines()).unwrap();
        let soon = slack.poll(1_000, false, Some(0));
        assert!(
            soon.view.uses_microphone(),
            "60 秒たたないうちは探し直さない"
        );
        let found = slack.poll(SEARCH_INTERVAL_MS, false, Some(0));
        assert!(found.returned_to_log);
        assert!(found.view.in_huddle());

        let root = dir();
        let local = root.path().join("local");
        let older = package_log(&local.join("Packages").join("91750D7E.Slack_publisher"));
        let newer = package_log(
            &local
                .join("Packages")
                .join("com.tinyspeck.slackdesktop_publisher"),
        );
        let regular = root
            .path()
            .join("roaming")
            .join("Slack")
            .join("logs")
            .join("default")
            .join(LOG_FILE_NAME);
        for path in [&older, &newer, &regular] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&older, leave_line()).unwrap();
        fs::write(&newer, "info: ready\n").unwrap();
        fs::write(&regular, started_join_lines()).unwrap();
        // Windows では、読み取り専用で開いたファイルの更新時刻を変えられない。
        let touch = |path: &Path, secs: u64| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        touch(&older, 10);
        touch(&newer, 20);
        touch(&regular, 30);
        let mut search = SlackWatcher::with_roots(local, root.path().join("roaming"));
        assert!(
            search.poll(0, false, Some(0)).view.in_huddle(),
            "更新が新しい通常版のログを使う"
        );
    }

    /// 時刻の形が合わない参加の行と、参加中でない 60 秒のマイク使用で、マイクの判定に切り替え、次の参加で戻す。
    /// 時刻の無い続きの行は、形の変化に数えない。
    // [MTG-114][MTG-117][MTG-120]
    #[test]
    fn a_bad_timestamp_or_a_long_mic_use_switches_and_a_join_returns() {
        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        fs::write(&log, "    at Object.join (app.js:1)\n").unwrap();
        let mut slack = watcher(folder.path());
        let ignored = slack.poll(0, false, Some(0));
        assert_eq!(ignored.view.mode, SlackMode::Log);
        assert!(ignored.switched_to_microphone.is_none());

        fs::write(
            &log,
            "[HUDDLES] (TSECRET) sh_room_join, channelId: CSECRET, participants: 1\n",
        )
        .unwrap();
        let mut broken = watcher(folder.path());
        let bad = broken.poll(0, false, Some(0));
        assert_eq!(
            bad.switched_to_microphone,
            Some(SlackFallbackReason::BadTimestamp)
        );
        assert!(bad.view.uses_microphone());
        assert_no_secrets(&bad.view);

        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(started_join_lines().as_bytes()).unwrap();
        drop(file);
        let back = broken.poll(2_000, false, Some(0));
        assert!(back.returned_to_log);
        assert!(back.view.in_huddle());

        fs::write(&log, leave_line()).unwrap();
        let mut idle = watcher(folder.path());
        assert_eq!(idle.poll(0, true, Some(0)).view.mode, SlackMode::Log);
        assert_eq!(
            idle.poll(MIC_FALLBACK_MS - 1, true, Some(0)).view.mode,
            SlackMode::Log
        );
        let switched = idle.poll(MIC_FALLBACK_MS, true, Some(0));
        assert_eq!(
            switched.switched_to_microphone,
            Some(SlackFallbackReason::MicWhileIdle)
        );
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(started_join_lines().as_bytes()).unwrap();
        drop(file);
        let returned = idle.poll(MIC_FALLBACK_MS + 2_000, false, Some(0));
        assert!(returned.returned_to_log);
        assert!(returned.view.in_huddle());
    }

    /// 起動時刻が読めない間は参加の行で会議を分割せず、マイクの使用終了後に通常の猶予で終える。
    // [MTG-008][LOG-049][MTG-117][MTG-120]
    #[test]
    fn unreadable_start_keeps_one_microphone_meeting_until_mic_use_ends() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, MicUser, Observation};
        use std::io::Write;

        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        let mut file = File::create(&log).unwrap();
        let mut slack = watcher(folder.path());
        let mut tracker = MeetingTracker::default();
        let mut events = Vec::new();
        let mut joined = None;
        for now in (0..=200_000).step_by(2_000) {
            if now == 100_000 {
                file.write_all(join_line().as_bytes()).unwrap();
            }
            let mic = now <= 180_000;
            let update = slack.poll_with_processes(now, mic, &[SlackProcess::default()], mic);
            if now == MIC_FALLBACK_MS {
                assert_eq!(
                    update.switched_to_microphone,
                    Some(SlackFallbackReason::MicWhileIdle)
                );
            }
            if now == 100_000 {
                joined = Some(update.clone());
            }
            let observation = Observation {
                slack: Some(update.view),
                mic_users: vec![MicUser {
                    id: "slack.exe".into(),
                    in_use: mic,
                }],
                ..Observation::default()
            };
            if let Some(event) = tracker.observe(&observation, None, now) {
                events.push((now, event));
            }
        }
        assert_eq!(
            events,
            [
                (64_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                (200_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
            ]
        );
        let joined = joined.unwrap();
        assert!(joined.view.uses_microphone());
        assert_eq!(joined.view.reason, Some(SlackFallbackReason::MicWhileIdle));
        assert_eq!(joined.view.last_line.unwrap().kind, SlackLineKind::Join);
        assert!(!joined.returned_to_log);
        assert_eq!(joined.switched_to_microphone, None);
    }

    /// 起動時刻を再び読めても、次の参加の行まではマイクで判定する。
    // [MTG-120][MTG-122][LOG-049]
    #[test]
    fn readable_start_returns_to_log_only_on_the_next_join() {
        use std::io::Write;

        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        let mut file = File::create(&log).unwrap();
        let mut slack = watcher(folder.path());
        file.write_all(b"[HUDDLES] sh_room_join,\n").unwrap();
        file.write_all(started_join_lines().as_bytes()).unwrap();
        let bad = slack.poll_with_processes(0, true, &[SlackProcess::default()], true);
        assert_eq!(
            bad.switched_to_microphone,
            Some(SlackFallbackReason::BadTimestamp)
        );
        assert_eq!(bad.view.reason, Some(SlackFallbackReason::BadTimestamp));
        assert!(!bad.returned_to_log);

        let waiting = slack.poll(2_000, true, Some(0));
        assert!(waiting.view.uses_microphone());
        assert_eq!(waiting.view.reason, Some(SlackFallbackReason::BadTimestamp));
        assert_eq!(waiting.switched_to_microphone, None);
        assert!(!waiting.returned_to_log);
        file.write_all(join_line_at("11/28/26, 13:23:33:760").as_bytes())
            .unwrap();
        let back = slack.poll(4_000, true, Some(0));
        assert!(back.view.in_huddle());
        assert!(back.returned_to_log);
        assert_eq!(back.view.reason, None);
        assert_eq!(back.switched_to_microphone, None);
        assert!(!slack.poll(6_000, true, Some(0)).returned_to_log);
    }

    /// 別のログを使うプロセスの起動時刻だけでは、マイクからログに戻さない。
    // [MTG-239][MTG-120]
    #[test]
    fn another_install_cannot_restore_log_detection() {
        use std::io::Write;

        let root = dir();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let package = package_log(&local.join("Packages").join("91750D7E.Slack_abcd012345678"));
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        let mut file = File::create(package).unwrap();
        let mut slack = SlackWatcher::with_roots(local, roaming);
        let processes = [
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(0)),
            SlackProcess::from_image_path(Some(STORE_EXE), None),
        ];
        slack.poll_with_processes(0, true, &processes, true);
        let switched = slack.poll_with_processes(MIC_FALLBACK_MS, true, &processes, true);
        assert!(switched.view.uses_microphone());
        file.write_all(started_join_lines().as_bytes()).unwrap();
        let joined = slack.poll_with_processes(MIC_FALLBACK_MS + 2_000, true, &processes, true);
        assert!(!joined.returned_to_log);
        assert_eq!(joined.view.reason, Some(SlackFallbackReason::MicWhileIdle));
        assert_eq!(joined.switched_to_microphone, None);
    }

    /// 参加中でないマイク使用が途切れたら、60 秒を数え直す。
    // [MTG-117][MTG-118]
    #[test]
    fn a_gap_in_mic_use_restarts_the_fallback_timer() {
        let folder = dir();
        fs::write(folder.path().join(LOG_FILE_NAME), leave_line()).unwrap();
        let mut slack = watcher(folder.path());
        slack.poll(0, true, Some(0));
        slack.poll(30_000, false, Some(0));
        assert_eq!(slack.poll(50_000, true, Some(0)).view.mode, SlackMode::Log);
        assert_eq!(
            slack
                .poll(50_000 + MIC_FALLBACK_MS - 1, true, Some(0))
                .view
                .mode,
            SlackMode::Log
        );
        assert!(slack
            .poll(50_000 + MIC_FALLBACK_MS, true, Some(0))
            .view
            .uses_microphone());
    }

    // [MTG-118][MTG-007]
    #[test]
    fn peer_joins_do_not_restart_the_mic_timer() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, MicUser, Observation};
        use std::io::Write;

        let folder = dir();
        let mut file = File::create(folder.path().join(LOG_FILE_NAME)).unwrap();
        let mut slack = watcher(folder.path());
        let mut tracker = MeetingTracker::default();
        let mut events = Vec::new();
        for now in (0..=68_000).step_by(2_000) {
            if now == 30_000 || now == 60_000 {
                file.write_all(join_line().as_bytes()).unwrap();
            }
            let mic = now >= 4_000;
            let update = slack.poll(now, mic, Some(0));
            if now == 64_000 {
                assert_eq!(
                    update.switched_to_microphone,
                    Some(SlackFallbackReason::MicWhileIdle)
                );
            }
            let observation = Observation {
                slack: Some(update.view),
                mic_users: vec![MicUser {
                    id: "slack.exe".into(),
                    in_use: mic,
                }],
                ..Observation::default()
            };
            if let Some(event) = tracker.observe(&observation, None, now) {
                events.push((now, event));
            }
        }
        assert_eq!(
            events,
            [(68_000, MeetingEvent::started(MeetingApp::SlackHuddle))]
        );
    }

    // [MTG-118]
    #[test]
    fn own_join_clears_the_mic_timer_before_the_next_huddle() {
        use std::io::Write;

        let folder = dir();
        let mut file = File::create(folder.path().join(LOG_FILE_NAME)).unwrap();
        let mut slack = watcher(folder.path());
        slack.poll(0, true, Some(0));
        file.write_all(started_join_lines().as_bytes()).unwrap();
        assert!(slack.poll(50_000, true, Some(0)).view.in_huddle());

        file.write_all(state_line_named("NOT_STARTED").as_bytes())
            .unwrap();
        file.write_all(leave_line().as_bytes()).unwrap();
        assert!(!slack.poll(52_000, true, Some(0)).view.in_huddle());
        assert_eq!(slack.poll(110_000, true, Some(0)).view.mode, SlackMode::Log);
        assert_eq!(
            slack.poll(112_000, true, Some(0)).switched_to_microphone,
            Some(SlackFallbackReason::MicWhileIdle)
        );
    }

    fn state_line_named(name: &str) -> String {
        format!(
            "[11/28/26, 13:30:00:000] info: [HUDDLES] updateActiveHuddleReference huddleState {name}, substate OTHER\n"
        )
    }

    /// 退出の行だけでは、huddleState が STARTED で録音セッションが Active の間は参加中のままにする。
    /// STARTED でなくなると、録音セッションが Active でも参加中をやめる。
    // [MTG-220][MTG-222][MTG-117][MTG-130]
    #[test]
    fn a_leave_line_keeps_the_huddle_only_while_started_and_capturing() {
        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        fs::write(&log, started_join_lines()).unwrap();
        let mut slack = watcher(folder.path());
        assert!(slack.poll(0, false, Some(0)).view.in_huddle());

        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_named("STARTED").as_bytes())
            .unwrap();
        file.write_all(leave_line().as_bytes()).unwrap();
        drop(file);

        let held = slack.poll_with_capture(2_000, true, Some(0), true);
        assert!(held.view.in_huddle_with_capture(true));
        assert!(
            !held.view.in_huddle(),
            "録音セッションが無いときは退出で参加中をやめる"
        );
        assert!(held.view.slack_running_before_join);
        assert_eq!(held.view.huddle_state.as_deref(), Some("STARTED"));
        assert_eq!(held.view.room.as_ref().unwrap().kind, SlackLineKind::Leave);
        assert_eq!(
            slack
                .poll_with_capture(2_000 + MIC_FALLBACK_MS, true, Some(0), true)
                .view
                .mode,
            SlackMode::Log,
            "参加中とみなす間は、マイクの使用が続いてもマイクの判定に切り替えない"
        );

        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_named("NOT_STARTED").as_bytes())
            .unwrap();
        drop(file);
        let ended = slack.poll_with_capture(4_000 + MIC_FALLBACK_MS, false, Some(0), true);
        assert!(!ended.view.in_huddle_with_capture(true));
        assert_eq!(ended.view.huddle_state.as_deref(), Some("NOT_STARTED"));

        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_named("STARTED").as_bytes())
            .unwrap();
        drop(file);
        let quiet = slack.poll_with_capture(6_000 + MIC_FALLBACK_MS, true, Some(0), false);
        assert!(!quiet.view.in_huddle_with_capture(false));
        assert_eq!(
            slack
                .poll_with_capture(6_000 + MIC_FALLBACK_MS * 2, true, Some(0), false)
                .view
                .mode,
            SlackMode::Microphone,
            "録音セッションが Active でなければ、退出のあとマイクの判定に切り替える"
        );
    }

    /// 退出の行が無くても、slack.exe が居なくなれば参加中をやめる。
    /// 同じ起動のプロセスがすぐ戻れば、参加中に戻す。
    // [MTG-214]
    #[test]
    fn a_stopped_slack_process_ends_the_huddle_without_a_leave_line() {
        let folder = dir();
        fs::write(folder.path().join(LOG_FILE_NAME), started_join_lines()).unwrap();
        let mut slack = watcher(folder.path());
        assert!(slack.poll(0, false, Some(0)).view.in_huddle());

        let gone = slack.poll(2_000, false, None);
        assert!(!gone.view.in_huddle());
        assert!(!gone.view.slack_running_before_join);

        let back = slack.poll(4_000, false, Some(0));
        assert!(back.view.in_huddle(), "同じ起動のプロセスが戻れば続ける");

        let restarted = slack.poll(6_000, false, Some(i64::MAX));
        assert!(!restarted.view.in_huddle());
        assert!(!restarted.view.slack_running_before_join);
    }

    /// 参加した Slack が終了し、別の場所の Slack が動き続けても、会議を終了する。
    // [MTG-239][MTG-008][MTG-167][MTG-174]
    #[test]
    fn a_stopped_slack_install_ends_the_huddle_while_another_slack_is_running() {
        use crate::meeting_record::{replay, MeetingRecorder};
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation};

        let root = dir();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let store = package_log(&local.join("Packages").join("91750D7E.Slack_testpublisher"));
        let regular = regular_log(&roaming);
        for path in [&store, &regular] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        let state_at = "04/17/25, 08:14:15:200";
        let joined_at = "04/17/25, 08:14:16:400";
        fs::write(
            &store,
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at(joined_at)
            ),
        )
        .unwrap();
        fs::write(&regular, "info: ready\n").unwrap();
        set_mtime_secs(&store, 30);
        set_mtime_secs(&regular, 10);

        let started = parse_stamp(state_at).unwrap() - 10_000;
        let processes = [
            SlackProcess::from_image_path(
                Some(r"C:\Users\Sample\AppData\Local\Slack\app-4.0.0\slack.exe"),
                Some(started - 60_000),
            ),
            SlackProcess::from_image_path(
                Some(r"D:\WindowsApps\91750D7E.Slack_4.0.0.0_x64__testpublisher\app\Slack.exe"),
                Some(started),
            ),
        ];
        let mut slack = SlackWatcher::with_roots(local, roaming);
        let mut tracker = MeetingTracker::default();
        let mut recorder = MeetingRecorder::default();
        let mut poll = |now_ms, processes: &[SlackProcess]| {
            let update = slack.poll_with_processes(now_ms, false, processes, false);
            let observation = Observation {
                slack: Some(update.view),
                ..Observation::default()
            };
            let event = tracker.observe(&observation, None, now_ms);
            recorder.record(now_ms, &observation, event);
            event
        };
        assert_eq!(poll(0, &processes), None);
        assert_eq!(
            poll(4_000, &processes),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        let remaining = &processes[..1];
        let grace_end = 4_000 + DEFAULT_END_GRACE_MS;
        assert_eq!(poll(6_000, remaining), None);
        assert_eq!(poll(grace_end - 1, remaining), None);
        assert_eq!(
            poll(grace_end, remaining),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );
        let record = recorder.export("0.5.11", None);
        let expected = ["started:slackHuddle", "ended:slackHuddle"];
        assert_eq!(replay(&record).unwrap(), expected);
        assert_eq!(replay(&record.redacted()).unwrap(), expected);
    }

    /// 実行ファイルのパスを読めない場合も、起動時刻を読めれば参加の判定に使う。
    /// 起動時刻も読めない間は、すでに判定した参加を保つ。
    // [MTG-242][MTG-243]
    #[test]
    fn unreadable_slack_location_preserves_a_huddle_until_slack_exits() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation};

        let root = dir();
        let roaming = root.path().join("roaming");
        let log = regular_log(&roaming);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let state_at = "04/17/25, 19:04:10:100";
        let join_at = "04/17/25, 19:04:11:250";
        fs::write(
            &log,
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at(join_at)
            ),
        )
        .unwrap();

        let mut slack = SlackWatcher::with_roots(root.path().join("local"), roaming);
        let mut tracker = MeetingTracker::default();
        let unreadable = [SlackProcess::default()];
        let started_ms = Some(parse_stamp(state_at).unwrap() - 2_000);
        let known_start = [SlackProcess::from_image_path(None, started_ms)];
        let known_install = [SlackProcess::from_image_path(
            Some(r"C:\Program Files\Slack\slack.exe"),
            started_ms,
        )];

        let mut poll = |now_ms, processes: &[SlackProcess]| {
            let update = slack.poll_with_processes(now_ms, false, processes, false);
            let in_huddle = update.view.in_huddle();
            let observation = Observation {
                slack: Some(update.view),
                ..Observation::default()
            };
            (in_huddle, tracker.observe(&observation, None, now_ms))
        };
        assert_eq!(poll(0, &unreadable), (false, None));
        assert_eq!(poll(2_000, &known_start), (true, None));
        assert_eq!(
            poll(6_000, &known_install),
            (true, Some(MeetingEvent::started(MeetingApp::SlackHuddle)))
        );
        assert_eq!(poll(8_000, &unreadable), (true, None));
        assert_eq!(
            poll(8_000 + DEFAULT_END_GRACE_MS, &unreadable),
            (true, None)
        );
        assert_eq!(poll(30_000, &[]), (false, None));
        assert_eq!(
            poll(30_000 + DEFAULT_END_GRACE_MS, &[]),
            (false, Some(MeetingEvent::Ended(MeetingApp::SlackHuddle)))
        );
    }

    /// 同じ種類でも、別の発行元のパッケージは、再起動前の `huddleState` の判定に使わない。
    // [MTG-240]
    #[test]
    fn restart_ignores_older_slack_from_another_package_family() {
        let root = dir();
        let local = root.path().join("local");
        let log = package_log(
            &local
                .join("Packages")
                .join("com.tinyspeck.slackdesktop_abcd012345678"),
        );
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let state_at = "04/17/25, 18:54:32:500";
        let restart_at = parse_stamp(state_at).unwrap() + 5_000;
        fs::write(
            &log,
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at("04/17/25, 18:54:40:100")
            ),
        )
        .unwrap();

        let processes = [
            SlackProcess::from_image_path(
                Some(
                    r"C:\Program Files\WindowsApps\com.tinyspeck.slackdesktop_5.0.0.0_x64__FEDC765432109\slack.exe",
                ),
                Some(restart_at - 30_000),
            ),
            SlackProcess::from_image_path(
                Some(
                    r"D:\WindowsApps\Com.TinySpeck.SlackDesktop_5.0.0.0_arm64__ABCD012345678\app\Slack.exe",
                ),
                Some(restart_at),
            ),
        ];
        let mut slack = SlackWatcher::with_roots(local, root.path().join("roaming"));
        let reading = slack.poll_with_processes(0, false, &processes, false);
        assert!(reading.view.slack_running_before_join);
        assert_eq!(reading.view.huddle_state, None);
        assert!(!reading.view.in_huddle());
    }

    /// 別のセッションやセッション不明のプロセスは、Slack の終了や再起動の判定に使わない。
    // [MTG-239][MTG-008]
    #[test]
    fn other_sessions_do_not_keep_the_huddle_after_exit_or_restart() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation};

        let root = dir();
        let roaming = root.path().join("roaming");
        let log = regular_log(&roaming);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let state_at = "07/08/25, 16:35:10:200";
        fs::write(
            &log,
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at("07/08/25, 16:35:11:500")
            ),
        )
        .unwrap();
        let state_ms = parse_stamp(state_at).unwrap();
        let current_session = 2;
        let processes = |started_ms: Option<i64>| {
            let mut entries = vec![
                ProcessEntry {
                    pid: 21,
                    session_id: Some(3),
                },
                ProcessEntry {
                    pid: 31,
                    session_id: None,
                },
            ];
            if started_ms.is_some() {
                entries.push(ProcessEntry {
                    pid: 11,
                    session_id: Some(current_session),
                });
            }
            read_session_processes(entries, current_session, |pid| {
                Some(if pid == 11 {
                    SlackProcess::from_image_path(
                        Some(r"C:\Program Files\Slack\slack.exe"),
                        started_ms,
                    )
                } else {
                    SlackProcess::default()
                })
            })
        };

        let outcomes = [None, Some(state_ms + 5_000)].map(|replacement| {
            let mut slack = SlackWatcher::with_roots(root.path().join("local"), &roaming);
            let mut tracker = MeetingTracker::default();
            let mut poll = |now, started_ms| {
                let update = slack.poll_with_processes(now, false, &processes(started_ms), false);
                tracker.observe(
                    &Observation {
                        slack: Some(update.view),
                        ..Observation::default()
                    },
                    None,
                    now,
                )
            };
            let started_ms = Some(state_ms - 5_000);
            assert_eq!(poll(0, started_ms), None);
            assert_eq!(
                poll(4_000, started_ms),
                Some(MeetingEvent::started(MeetingApp::SlackHuddle))
            );
            assert_eq!(poll(6_000, replacement), None);
            poll(4_000 + DEFAULT_END_GRACE_MS, replacement)
        });
        assert_eq!(
            outcomes,
            [Some(MeetingEvent::Ended(MeetingApp::SlackHuddle)); 2]
        );
    }

    const REGULAR_EXE: &str = r"C:\Program Files\Slack\slack.exe";
    const STORE_EXE: &str =
        r"C:\Program Files\WindowsApps\91750D7E.Slack_5.0.0.0_x64__abcd012345678\app\Slack.exe";
    const MSIX_EXE: &str =
        r"D:\WindowsApps\com.tinyspeck.slackdesktop_5.0.0.0_arm64__fedc765432109\app\Slack.exe";

    fn check_huddle_lifecycle(mut slack: SlackWatcher, log: &Path, path: &str) {
        use std::io::Write;

        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let first_state_at = "07/08/25, 17:24:10:300";
        let state_at = "07/08/25, 17:24:18:600";
        fs::write(
            log,
            format!(
                "{}{}",
                state_line_at(first_state_at, "STARTED"),
                join_line_at("07/08/25, 17:24:11:400")
            ),
        )
        .unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(log).unwrap();
        let before = [SlackProcess::from_image_path(
            Some(path),
            Some(parse_stamp(first_state_at).unwrap() - 1_000),
        )];
        let after = [SlackProcess::from_image_path(
            Some(path),
            Some(parse_stamp(state_at).unwrap() + 5_000),
        )];
        let mut poll = |now, processes: &[SlackProcess]| {
            slack.poll_with_processes(now, false, processes, false).view
        };

        assert!(poll(0, &before).in_huddle(), "{path}");
        file.write_all(leave_line_at("07/08/25, 17:24:15:500").as_bytes())
            .unwrap();
        assert!(!poll(2_000, &before).in_huddle(), "{path}");

        file.write_all(
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at("07/08/25, 17:24:19:700")
            )
            .as_bytes(),
        )
        .unwrap();
        assert!(poll(4_000, &before).in_huddle(), "{path}");
        assert!(!poll(6_000, &[]).in_huddle(), "{path}");
        assert!(!poll(8_000, &after).in_huddle(), "{path}");

        file.write_all(join_line_at("07/08/25, 17:24:27:800").as_bytes())
            .unwrap();
        let other_join = poll(10_000, &after);
        assert!(other_join.slack_running_before_join, "{path}");
        assert_eq!(other_join.huddle_state, None, "{path}");
        assert!(!other_join.in_huddle(), "{path}");
        file.write_all(state_line_at("07/08/25, 17:24:29:900", "STARTED").as_bytes())
            .unwrap();
        assert!(poll(12_000, &after).in_huddle(), "{path}");
    }

    /// インストール先を照合しても、場所が一つのときの参加、退出、終了、再起動を判定できる。
    // [MTG-241]
    #[test]
    fn single_install_preserves_join_leave_exit_and_restart_for_each_location() {
        for (exe, family) in [
            (REGULAR_EXE, None),
            (STORE_EXE, Some("91750D7E.Slack_abcd012345678")),
            (MSIX_EXE, Some("com.tinyspeck.slackdesktop_fedc765432109")),
        ] {
            let root = dir();
            let local = root.path().join("local");
            let roaming = root.path().join("roaming");
            let log = match family {
                Some(family) => package_log(&local.join("Packages").join(family)),
                None => regular_log(&roaming),
            };
            check_huddle_lifecycle(SlackWatcher::with_roots(local, roaming), &log, exe);
        }
    }

    /// 専用のログができるまでは、パッケージ版も通常版と同じログで参加・退出・終了・再起動を判定する。
    // [MTG-241]
    #[test]
    fn packaged_slack_with_only_roaming_log_preserves_huddle_lifecycle() {
        for path in [STORE_EXE, MSIX_EXE] {
            let root = dir();
            let roaming = root.path().join("roaming");
            let log = regular_log(&roaming);
            check_huddle_lifecycle(
                SlackWatcher::with_roots(root.path().join("local"), roaming),
                &log,
                path,
            );
        }
    }

    /// 通常版のログしかない間は両方の起動時刻を使い、専用のログができたらその版の起動時刻を除く。
    // [MTG-241][MTG-244]
    #[test]
    fn roaming_log_uses_both_processes_until_the_package_has_its_own_log() {
        let root = dir();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let regular = regular_log(&roaming);
        fs::create_dir_all(regular.parent().unwrap()).unwrap();
        let state_at = "07/08/25, 20:41:41:600";
        fs::write(
            &regular,
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at("07/08/25, 20:41:42:700")
            ),
        )
        .unwrap();
        let state_ms = parse_stamp(state_at).unwrap();
        let processes = [
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(state_ms + 3_000)),
            SlackProcess::from_image_path(Some(STORE_EXE), Some(state_ms - 5_000)),
        ];
        let mut slack = SlackWatcher::with_roots(&local, roaming);
        assert!(slack
            .poll_with_processes(0, false, &processes, false)
            .view
            .in_huddle());

        let packaged = package_log(&local.join("Packages").join("91750D7E.Slack_abcd012345678"));
        fs::create_dir_all(packaged.parent().unwrap()).unwrap();
        fs::write(packaged, "info: ready\n").unwrap();
        assert!(!slack
            .poll_with_processes(2_000, false, &processes, false)
            .view
            .in_huddle());
    }

    fn check_package_rotation(previous_in_package: bool, new_in_package: bool) {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation};

        for (exe, family) in [
            (STORE_EXE, "91750D7E.Slack_abcd012345678"),
            (MSIX_EXE, "com.tinyspeck.slackdesktop_fedc765432109"),
        ] {
            let root = dir();
            let local = root.path().join("local");
            let roaming = root.path().join("roaming");
            let regular = regular_log(&roaming);
            let package = package_log(&local.join("Packages").join(family));
            for path in [&regular, &package] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            fs::write(&regular, started_join_lines()).unwrap();
            let mut slack = SlackWatcher::with_roots(local, roaming);
            let processes = [SlackProcess::from_image_path(Some(exe), Some(0))];
            let mut tracker = MeetingTracker::default();
            // ログの行の時刻の直後から読む。
            let base = parse_stamp("11/28/26, 13:30:02:000").unwrap();
            let mut poll = |elapsed: i64| {
                let now = base + elapsed;
                let mic = elapsed <= 4_000;
                let update = slack.poll_with_processes(now, mic, &processes, false);
                assert_eq!(update.view.mode, SlackMode::Log);
                let event = tracker.observe(
                    &Observation {
                        mic_users: mic
                            .then(|| crate::meetings::MicUser {
                                id: "slack.exe".into(),
                                in_use: true,
                            })
                            .into_iter()
                            .collect(),
                        slack: Some(update.view),
                        ..Observation::default()
                    },
                    None,
                    now,
                );
                (event, update.switched_log_location)
            };
            assert_eq!(poll(0), (None, None));
            assert_eq!(
                poll(4_000),
                (Some(MeetingEvent::started(MeetingApp::SlackHuddle)), None)
            );
            assert_eq!(poll(8_000), (None, None));

            let previous = if previous_in_package {
                &package
            } else {
                &regular
            };
            fs::rename(&regular, previous.with_file_name(ROTATED_FILE_NAME)).unwrap();
            let next = if new_in_package { &package } else { &regular };
            let text = if previous_in_package {
                "info: ready\n".to_string()
            } else {
                started_join_lines()
            };
            fs::write(next, text).unwrap();
            for now in (10_000..=40_000).step_by(2_000) {
                let switched = (new_in_package && now == 30_000)
                    .then(|| SlackInstall::from_image_path(exe).location());
                assert_eq!(poll(now), (None, switched), "{family}, {now} ms");
            }
        }
    }

    /// 前のログと新しいログが専用の場所に移っても、会議は続く。
    // [MTG-093][MTG-094]
    #[test]
    fn package_rotation_moves_both_files_without_interrupting_the_meeting() {
        check_package_rotation(true, true);
    }

    /// 前のログが元の場所に残り、専用のログに参加の行がある場合も会議は続く。
    // [MTG-093][MTG-094]
    #[test]
    fn package_rotation_moves_only_the_new_log_with_a_join() {
        check_package_rotation(false, true);
    }

    /// 新しいログも元の場所にある場合は、判定の様子に出すログの場所を変えない。
    // [MTG-094]
    #[test]
    fn package_rotation_keeps_both_files_in_roaming() {
        check_package_rotation(false, false);
    }

    /// 専用のログが一時的に消えても、通常版の終了の猶予を延ばさない。
    // [MTG-008]
    #[test]
    fn package_rotation_does_not_extend_the_regular_meeting() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation};

        let root = dir();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let regular = regular_log(&roaming);
        let package = package_log(&local.join("Packages").join("91750D7E.Slack_abcd012345678"));
        for path in [&regular, &package] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&regular, started_join_lines()).unwrap();
        fs::write(&package, "info: ready\n").unwrap();
        set_mtime_secs(&package, 10);
        set_mtime_secs(&regular, 30);
        let mut slack = SlackWatcher::with_roots(local, roaming);
        let processes = [
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(1)),
        ];
        let mut tracker = MeetingTracker::default();
        let mut poll = |now, running: &[SlackProcess]| {
            let update = slack.poll_with_processes(now, false, running, false);
            tracker.observe(
                &Observation {
                    slack: Some(update.view),
                    ..Observation::default()
                },
                None,
                now,
            )
        };
        assert_eq!(poll(0, &processes), None);
        assert_eq!(
            poll(4_000, &processes),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        assert_eq!(poll(8_000, &processes), None);
        let store = &processes[..1];
        assert_eq!(poll(10_000, store), None);
        fs::rename(&package, package.with_file_name(ROTATED_FILE_NAME)).unwrap();
        assert_eq!(poll(20_000, store), None);
        fs::write(&package, "info: ready\n").unwrap();
        assert_eq!(poll(27_999, store), None);
        assert_eq!(
            poll(28_000, store),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );
    }

    /// 退出後の猶予を過ぎたら、再起動前の STARTED と他の人の参加行を根拠にしない。
    // [MTG-215]
    #[test]
    fn unreadable_process_does_not_keep_the_previous_start_after_grace() {
        use std::io::Write;

        let root = dir();
        let roaming = root.path().join("roaming");
        let log = regular_log(&roaming);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let state_at = "07/08/25, 21:46:15:300";
        fs::write(
            &log,
            format!(
                "{}{}",
                state_line_at(state_at, "STARTED"),
                join_line_at("07/08/25, 21:46:16:500")
            ),
        )
        .unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        let state_ms = parse_stamp(state_at).unwrap();
        let started = [SlackProcess::from_image_path(
            Some(REGULAR_EXE),
            Some(state_ms - 2_000),
        )];
        let unreadable = [SlackProcess::default()];
        let restarted = [
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(state_ms + 30_000)),
            SlackProcess::default(),
        ];
        let mut slack = SlackWatcher::with_roots(root.path().join("local"), &roaming);
        assert!(slack
            .poll_with_processes(0, false, &started, false)
            .view
            .in_huddle());
        file.write_all(leave_line_at("07/08/25, 21:46:19:200").as_bytes())
            .unwrap();
        assert!(!slack
            .poll_with_processes(2_000, false, &unreadable, false)
            .view
            .in_huddle());
        assert!(!slack
            .poll_with_processes(DEFAULT_END_GRACE_MS + 2_000, false, &unreadable, false)
            .view
            .in_huddle());
        assert!(!slack
            .poll_with_processes(30_000, false, &restarted, false)
            .view
            .in_huddle());
        file.write_all(join_line_at("07/08/25, 21:46:49:100").as_bytes())
            .unwrap();
        let other_join = slack
            .poll_with_processes(32_000, false, &restarted, false)
            .view;
        assert!(other_join.slack_running_before_join);
        assert!(!other_join.in_huddle());
        assert_eq!(other_join.huddle_state, None);
    }

    /// 本人が未参加のまま他人の参加の行だけが出た場合（NOT_STARTED・PENDING・ENDING・SURVEY・未取得）は
    /// 候補にしない。後から本人が参加して STARTED になれば候補になり、本人退出後に他人の参加の行が出ても
    /// 候補にしない。huddleState が未取得の参加の行は、slack.exe の録音セッションが Active のときだけ候補にする。
    // [MTG-217][MTG-218][MTG-219][MTG-222][MTG-130]
    #[test]
    fn other_joins_and_missing_huddle_state_follow_local_huddle_state() {
        use std::io::Write;

        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);

        // 1. huddleState が未取得（None）の参加の行: 録音セッションが非 Active なら候補にしない、Active なら候補にする。
        fs::write(&log, join_line_at("11/28/26, 13:10:01:000")).unwrap();
        let mut slack = watcher(folder.path());
        let no_state_idle = slack.poll_with_capture(0, false, Some(0), false);
        assert_eq!(no_state_idle.view.huddle_state, None);
        assert!(!no_state_idle.view.in_huddle_with_capture(false));
        assert!(no_state_idle.view.in_huddle_with_capture(true));

        // 2. NOT_STARTED や PENDING が観測されている間の他人の参加の行は、録音セッションが Active でも候補にしない。
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_at("11/28/26, 13:10:05:000", "NOT_STARTED").as_bytes())
            .unwrap();
        file.write_all(join_line_at("11/28/26, 13:10:06:000").as_bytes())
            .unwrap();
        drop(file);
        let not_started = slack.poll_with_capture(2_000, false, Some(0), true);
        assert_eq!(
            not_started.view.huddle_state.as_deref(),
            Some("NOT_STARTED")
        );
        assert!(!not_started.view.in_huddle_with_capture(false));
        assert!(!not_started.view.in_huddle_with_capture(true));

        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_at("11/28/26, 13:10:10:000", "PENDING").as_bytes())
            .unwrap();
        drop(file);
        let pending = slack.poll_with_capture(4_000, false, Some(0), true);
        assert_eq!(pending.view.huddle_state.as_deref(), Some("PENDING"));
        assert!(!pending.view.in_huddle_with_capture(true));

        // 3. 後から本人が参加して STARTED になると、録音セッションが非 Active でも候補になる。
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_at("11/28/26, 13:10:15:000", "STARTED").as_bytes())
            .unwrap();
        file.write_all(join_line_at("11/28/26, 13:10:16:000").as_bytes())
            .unwrap();
        drop(file);
        let joined = slack.poll_with_capture(6_000, false, Some(0), false);
        assert!(joined.view.in_huddle_with_capture(false));

        // 4. 本人の退出（SURVEY / NOT_STARTED + leave）のあとに他人の参加の行が出ても候補にしない。
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_at("11/28/26, 13:20:00:000", "SURVEY").as_bytes())
            .unwrap();
        file.write_all(leave_line_at("11/28/26, 13:20:01:000").as_bytes())
            .unwrap();
        file.write_all(join_line_at("11/28/26, 13:25:00:000").as_bytes())
            .unwrap();
        drop(file);
        let after_leave = slack.poll_with_capture(8_000, false, Some(0), false);
        assert_eq!(
            after_leave.view.room.as_ref().unwrap().kind,
            SlackLineKind::Join
        );
        assert_eq!(after_leave.view.huddle_state.as_deref(), Some("SURVEY"));
        assert!(!after_leave.view.in_huddle_with_capture(false));
        assert!(!after_leave.view.in_huddle_with_capture(true));
        assert_no_secrets(&after_leave.view);
    }

    /// Slack の再起動より前の huddleState は未取得（None）として扱う。
    /// 再起動前に古い STARTED が残っていても、再起動後の他人の参加の行だけでは候補にしない。
    /// 再起動後に録音セッションが Active なら未取得の補完で候補にし、新しい STARTED が来れば録音セッション無しでも候補にする。
    // [MTG-215][MTG-217][MTG-218][MTG-222][MTG-130]
    #[test]
    fn stale_huddle_state_before_slack_restart_is_treated_as_missing() {
        use std::io::Write;

        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        let mut content = state_line_at("11/28/26, 10:00:00:000", "STARTED");
        content.push_str(&join_line_at("11/28/26, 10:00:01:000"));
        fs::write(&log, content).unwrap();

        let restart_ms = parse_stamp("11/28/26, 10:15:00:000").unwrap();
        let mut slack = watcher(folder.path());
        assert!(slack.poll(0, false, Some(0)).view.in_huddle());

        // Slack が再起動し、その後に他人の参加の行が出た。古い STARTED は再起動より前なので未取得扱い。
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(join_line_at("11/28/26, 11:00:00:000").as_bytes())
            .unwrap();
        drop(file);
        let after_restart = slack.poll_with_capture(2_000, false, Some(restart_ms), false);
        assert!(after_restart.view.slack_running_before_join);
        assert_eq!(
            after_restart.view.huddle_state, None,
            "再起動より前の huddleState は未取得として扱う"
        );
        assert!(
            !after_restart.view.in_huddle_with_capture(false),
            "古い STARTED と他人の参加の行だけでは候補にしない"
        );
        assert!(
            after_restart.view.in_huddle_with_capture(true),
            "未取得扱いのため、録音セッションが Active なら候補にする"
        );

        // 再起動後に新しい STARTED が出れば、録音セッション無しでも候補になる。
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(state_line_at("11/28/26, 11:05:00:000", "STARTED").as_bytes())
            .unwrap();
        drop(file);
        let fresh_started = slack.poll_with_capture(4_000, false, Some(restart_ms), false);
        assert_eq!(fresh_started.view.huddle_state.as_deref(), Some("STARTED"));
        assert!(fresh_started.view.in_huddle_with_capture(false));
    }

    /// 起動時は、今のファイルに参加の行か huddleState のどちらかが無いとき 1 つ前のファイルも読む。
    /// 今のファイルに両方あるときは 1 つ前のファイルを読まない。
    // [MTG-096][MTG-097]
    #[test]
    fn catch_up_reads_previous_file_when_either_join_or_huddle_state_is_missing() {
        let folder = dir();
        // 1. 前のファイルに STARTED、今のファイルに他人の参加の行だけ → 前の STARTED を引き継ぐ
        let mut prev = join_line_at("11/28/26, 10:00:00:000");
        prev.push_str(&state_line_at("11/28/26, 10:00:01:000", "STARTED"));
        fs::write(folder.path().join(ROTATED_FILE_NAME), prev).unwrap();
        fs::write(
            folder.path().join(LOG_FILE_NAME),
            join_line_at("11/28/26, 10:05:00:000"),
        )
        .unwrap();
        let mut w1 = watcher(folder.path());
        let v1 = w1.poll(0, false, Some(0)).view;
        assert_eq!(v1.huddle_state.as_deref(), Some("STARTED"));
        assert!(v1.in_huddle());

        // 2. 前のファイルに NOT_STARTED、今のファイルに他人の参加の行だけ → 前の NOT_STARTED を引き継ぎ候補にしない
        let mut prev_idle = join_line_at("11/28/26, 10:00:00:000");
        prev_idle.push_str(&leave_line_at("11/28/26, 10:02:00:000"));
        prev_idle.push_str(&state_line_at("11/28/26, 10:02:01:000", "NOT_STARTED"));
        fs::write(folder.path().join(ROTATED_FILE_NAME), prev_idle).unwrap();
        fs::write(
            folder.path().join(LOG_FILE_NAME),
            join_line_at("11/28/26, 10:05:00:000"),
        )
        .unwrap();
        let mut w2 = watcher(folder.path());
        let v2 = w2.poll_with_capture(0, false, Some(0), true).view;
        assert_eq!(v2.huddle_state.as_deref(), Some("NOT_STARTED"));
        assert!(!v2.in_huddle_with_capture(true));

        // 3. 今のファイルに参加の行と huddleState の両方があるときは前のファイルを読まない
        // （前のファイルに壊れた時刻の行があっても、マイク判定へ切り替わらないことで確かめる）
        fs::write(
            folder.path().join(ROTATED_FILE_NAME),
            "[HUDDLES] sh_room_join, channelId: C1, participants: 1\n",
        )
        .unwrap();
        fs::write(folder.path().join(LOG_FILE_NAME), started_join_lines()).unwrap();
        let mut w3 = watcher(folder.path());
        let u3 = w3.poll(0, false, Some(0));
        assert_eq!(u3.view.mode, SlackMode::Log);
        assert!(u3.switched_to_microphone.is_none());
        assert!(u3.view.in_huddle());
    }

    /// ログの切り替えでファイルが一時的に無い間はマイク判定へ切り替えず、参加中の会議も終わらせない。
    /// ファイルが戻ったら、回ったファイルの残りと新しいファイルを続けて読む。
    // [MTG-094][MTG-095]
    #[test]
    fn brief_missing_file_during_rotation_holds_huddle_and_reads_rotated_tail() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation, Phase};
        use std::io::Write;

        let folder = dir();
        let current = folder.path().join(LOG_FILE_NAME);
        let rotated = folder.path().join(ROTATED_FILE_NAME);
        fs::write(&current, started_join_lines()).unwrap();

        let mut slack = watcher(folder.path());
        let mut tracker = MeetingTracker::default();
        let initial = slack.poll(0, false, Some(0));
        assert!(initial.view.in_huddle());
        let obs = |view: SlackView| Observation {
            slack: Some(view),
            ..Observation::default()
        };
        assert_eq!(tracker.observe(&obs(initial.view), None, 0), None);
        let confirm = slack.poll(4_000, false, Some(0));
        assert_eq!(
            tracker.observe(&obs(confirm.view), None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 切り替えの瞬間: 元のファイルを回した直後で、新しい webapp-console.log がまだ無い。
        fs::rename(&current, &rotated).unwrap();
        let gone_start = slack.poll(6_000, false, Some(0));
        assert_eq!(gone_start.view.mode, SlackMode::Log);
        assert!(gone_start.switched_to_microphone.is_none());
        assert!(gone_start.view.in_huddle());
        assert_eq!(tracker.observe(&obs(gone_start.view), None, 6_000), None);
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 一時不在中でも slack.exe 自体が終了していれば参加中にしない。
        let dead_slack = slack.poll(8_000, false, None);
        assert_eq!(dead_slack.view.mode, SlackMode::Log);
        assert!(!dead_slack.view.in_huddle());

        // 猶予の直前まではログ判定と参加中を保つ。
        let near_limit = slack.poll(6_000 + MISSING_GRACE_MS - 1, false, Some(0));
        assert_eq!(near_limit.view.mode, SlackMode::Log);
        assert!(near_limit.switched_to_microphone.is_none());
        assert!(near_limit.view.in_huddle());
        assert_eq!(
            tracker.observe(&obs(near_limit.view), None, 6_000 + MISSING_GRACE_MS - 1),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 新しいファイルが参加の行なしで戻っても、ログ判定のまま会議を続ける。
        fs::write(&current, "info: rotated\n").unwrap();
        let resumed = slack.poll(6_000 + MISSING_GRACE_MS, false, Some(0));
        assert_eq!(resumed.view.mode, SlackMode::Log);
        assert!(resumed.switched_to_microphone.is_none());
        assert!(!resumed.returned_to_log);
        assert!(resumed.view.in_huddle());
        assert_eq!(
            tracker.observe(&obs(resumed.view), None, 6_000 + MISSING_GRACE_MS),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 2 回目の切り替え: 回る直前に退出と NOT_STARTED が書かれていた場合、一時不在のあと残りを読んで終了する。
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&current)
            .unwrap();
        f.write_all(leave_line().as_bytes()).unwrap();
        f.write_all(state_line_named("NOT_STARTED").as_bytes())
            .unwrap();
        drop(f);
        fs::rename(&current, &rotated).unwrap();
        let second_gone_at = 40_000;
        let second_gone = slack.poll(second_gone_at, false, Some(0));
        assert_eq!(second_gone.view.mode, SlackMode::Log);
        assert!(second_gone.view.in_huddle());
        let second_near = slack.poll(second_gone_at + MISSING_GRACE_MS - 1, false, Some(0));
        assert_eq!(
            second_near.view.mode,
            SlackMode::Log,
            "1 回目の復帰後に猶予の計測はリセットされる"
        );

        fs::write(&current, "info: next rotation\n").unwrap();
        let after_tail = slack.poll(second_gone_at + MISSING_GRACE_MS + 2_000, false, Some(0));
        assert_eq!(after_tail.view.mode, SlackMode::Log);
        assert!(!after_tail.view.in_huddle());
        assert_eq!(after_tail.view.huddle_state.as_deref(), Some("NOT_STARTED"));
    }

    /// 監視中のファイルが猶予以上見つからないときはマイク判定へ切り替え、ファイルが戻ったら参加の行が無くてもログ判定へ戻す。
    // [MTG-052][MTG-089][MTG-095][MTG-105][MTG-111][MTG-114]
    #[test]
    fn long_missing_file_switches_to_microphone_and_recovers_without_join_line() {
        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        fs::write(&log, started_join_lines()).unwrap();

        let mut slack = watcher(folder.path());
        assert!(slack.poll(0, false, Some(0)).view.in_huddle());

        fs::remove_file(&log).unwrap();
        assert_eq!(slack.poll(2_000, false, Some(0)).view.mode, SlackMode::Log);
        let still_held = slack.poll(2_000 + MISSING_GRACE_MS - 1, false, Some(0));
        assert_eq!(still_held.view.mode, SlackMode::Log);
        assert!(still_held.view.in_huddle());

        let switched_at = 2_000 + MISSING_GRACE_MS;
        let switched = slack.poll(switched_at, false, Some(0));
        assert_eq!(
            switched.switched_to_microphone,
            Some(SlackFallbackReason::NotFound)
        );
        assert!(switched.view.uses_microphone());
        assert_eq!(switched.view.room, None);
        assert_eq!(switched.view.huddle_state, None);
        assert!(!switched.view.in_huddle());

        // 参加の行が無いファイルが戻った場合、再検索の間隔のあとにログ判定へ戻る。
        fs::write(&log, "info: ready\n").unwrap();
        let waiting = slack.poll(switched_at + SEARCH_INTERVAL_MS - 1, false, Some(0));
        assert!(waiting.view.uses_microphone());
        assert!(!waiting.returned_to_log);

        let recovered = slack.poll(switched_at + SEARCH_INTERVAL_MS, false, Some(0));
        assert_eq!(recovered.view.mode, SlackMode::Log);
        assert_eq!(recovered.view.reason, None);
        assert!(recovered.returned_to_log);
        assert!(recovered.switched_to_microphone.is_none());

        // 起動時からログが無い場合も、参加の行が無いファイルが現れればログ判定へ戻る。
        let fresh_dir = dir();
        let mut startup = watcher(fresh_dir.path());
        assert_eq!(
            startup.poll(0, false, Some(0)).switched_to_microphone,
            Some(SlackFallbackReason::NotFound)
        );
        fs::write(fresh_dir.path().join(LOG_FILE_NAME), "info: boot\n").unwrap();
        let back = startup.poll(SEARCH_INTERVAL_MS, false, Some(0));
        assert_eq!(back.view.mode, SlackMode::Log);
        assert!(back.returned_to_log);
        assert!(back.switched_to_microphone.is_none());

        // NotFound から戻ったファイルに壊れた時刻の行があるときは BadTimestamp へ移り、returned_to_log にしない。
        let broken_dir = dir();
        let mut broken = watcher(broken_dir.path());
        assert_eq!(
            broken.poll(0, false, Some(0)).switched_to_microphone,
            Some(SlackFallbackReason::NotFound)
        );
        fs::write(
            broken_dir.path().join(LOG_FILE_NAME),
            "[HUDDLES] (T1) sh_room_join, channelId: C1, participants: 1\n",
        )
        .unwrap();
        let bad = broken.poll(SEARCH_INTERVAL_MS, false, Some(0));
        assert_eq!(bad.view.mode, SlackMode::Microphone);
        assert_eq!(bad.view.reason, Some(SlackFallbackReason::BadTimestamp));
        assert_eq!(
            bad.switched_to_microphone,
            Some(SlackFallbackReason::BadTimestamp)
        );
        assert!(!bad.returned_to_log);
    }

    /// 場所が一つのときは、最初に読んだ回、ログが回った回、見つけ直した回にも場所の変更を報告しない。
    // [MTG-093][LOG-050]
    #[test]
    fn one_slack_install_does_not_report_a_log_switch() {
        let root = dir();
        let roaming = root.path().join("roaming");
        let log = regular_log(&roaming);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "info: ready\n").unwrap();
        let mut slack = SlackWatcher::with_roots(root.path().join("local"), roaming);

        assert_eq!(slack.poll(0, false, None).switched_log_location, None);
        fs::rename(&log, log.with_file_name(ROTATED_FILE_NAME)).unwrap();
        fs::write(&log, "info: ready\n").unwrap();
        assert_eq!(
            slack
                .poll(SEARCH_INTERVAL_MS, false, None)
                .switched_log_location,
            None
        );

        fs::remove_file(&log).unwrap();
        let missing_at = SEARCH_INTERVAL_MS + 2_000;
        assert_eq!(
            slack.poll(missing_at, false, None).switched_log_location,
            None
        );
        let fallback = slack.poll(missing_at + MISSING_GRACE_MS, false, None);
        assert_eq!(
            fallback.switched_to_microphone,
            Some(SlackFallbackReason::NotFound)
        );
        assert_eq!(fallback.switched_log_location, None);
        fs::write(&log, "info: ready\n").unwrap();
        let returned = slack.poll(
            missing_at + MISSING_GRACE_MS + SEARCH_INTERVAL_MS,
            false,
            None,
        );
        assert!(returned.returned_to_log);
        assert_eq!(returned.switched_log_location, None);
    }

    fn set_mtime_secs(path: &Path, secs: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    /// 監視中のファイルが 20 秒以上見つからないときの再検索で、別の場所のログが見つかる経路を確かめる。
    /// 猶予内は別場所へ切り替えず、猶予が切れた時点で保持状態を片づけて別場所のログを読む。
    // [MTG-088][MTG-093][MTG-095][MTG-105]
    #[test]
    fn re_search_after_missing_grace_switches_to_another_install_log() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, Observation, Phase};

        // 1. 参加中だったログが 20 秒以上消え、再検索で別の場所（待機中）のログが見つかる場合。
        let root = dir();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let store_log = package_log(&local.join("Packages").join("91750D7E.Slack_publisher"));
        let regular_log = roaming
            .join("Slack")
            .join("logs")
            .join("default")
            .join(LOG_FILE_NAME);
        for path in [&store_log, &regular_log] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&store_log, started_join_lines()).unwrap();
        fs::write(&regular_log, leave_line()).unwrap();
        set_mtime_secs(&store_log, 20);
        set_mtime_secs(&regular_log, 10);

        let mut slack = SlackWatcher::with_roots(&local, &roaming);
        assert!(slack.poll(0, false, Some(0)).view.in_huddle());

        fs::remove_file(&store_log).unwrap();
        assert!(slack.poll(2_000, false, Some(0)).view.in_huddle());
        let before_expiry = slack.poll(2_000 + MISSING_GRACE_MS - 1, false, Some(0));
        assert_eq!(before_expiry.view.mode, SlackMode::Log);
        assert!(
            before_expiry.view.in_huddle(),
            "猶予の直前までは元の参加状態を保つ"
        );

        let after_expiry = slack.poll(2_000 + MISSING_GRACE_MS, false, Some(0));
        assert_eq!(after_expiry.view.mode, SlackMode::Log);
        assert!(after_expiry.switched_to_microphone.is_none());
        assert_eq!(
            after_expiry.switched_log_location,
            Some(SlackLogLocation::Regular)
        );
        assert!(!after_expiry.view.in_huddle());
        assert_eq!(
            after_expiry.view.room.as_ref().unwrap().kind,
            SlackLineKind::Leave
        );
        assert_eq!(
            after_expiry.view.huddle_state, None,
            "元のログの huddleState を引き継がない"
        );

        // 2. 再検索で見つかった別場所のログが参加中なら、会議を途切れさせず続ける。
        let root_cont = dir();
        let local_cont = root_cont.path().join("local");
        let roaming_cont = root_cont.path().join("roaming");
        let store_cont = package_log(&local_cont.join("Packages").join("91750D7E.Slack_publisher"));
        let regular_cont = roaming_cont
            .join("Slack")
            .join("logs")
            .join("default")
            .join(LOG_FILE_NAME);
        for path in [&store_cont, &regular_cont] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&store_cont, started_join_lines()).unwrap();
        fs::write(&regular_cont, started_join_lines()).unwrap();
        set_mtime_secs(&store_cont, 20);
        set_mtime_secs(&regular_cont, 10);

        let mut slack_cont = SlackWatcher::with_roots(&local_cont, &roaming_cont);
        let mut tracker = MeetingTracker::default();
        let obs = |view: SlackView| Observation {
            slack: Some(view),
            ..Observation::default()
        };
        let u0 = slack_cont.poll(0, false, Some(0));
        assert_eq!(tracker.observe(&obs(u0.view), None, 0), None);
        let u4 = slack_cont.poll(4_000, false, Some(0));
        assert_eq!(
            tracker.observe(&obs(u4.view), None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );

        fs::remove_file(&store_cont).unwrap();
        let u6 = slack_cont.poll(6_000, false, Some(0));
        assert_eq!(tracker.observe(&obs(u6.view), None, 6_000), None);
        let u_exp = slack_cont.poll(6_000 + MISSING_GRACE_MS, false, Some(0));
        assert!(u_exp.view.in_huddle());
        assert_eq!(
            tracker.observe(&obs(u_exp.view), None, 6_000 + MISSING_GRACE_MS),
            None,
            "別場所のログで参加中が続いていれば会議を終わらせない"
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));
    }

    /// NotFound から参加中のログへ復帰したときは会議を続け、
    /// マイク判定フォールバックで会議中の間は別場所のログへ切り替えて録音を止めない。
    // [MTG-089][MTG-120][MTG-126]
    #[test]
    fn not_found_recovery_continues_active_huddle_and_mic_fallback_holds_log_while_active() {
        use crate::meetings::{
            MeetingApp, MeetingEvent, MeetingTracker, MicUser, Observation, Phase,
        };

        // 1. NotFound 中にマイク使用で開始した会議が、参加中のログの復帰でそのまま続く。
        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        let mut slack = watcher(folder.path());
        let mut tracker = MeetingTracker::default();
        let obs = |view: SlackView, mic: bool| Observation {
            slack: Some(view),
            mic_users: vec![MicUser {
                id: "91750D7E.Slack_8she8kybcnzg4".into(),
                in_use: mic,
            }],
            ..Observation::default()
        };

        let u0 = slack.poll(0, true, Some(0));
        assert!(u0.view.uses_microphone());
        assert_eq!(tracker.observe(&obs(u0.view, true), None, 0), None);
        let u4 = slack.poll(4_000, true, Some(0));
        assert_eq!(
            tracker.observe(&obs(u4.view, true), None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );

        fs::write(&log, started_join_lines()).unwrap();
        let recovered = slack.poll(SEARCH_INTERVAL_MS, true, Some(0));
        assert_eq!(recovered.view.mode, SlackMode::Log);
        assert!(recovered.returned_to_log);
        assert!(recovered.view.in_huddle());
        assert_eq!(
            tracker.observe(&obs(recovered.view, true), None, SEARCH_INTERVAL_MS),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 2. BadTimestamp でマイクでの判定をしている間は、
        //    別の場所のログにある古い参加・退出の行で、ログでの判定に戻さない。
        let root = dir();
        let local = root.path().join("local");
        let roaming = root.path().join("roaming");
        let store_log = package_log(&local.join("Packages").join("91750D7E.Slack_publisher"));
        let regular_log = roaming
            .join("Slack")
            .join("logs")
            .join("default")
            .join(LOG_FILE_NAME);
        for path in [&store_log, &regular_log] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(
            &store_log,
            "[HUDDLES] (T1) sh_room_join, channelId: C1, participants: 1\n",
        )
        .unwrap();
        let mut old_regular = join_line();
        old_regular.push_str(&leave_line());
        old_regular.push_str(&state_line_named("NOT_STARTED"));
        fs::write(&regular_log, old_regular).unwrap();
        set_mtime_secs(&store_log, 10);
        set_mtime_secs(&regular_log, 5);

        let mut fallback_watcher = SlackWatcher::with_roots(&local, &roaming);
        let bad = fallback_watcher.poll(0, true, Some(0));
        assert_eq!(bad.view.reason, Some(SlackFallbackReason::BadTimestamp));

        set_mtime_secs(&regular_log, 30);
        let during_mic = fallback_watcher.poll(SEARCH_INTERVAL_MS, true, Some(0));
        assert_eq!(
            during_mic.view.mode,
            SlackMode::Microphone,
            "別の場所のログが新しくなっても、マイクでの判定を保つ"
        );
        assert!(!during_mic.returned_to_log);

        // マイクの使用が終わっても、自分が参加するまではマイクでの判定を保つ。
        let idle_at = SEARCH_INTERVAL_MS + 2_000;
        assert_eq!(
            fallback_watcher.poll(idle_at, false, Some(0)).view.mode,
            SlackMode::Microphone
        );
        let after_grace = fallback_watcher.poll(SEARCH_INTERVAL_MS * 2, false, Some(0));
        assert_eq!(after_grace.view.mode, SlackMode::Microphone);
        assert!(!after_grace.returned_to_log);
    }

    /// ログの読み取りは PC の中だけ行い、通信の部品を使わない。
    // [SEC-013]
    #[test]
    fn slack_log_reading_stays_on_the_pc() {
        let source = include_str!("slack_log.rs").replace("\r\n", "\n");
        let code = &source[..source
            .find("\n#[cfg(test)]\nmod tests")
            .expect("テストの手前まで")];
        for forbidden in ["reqwest", "crate::http", "TcpStream", "std::net"] {
            assert!(!code.contains(forbidden), "{forbidden}");
        }
    }

    const REGULAR: bool = false;
    const STORE: bool = true;

    fn exe_of(store: bool) -> &'static str {
        if store {
            STORE_EXE
        } else {
            REGULAR_EXE
        }
    }

    /// 2 種類の Slack のログとプロセスを用意し、会議の開始と終了を追う。
    /// 読み取りの時刻と行の時刻は、どちらも `base` からの秒で決める。
    struct Installs {
        root: tempfile::TempDir,
        slack: SlackWatcher,
        tracker: crate::meetings::MeetingTracker,
        base_ms: i64,
        now: i64,
        clock_shift: i64,
        clock_shifted: bool,
        read_delay: Option<(i64, i64)>,
        mic: bool,
        /// マイクを使っている間、会議の検出に録音セッションの Active も渡す。
        capture: bool,
        capture_only: bool,
        /// 録音セッションの一覧を読み切れない間の、一覧を開けたか。読み切れるときは `None`。
        unread_capture: Option<bool>,
        running: Vec<(Option<&'static str>, Option<i64>)>,
        /// 開始を真、終了を偽とした、会議の出来事と秒。
        events: Vec<(i64, bool)>,
        locations: Vec<(i64, SlackLogLocation)>,
        recorder: crate::meeting_record::MeetingRecorder,
    }

    impl Installs {
        fn running(stores: &[bool]) -> Self {
            let root = dir();
            let path = root.path();
            Self {
                slack: SlackWatcher::with_roots(path.join("local"), path.join("roaming")),
                tracker: Default::default(),
                base_ms: parse_stamp("11/28/26, 13:00:00:000").unwrap(),
                now: -2,
                clock_shift: 0,
                clock_shifted: false,
                read_delay: None,
                mic: false,
                capture: false,
                capture_only: false,
                unread_capture: None,
                running: stores
                    .iter()
                    .map(|store| (Some(exe_of(*store)), Some(-100)))
                    .collect(),
                events: Vec::new(),
                locations: Vec::new(),
                recorder: Default::default(),
                root,
            }
        }

        fn path(&self, store: bool) -> PathBuf {
            if store {
                let packages = self.root.path().join("local").join("Packages");
                package_log(&packages.join("91750D7E.Slack_abcd012345678"))
            } else {
                regular_log(&self.root.path().join("roaming"))
            }
        }

        /// 関係の無い行と、`rows`（中身と秒）を足す。
        fn write(&self, store: bool, rows: &[(&str, i64)]) {
            use std::io::Write;

            let path = self.path(store);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut options = OpenOptions::new();
            let mut file = options.create(true).append(true).open(path).unwrap();
            writeln!(file, "info: ready").unwrap();
            for (row, at) in rows {
                let at = Local
                    .timestamp_millis_opt(self.base_ms + at * 1_000)
                    .unwrap()
                    .format("%m/%d/%y, %H:%M:%S:%3f");
                writeln!(file, "[{at}] info: [HUDDLES] {row}").unwrap();
            }
        }

        fn wall(&self) -> i64 {
            self.now + self.clock_shift
        }

        fn join(&mut self, store: bool, mic: bool) {
            self.mic = mic;
            let at = self.wall();
            self.write(
                store,
                &[("huddleState STARTED,", at), ("sh_room_join,", at + 1)],
            );
        }

        fn leave(&mut self, store: bool) {
            self.mic = false;
            let at = self.wall();
            self.write(
                store,
                &[("huddleState NOT_STARTED,", at), ("sh_room_leave,", at + 1)],
            );
        }

        /// `kind` の行（`sh_room_join` など）を、先頭の時刻を付けずに足す。
        fn write_without_time(&self, store: bool, kind: &str) {
            use std::io::Write;

            self.write(store, &[]);
            let mut file = OpenOptions::new()
                .append(true)
                .open(self.path(store))
                .unwrap();
            writeln!(file, "[HUDDLES] {kind},").unwrap();
        }

        /// ログのファイルを `secs` 秒の間だけ見つからなくする。
        fn lose(&mut self, store: bool, secs: i64) {
            let path = self.path(store);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            self.to(self.now + secs);
            fs::rename(path.with_extension("kept"), &path).unwrap();
        }

        /// ログを回し、元のファイルを `to` の場所の 1 つ前のファイルにする。
        fn rotate(&self, from: bool, to: bool) {
            let previous = self.path(to).with_file_name(ROTATED_FILE_NAME);
            fs::create_dir_all(previous.parent().unwrap()).unwrap();
            fs::rename(self.path(from), previous).unwrap();
        }

        /// 共有のログに参加し、`at` 秒に分かれる。元のファイルは `moved` なら Store 版の場所へ移る。
        fn shared_then_split(stores: &[bool], mic: bool, at: i64, moved: bool) -> Self {
            let mut s = Self::running(stores);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, mic);
            s.to(at);
            s.rotate(REGULAR, moved);
            s
        }

        fn exit(&mut self, store: bool) {
            self.running.retain(|(exe, _)| *exe != Some(exe_of(store)));
        }

        fn restart_app(&mut self) {
            let path = self.root.path();
            self.slack = SlackWatcher::with_roots(path.join("local"), path.join("roaming"));
            self.tracker = Default::default();
            self.events.clear();
        }

        /// `end` 秒まで、2 秒ごとに調べる。
        fn to(&mut self, end: i64) {
            use crate::meetings::{CaptureSignal, CaptureSnap, MeetingEvent, MicUser, Observation};

            while self.now + 2 <= end {
                self.now += 2;
                let now_ms = self.base_ms + self.wall() * 1_000;
                let ticks_ms = self.base_ms + self.now * 1_000;
                let moment = crate::time::Moment::simulated(now_ms, ticks_ms);
                let processes: Vec<_> = self
                    .running
                    .iter()
                    .map(|(exe, started)| {
                        let started_ms = started.map(|at| self.base_ms + at * 1_000);
                        SlackProcess::from_image_path(*exe, started_ms)
                    })
                    .collect();
                let active = (self.mic || self.capture_only) && self.unread_capture.is_none();
                let capture = self.capture.then(|| CaptureSignal {
                    opened: self.unread_capture.unwrap_or(true),
                    complete: self.unread_capture.is_none(),
                    sessions: active
                        .then(|| CaptureSnap {
                            name: "slack.exe".into(),
                            state: "active".into(),
                        })
                        .into_iter()
                        .collect(),
                });
                self.clock_shifted |= self.clock_shift != 0;
                let active = match &capture {
                    Some(capture) if self.clock_shifted => self
                        .tracker
                        .slack_capture_active_live(Some(capture), moment),
                    Some(capture) => self.tracker.slack_capture_active(Some(capture), now_ms),
                    None => self.mic,
                };
                let update = if let Some((wall, ticks)) = self.read_delay {
                    self.slack
                        .poll_snapshot(moment, self.mic, Some(&processes), active, || {
                            Moment::simulated(now_ms + wall, ticks_ms + ticks)
                        })
                } else if self.clock_shifted {
                    self.slack
                        .poll_with_processes_live(moment, self.mic, &processes, active)
                } else {
                    self.slack
                        .poll_with_processes(now_ms, self.mic, &processes, active)
                };
                if let Some(location) = update.switched_log_location {
                    self.locations.push((self.now, location));
                }
                let observation = Observation {
                    slack: Some(update.view),
                    mic_users: vec![MicUser {
                        id: "slack.exe".into(),
                        in_use: self.mic,
                    }],
                    capture,
                    ..Observation::default()
                };
                let event = if self.clock_shifted {
                    self.tracker.observe_live(&observation, None, moment)
                } else {
                    self.tracker.observe(&observation, None, now_ms)
                };
                let judged = self.tracker.judged(&observation);
                self.recorder
                    .record_parts(now_ms, &observation, &judged, event, None, None);
                if let Some(event) = event {
                    let started = matches!(event, MeetingEvent::Started { .. });
                    self.events.push((self.now, started));
                }
            }
        }

        /// 書き出した会議の検出の記録を再生し、開始を真、終了を偽として返す。
        fn replayed(&self) -> Vec<bool> {
            use crate::meeting_record::{load_record, replay};

            let record = self.recorder.export("0.0.0", None);
            let play = |record| {
                let json = serde_json::to_string(record).unwrap();
                replay(&load_record(&json).unwrap()).unwrap()
            };
            let events = play(&record);
            assert_eq!(play(&record.redacted()), events);
            events.iter().map(|e| e.starts_with("started:")).collect()
        }
    }

    // [MTG-100][MTG-241]
    /// Store 版を入れ直し、専用のログが無くなった後は、通常版の場所のログですぐに検出する。
    #[test]
    fn reinstalled_store_is_detected_in_the_regular_log_without_delay() {
        for mic in [true, false] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(STORE, &[]);
            s.write(REGULAR, &[]);
            s.to(10);
            fs::remove_dir_all(s.root.path().join("local")).unwrap();
            s.running.clear();
            s.to(60);
            s.running.push((Some(STORE_EXE), Some(61)));
            s.to(70);
            s.join(REGULAR, mic);
            s.to(200);
            s.leave(REGULAR);
            s.to(260);
            assert_eq!(s.events, [(76, true), (220, false)], "mic={mic}");
        }
    }

    // [MTG-089][MTG-100][MTG-111][MTG-241]
    /// 専用のログが無くなった Store 版が、通常版の場所に新しいログを作ったら、ログでの判定に戻す。
    #[test]
    fn a_regular_log_created_after_the_package_log_is_gone_is_used() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(10);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(40);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
        s.write(REGULAR, &[]);
        s.to(100);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.join(REGULAR, false);
        s.to(200);
        s.leave(REGULAR);
        s.to(260);
        assert_eq!(s.events, [(106, true), (220, false)]);
    }

    // [MTG-088]
    /// 参加していない側の専用のログが消えても、参加中の会議は続く。
    #[test]
    fn a_missing_log_of_the_other_install_does_not_affect_the_huddle() {
        for gap in [10, 24] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(STORE, &[]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, false);
            s.to(60);
            s.rotate(STORE, STORE);
            s.to(60 + gap);
            s.write(STORE, &[]);
            s.to(200);
            s.leave(REGULAR);
            s.to(260);
            assert_eq!(s.events, [(8, true), (220, false)], "gap={gap}");
        }
    }

    // [MTG-113][MTG-125]
    /// 起動時刻を読めない間は、参加中にログが見つかっても、マイクでの判定で 1 つの会議を続ける。
    #[test]
    fn finding_a_log_keeps_the_mic_meeting_while_the_start_is_unreadable() {
        for process in [(None, None), (Some(REGULAR_EXE), None)] {
            // 初めて見つかる。
            let mut s = Installs::running(&[]);
            s.running.push(process);
            s.mic = true;
            s.to(30);
            s.join(REGULAR, true);
            s.to(200);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::StartUnavailable));
            s.leave(REGULAR);
            s.to(260);
            assert_eq!(s.events, [(4, true), (220, false)], "{process:?}");

            // 20 秒以上見つからなかった後に戻る。
            let mut s = Installs::running(&[]);
            s.running.push(process);
            s.write(REGULAR, &[]);
            s.to(0);
            s.join(REGULAR, true);
            s.to(100);
            let path = s.path(REGULAR);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(130);
            fs::rename(path.with_extension("kept"), &path).unwrap();
            s.to(300);
            s.leave(REGULAR);
            s.to(360);
            assert_eq!(s.events, [(66, true), (320, false)], "{process:?}");
        }
    }

    // [MTG-111]
    /// 同時に見つけたログのどれかに対応する起動時刻を読めれば、ログでの判定に戻す。
    #[test]
    fn finding_several_logs_returns_to_log_when_any_start_is_readable() {
        for older in [REGULAR, STORE] {
            let mut s = Installs::running(&[STORE]);
            s.to(10);
            for (store, secs) in [(older, 10), (!older, 20)] {
                s.write(store, &[]);
                set_mtime_secs(&s.path(store), secs);
            }
            s.to(70);
            assert_eq!(s.slack.mode, SlackMode::Log);
            s.join(STORE, false);
            s.to(200);
            s.leave(STORE);
            s.to(260);
            assert_eq!(s.events, [(76, true), (220, false)]);
        }
    }

    // [MTG-256][MTG-267][MTG-094][MTG-095]
    /// 共有のログが分かれても、どちらの Slack の参加も途切れず、退出の行で終わる。
    #[test]
    fn a_shared_huddle_ends_on_the_leave_line_after_the_logs_split() {
        for store in [REGULAR, STORE] {
            for moved in [false, true] {
                for mic in [true, false] {
                    // 2 秒は、参加の行と同じ回に分かれる場合。
                    for (split_at, gap) in [(2, 0), (2, 6), (12, 0), (12, 2), (12, 16)] {
                        for late in [false, true] {
                            let case = format!(
                                "store={store} moved={moved} mic={mic} {split_at}+{gap} late={late}"
                            );
                            let mut s =
                                Installs::shared_then_split(&[store, !store], mic, split_at, moved);
                            if late {
                                // もう一方は、参加の後に起動した。
                                s.running[1].1 = Some(3);
                            }
                            s.write(REGULAR, &[]);
                            s.to(split_at + gap);
                            s.write(STORE, &[]);
                            s.to(60);
                            // 参加していない側に出る、ほかの人の行には影響されない。
                            s.write(!store, &[("sh_room_join,", 60), ("sh_room_leave,", 61)]);
                            s.to(200);
                            s.leave(store);
                            s.to(260);
                            s.write(!store, &[("sh_room_join,", 260)]);
                            s.to(400);
                            // 元のファイルが Store 版の場所へ移り、新しいログがまだ無い間は、
                            // 移る直前に書かれた参加の行を読めない。
                            let start = if moved && (split_at, gap) == (2, 6) {
                                14
                            } else {
                                8
                            };
                            assert_eq!(s.events, [(start, true), (220, false)], "{case}");
                        }
                    }
                }
            }
        }
    }

    // [MTG-257][MTG-266][MTG-096]
    /// 分かれた後に Kiroscribe を再起動しても、終わったハドルは始まらない。
    #[test]
    fn restart_after_split_does_not_start_a_finished_huddle() {
        for store in [REGULAR, STORE] {
            for moved in [false, true] {
                for participant_exits in [false, true] {
                    for peer in [false, true] {
                        let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 12, moved);
                        s.write(REGULAR, &[]);
                        s.write(STORE, &[]);
                        s.to(100);
                        s.leave(store);
                        s.to(150);
                        if participant_exits {
                            s.exit(store);
                        }
                        if peer {
                            s.write(!store, &[("sh_room_join,", 150)]);
                        }
                        s.restart_app();
                        s.to(200);
                        s.write(!store, &[("sh_room_join,", 200)]);
                        s.to(400);
                        assert_eq!(
                            s.events,
                            [],
                            "store={store} moved={moved} exits={participant_exits} peer={peer}"
                        );
                    }
                }
            }
        }
    }

    // [MTG-256][MTG-096][MTG-097]
    /// 分かれた後の参加中に Kiroscribe を再起動しても、検出を続け、退出の行で終わる。
    #[test]
    fn restart_after_split_continues_the_huddle_until_the_leave_line() {
        for store in [REGULAR, STORE] {
            for moved in [false, true] {
                for mic in [true, false] {
                    for newer in [REGULAR, STORE] {
                        let mut s = Installs::shared_then_split(&[REGULAR, STORE], mic, 12, moved);
                        s.write(!newer, &[]);
                        s.write(newer, &[]);
                        set_mtime_secs(&s.path(!newer), 10);
                        s.to(100);
                        s.restart_app();
                        s.to(200);
                        s.leave(store);
                        s.to(400);
                        assert_eq!(
                            s.events,
                            [(106, true), (220, false)],
                            "store={store} moved={moved} mic={mic} newer={newer}"
                        );
                    }
                }
            }
        }
    }

    /// 参加中に専用ログが切り替わり、次の専用ログができる前に再参加し、専用ログができた後に
    /// Kiroscribe を起動し直すと、切り替え前の参加の行だけでは録音を再開しない。
    /// 録音セッションが Active なら再開する。
    // [MTG-296][MTG-297]
    #[test]
    fn restart_does_not_resume_from_the_join_before_the_package_log_switch_without_audio() {
        let started: &[&str] = &["huddleState STARTED,", "sh_room_join,"];
        let rejoined: &[&str] = &[
            "sh_room_leave,",
            "huddleState NOT_STARTED,",
            "huddleState STARTED,",
            "sh_room_join,",
        ];
        let join_only: &[&str] = &["sh_room_join,"];
        for (before, between) in [(started, rejoined), (join_only, join_only)] {
            for capture in [false, true] {
                let mut s = Installs::running(&[STORE]);
                s.capture = true;
                s.write(STORE, &[]);
                s.to(20);
                s.write(
                    STORE,
                    &before.iter().map(|row| (*row, 20)).collect::<Vec<_>>(),
                );
                s.capture_only = true;
                s.to(60);
                assert_eq!(s.events, [(26, true)]);
                s.rotate(STORE, STORE);
                s.write(
                    REGULAR,
                    &between.iter().map(|row| (*row, 62)).collect::<Vec<_>>(),
                );
                s.to(70);
                s.write(STORE, &[]);
                s.to(80);
                s.restart_app();
                s.capture_only = capture;
                s.to(200);
                let expected: &[(i64, bool)] = if capture { &[(86, true)] } else { &[] };
                assert_eq!(s.events, expected, "between={between:?} capture={capture}");
            }
        }
    }

    // [MTG-088][MTG-093][MTG-094]
    /// 別々のログは独立に読む。聞くだけの参加も、どちらの場所のログでも同じ時間に検出する。
    #[test]
    fn separate_logs_are_read_independently() {
        for store in [REGULAR, STORE] {
            // 参加の直後にログが回る。もう一方のログのほうが新しい。
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(STORE, &[]);
            s.write(REGULAR, &[]);
            set_mtime_secs(&s.path(store), 10);
            s.to(10);
            s.join(store, false);
            s.to(30);
            s.rotate(store, store);
            s.write(store, &[]);
            s.to(50);
            s.write(
                !store,
                &[("huddleState NOT_STARTED,", 50), ("sh_room_join,", 51)],
            );
            s.to(200);
            s.leave(store);
            // 続けて、もう一方の Slack で参加する。
            s.to(230);
            s.join(!store, false);
            s.to(400);
            // 退出の行を書かずに、参加した側だけが終了する。
            s.exit(!store);
            s.to(600);
            assert_eq!(
                s.events,
                [(16, true), (220, false), (236, true), (420, false)],
                "store={store}"
            );
            let location = SlackInstall::from_image_path(exe_of(!store)).location();
            assert_eq!(s.locations.last(), Some(&(232, location)));
        }
    }

    /// 自分の参加の行を読めないハドルで、4 秒からマイクを使う。
    /// 30 秒ごとに `peer_rows` が出る間、300 秒まで 1 つの会議が続くことを確かめる。
    fn mic_meeting_with_peers(peer_rows: &[&str]) -> Installs {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[("huddleState NOT_STARTED,", -10)]);
        s.to(4);
        s.mic = true;
        for at in (30..300).step_by(30) {
            s.to(at);
            for row in peer_rows {
                s.write(REGULAR, &[(row, at)]);
            }
        }
        s.to(300);
        assert_eq!(s.events, [(70, true)], "{peer_rows:?}");
        s
    }

    // [MTG-118][MTG-123][MTG-007]
    /// ほかの人の参加と退出の行が続いても、マイクの使用が終わるまで途切れない。
    #[test]
    fn peer_rows_do_not_interrupt_the_mic_meeting() {
        for peer_rows in [
            &["sh_room_join,"][..],
            &["sh_room_leave,"],
            &["sh_room_join,", "sh_room_leave,"],
            &["sh_room_leave,", "sh_room_join,"],
        ] {
            let mut s = mic_meeting_with_peers(peer_rows);
            s.mic = false;
            s.to(400);
            assert_eq!(s.events, [(70, true), (320, false)], "{peer_rows:?}");
        }
    }

    // [MTG-124][MTG-007]
    /// マイクでの判定中に参加の行を読んでいれば、マイクの使用が終わるとログでの判定に戻り、
    /// ハドルの外の短い録音では始まらない。
    #[test]
    fn the_mic_meeting_returns_to_log_when_the_mic_stops_after_a_peer_join() {
        let mut s = mic_meeting_with_peers(&["sh_room_join,"]);
        s.mic = false;
        s.to(302);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.to(400);
        s.mic = true;
        s.to(410);
        s.mic = false;
        s.to(500);
        assert_eq!(s.events, [(70, true), (320, false)]);
    }

    // [MTG-052][MTG-114][MTG-123]
    /// ログが 20 秒以上見つからずに戻っても、時刻の形が合わない行の後に正しい行を読んでも、途切れない。
    #[test]
    fn returning_to_a_readable_log_does_not_interrupt_the_mic_meeting() {
        for missing in [true, false] {
            let mut s = mic_meeting_with_peers(&[]);
            let path = s.path(REGULAR);
            if missing {
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(330);
                assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
                fs::rename(path.with_extension("kept"), &path).unwrap();
            } else {
                let mut file = OpenOptions::new().append(true).open(&path).unwrap();
                io::Write::write_all(&mut file, b"info: [HUDDLES] sh_room_join,\n").unwrap();
                s.to(330);
                assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
                s.write(REGULAR, &[("sh_room_join,", 330)]);
            }
            s.to(400);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
            s.mic = false;
            s.to(500);
            assert_eq!(s.events, [(70, true), (420, false)], "missing={missing}");
        }
    }

    // [MTG-120]
    /// 自分の参加の行を読んだらログでの判定に戻り、マイクを使い続けても退出の行で終わる。
    #[test]
    fn own_join_returns_the_mic_meeting_to_log() {
        let mut s = mic_meeting_with_peers(&["sh_room_join,"]);
        s.join(REGULAR, true);
        s.to(302);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.to(400);
        s.leave(REGULAR);
        s.mic = true;
        s.to(440);
        assert_eq!(s.events, [(70, true), (420, false)]);
    }

    // [MTG-224][MTG-227][MTG-007]
    /// 自分の参加と `huddleState` の行を読めないハドルは、ほかの人の退出の行では終わらず、
    /// 録音セッションが Active でなくなると終わる。
    #[test]
    fn peer_leaves_do_not_interrupt_the_huddle_while_the_state_is_missing() {
        for own_leave in [false, true] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(4);
            s.mic = true;
            for at in (50..300).step_by(50) {
                s.to(at);
                s.write(REGULAR, &[("sh_room_join,", at)]);
                s.to(at + 24);
                s.write(REGULAR, &[("sh_room_leave,", at + 24)]);
            }
            s.to(300);
            assert_eq!(s.slack.mode, SlackMode::Log);
            if own_leave {
                s.write(REGULAR, &[("sh_room_leave,", 300)]);
            }
            s.mic = false;
            s.to(400);
            assert_eq!(
                s.events,
                [(56, true), (320, false)],
                "own_leave={own_leave}"
            );
        }
    }

    // [MTG-228][MTG-007]
    /// `huddleState` の行を読めず、最後の行が退出のときは、ハドルの外の短い録音では始まらない。
    /// 参加中に Kiroscribe を起動し直した場合は、マイクを 60 秒使うと始まる。
    #[test]
    fn a_recording_after_a_leave_row_does_not_start_while_the_state_is_missing() {
        for (seconds, expected) in [(10, vec![]), (100, vec![(370, true), (424, false)])] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[("sh_room_join,", 0)]);
            s.to(60);
            s.write(REGULAR, &[("sh_room_leave,", 60)]);
            s.to(200);
            s.restart_app();
            s.to(304);
            s.mic = true;
            s.to(304 + seconds);
            s.mic = false;
            s.to(500);
            assert_eq!(s.events, expected, "seconds={seconds}");
        }
    }

    // [MTG-224][MTG-007]
    /// ハドルの外の録音が始まり、会議の開始が確定する前に退出の行が出たら、会議は始まらない。
    #[test]
    fn a_leave_row_before_the_start_is_confirmed_cancels_the_meeting() {
        for seconds in [0, 2] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[("sh_room_join,", 0)]);
            s.to(100);
            s.mic = true;
            s.to(100 + seconds);
            s.write(REGULAR, &[("sh_room_leave,", 100 + seconds)]);
            s.to(130);
            s.mic = false;
            s.to(200);
            assert_eq!(s.events, [], "seconds={seconds}");
        }
    }

    // [MTG-227][MTG-228][MTG-094]
    /// ほかの人の退出の後も続けた参加は、その後の出来事で終わり、次の短い録音では始まらない。
    #[test]
    fn a_huddle_kept_after_a_leave_row_does_not_remain_after_it_ends() {
        for end in [
            "capture",
            "own_leave",
            "state",
            "started",
            "exit",
            "restart",
            "rotate",
            "missing",
        ] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[("sh_room_join,", 0)]);
            s.to(4);
            s.mic = true;
            s.to(50);
            s.write(REGULAR, &[("sh_room_leave,", 50)]);
            s.to(100);
            assert_eq!(s.events, [(10, true)], "{end}");
            let path = s.path(REGULAR);
            let mut ended = 120;
            match end {
                // 状態の行を読めたら、録音セッションが続いていても状態で決める。
                "state" => {
                    s.write(REGULAR, &[("huddleState NOT_STARTED,", 100)]);
                    s.to(110);
                }
                // `STARTED` でも、退出の行の後は、録音セッションが終わったら終わる。
                "started" => {
                    s.write(REGULAR, &[("huddleState STARTED,", 100)]);
                    s.to(102);
                    ended = 122;
                }
                "own_leave" => s.write(REGULAR, &[("sh_room_leave,", 100)]),
                "exit" | "restart" => s.running.clear(),
                // ログが回っただけでは終わらない。
                "rotate" => {
                    s.rotate(REGULAR, REGULAR);
                    s.write(REGULAR, &[]);
                    s.to(200);
                    ended = 220;
                }
                "missing" => fs::rename(&path, path.with_extension("kept")).unwrap(),
                _ => {}
            }
            s.mic = false;
            s.to(250);
            if end == "missing" {
                fs::rename(path.with_extension("kept"), &path).unwrap();
            }
            if end == "restart" {
                s.running = vec![(Some(REGULAR_EXE), Some(250))];
            }
            if end == "started" {
                s.write(REGULAR, &[("huddleState NOT_STARTED,", 250)]);
            }
            s.to(330);
            s.mic = true;
            s.to(340);
            s.mic = false;
            s.to(400);
            assert_eq!(s.events, [(10, true), (ended, false)], "{end}");
        }
    }

    // [MTG-088]
    /// もう一方のログに、ほかの人の参加の行が続いても、参加中の会議は途切れない。
    #[test]
    fn peer_joins_in_the_other_log_do_not_interrupt_the_huddle() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(store, &[]);
            s.write(!store, &[("huddleState NOT_STARTED,", -10)]);
            s.to(48);
            s.join(store, true);
            s.to(56);
            s.write(!store, &[]);
            for at in [72, 126, 156, 186, 240, 300] {
                s.to(at);
                s.write(!store, &[("sh_room_join,", at)]);
                s.to(at + 8);
                s.write(store, &[]);
            }
            s.to(400);
            s.leave(store);
            s.to(500);
            assert_eq!(s.events, [(54, true), (420, false)], "store={store}");
        }
    }

    // [MTG-089][MTG-096]
    /// 参加中にログが回り、新しいファイルが 24 秒見つからなくても、戻ってから検出する。
    #[test]
    fn a_missing_log_is_detected_again_while_another_install_is_running() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(STORE, &[]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(store, false);
            s.to(50);
            s.rotate(store, store);
            s.write(store, &[]);
            s.to(100);
            let path = s.path(store);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(124);
            fs::rename(path.with_extension("kept"), &path).unwrap();
            s.to(200);
            s.leave(store);
            s.to(400);
            assert_eq!(s.events, [(8, true), (220, false)], "store={store}");
        }
    }

    // [MTG-264]
    /// 参加の後に起動した Slack が、状態の行を書いてもマイクを使っても、参加中の会議は終わらない。
    #[test]
    fn an_install_launched_during_the_huddle_does_not_end_it() {
        for mic in [true, false] {
            let mut s = Installs::running(&[REGULAR]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, mic);
            s.to(50);
            s.running.push((Some(STORE_EXE), Some(50)));
            s.to(54);
            s.write(STORE, &[("huddleState NOT_STARTED,", 53)]);
            s.to(66);
            s.mic = true;
            s.to(72);
            s.mic = false;
            s.to(82);
            s.rotate(REGULAR, REGULAR);
            s.write(REGULAR, &[]);
            s.to(200);
            s.leave(REGULAR);
            s.to(400);
            assert_eq!(s.events, [(8, true), (220, false)], "mic={mic}");
        }
    }

    // [MTG-239]
    /// 同じ Slack が参加の後に足したプロセスは、参加の後に起動した Slack とはみなさない。
    #[test]
    fn helper_processes_do_not_hide_the_end_of_a_shared_huddle() {
        let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 12, false);
        s.running.push((Some(STORE_EXE), Some(5)));
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(200);
        s.leave(STORE);
        s.to(400);
        assert_eq!(s.events, [(8, true), (220, false)]);
    }

    // [MTG-256]
    /// Store 版の起動時刻だけを読めなくても、ログが分かれたときに会議は途切れない。
    #[test]
    fn an_unreadable_participant_start_does_not_interrupt_the_huddle_after_split() {
        for moved in [false, true] {
            for gap in [0, 6] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                s.running[1].1 = None;
                s.write(REGULAR, &[]);
                s.to(2);
                s.join(REGULAR, true);
                s.to(12);
                s.rotate(REGULAR, moved);
                s.write(REGULAR, &[]);
                s.to(12 + gap);
                s.write(STORE, &[]);
                s.to(200);
                s.leave(STORE);
                s.to(400);
                assert_eq!(s.events, [(8, true), (220, false)], "{moved} {gap}");
            }
        }
    }

    // [MTG-218]
    /// 使っていない Slack の古いログがあっても、Slack の再起動より前の `STARTED` の後の参加を検出する。
    #[test]
    fn an_old_started_row_does_not_hide_a_new_join_next_to_an_unused_log() {
        for store in [REGULAR, STORE] {
            for mic in [true, false] {
                let mut s = Installs::running(&[store]);
                s.write(!store, &[]);
                s.write(
                    store,
                    &[("huddleState STARTED,", -500), ("sh_room_join,", -499)],
                );
                s.to(50);
                s.mic = mic;
                s.capture = mic;
                // 参加の行が先に出る。マイクを使うときは、`huddleState` の行が出ない。
                s.write(store, &[("sh_room_join,", 50)]);
                if !mic {
                    s.write(store, &[("huddleState STARTED,", 51)]);
                }
                s.to(200);
                s.leave(store);
                s.to(260);
                assert_eq!(
                    s.events,
                    [(56, true), (220, false)],
                    "store={store} mic={mic}"
                );
            }
        }
    }

    // [MTG-267]
    /// 使っていない Slack の古いログがあっても、参加中に起動した Kiroscribe は、その後の参加と退出の行を使う。
    #[test]
    fn rows_after_startup_are_used_next_to_an_unused_log() {
        for store in [REGULAR, STORE] {
            // 状態の行が無い退出で終わる。
            let mut s = Installs::running(&[store]);
            s.write(!store, &[]);
            s.write(
                store,
                &[("huddleState STARTED,", -30), ("sh_room_join,", -29)],
            );
            s.to(100);
            s.write(store, &[("sh_room_leave,", 100)]);
            s.to(200);
            assert_eq!(s.events, [(4, true), (120, false)], "store={store}");

            // ほかの人の退出の後に再起動し、次の参加の行で再び検出する。
            let mut s = Installs::running(&[store]);
            s.write(!store, &[]);
            s.to(20);
            s.join(store, false);
            s.to(32);
            s.write(store, &[("sh_room_leave,", 32)]);
            s.to(40);
            s.restart_app();
            s.to(108);
            s.write(store, &[("sh_room_join,", 108)]);
            s.to(200);
            s.leave(store);
            s.to(260);
            assert_eq!(s.events, [(114, true), (220, false)], "store={store}");
        }
    }

    // [MTG-114][MTG-120]
    /// 使っていない Slack の古いログがあっても、時刻の無い行の後の参加の行で、ログでの判定に戻る。
    #[test]
    fn a_join_returns_to_log_next_to_an_unused_log() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[store]);
            s.write(!store, &[]);
            s.write(
                store,
                &[("huddleState STARTED,", -500), ("sh_room_join,", -499)],
            );
            s.to(10);
            s.write_without_time(store, "sh_room_join");
            s.to(20);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
            s.write(store, &[("sh_room_join,", 20)]);
            s.to(22);
            assert_eq!(s.slack.mode, SlackMode::Log, "store={store}");
        }
    }

    /// 使っていない Slack のログに、最後の行が `last` の古い行を書く。
    fn write_unused_log(s: &Installs, store: bool, last: &str) {
        const OLD: i64 = -86_400;
        let (started, join) = (("huddleState STARTED,", OLD), ("sh_room_join,", OLD + 1));
        let leave = ("sh_room_leave,", OLD + 2);
        match last {
            "started" => s.write(store, &[join, started]),
            "not_started" => s.write(
                store,
                &[started, join, leave, ("huddleState NOT_STARTED,", OLD + 3)],
            ),
            "join" => s.write(store, &[started, join]),
            "leave" => s.write(store, &[started, join, leave]),
            _ => {
                s.write(store, &[started, join]);
                s.write_without_time(store, "sh_room_leave");
            }
        }
        set_mtime_secs(&s.path(store), 10);
    }

    // [MTG-091][MTG-098]
    /// 使っていない Slack の古いログに残る行は、どの種類でも、開始と終了の時刻を変えない。
    #[test]
    fn old_rows_of_an_unused_slack_do_not_change_detection() {
        for store in [REGULAR, STORE] {
            for last in ["none", "started", "not_started", "join", "leave", "no_time"] {
                let mut s = Installs::running(&[store]);
                if last != "none" {
                    write_unused_log(&s, !store, last);
                }
                s.write(store, &[]);
                s.to(10);
                // 参加していない間に、マイクを 10 秒使う。
                s.mic = true;
                s.to(20);
                s.mic = false;
                s.to(50);
                // 聞くだけの参加を、状態の行が無い退出で終える。
                s.join(store, false);
                s.to(100);
                s.write(store, &[("sh_room_leave,", 100)]);
                s.to(200);
                // マイクを使う参加中に、ログが 70 秒見つからない。その間に Kiroscribe を再起動する。
                s.join(store, true);
                s.to(240);
                let path = s.path(store);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(280);
                assert_eq!(s.events, [(56, true), (120, false), (206, true)]);
                s.restart_app();
                s.to(310);
                fs::rename(path.with_extension("kept"), &path).unwrap();
                s.to(400);
                s.leave(store);
                // 参加の行が無い参加中に、マイクでの判定に切り替わってから、ログが 24 秒見つからない。
                s.to(450);
                s.mic = true;
                s.to(540);
                s.lose(store, 24);
                s.to(700);
                s.mic = false;
                s.to(800);
                assert_eq!(
                    s.events,
                    [(286, true), (420, false), (516, true), (720, false)],
                    "store={store} last={last}"
                );
            }
        }
    }

    // [MTG-091][MTG-098][MTG-111]
    /// 動いている Slack のログが 20 秒以上見つからないときは、使っていないログが残っていても、マイクで判定する。
    #[test]
    fn an_unused_log_does_not_replace_a_lost_log() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[store]);
            s.write(!store, &[]);
            set_mtime_secs(&s.path(!store), 10);
            s.write(store, &[]);
            s.to(10);
            s.join(store, true);
            s.to(100);
            s.lose(store, 70);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
            s.to(200);
            assert_eq!(
                s.slack.mode,
                SlackMode::Log,
                "見つけ直したら、ログで判定する"
            );
            s.leave(store);
            s.to(260);
            assert_eq!(s.events, [(16, true), (220, false)], "store={store}");
        }
    }

    // [MTG-102][MTG-117]
    /// 専用のログが無い Store 版の起動の直後に Kiroscribe を起動しても、マイクの継続時間は変わらない。
    #[test]
    fn the_mic_timer_starts_before_a_launched_slack_writes_its_first_row() {
        let mut s = Installs::running(&[]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.running.push((Some(STORE_EXE), Some(-1)));
        s.mic = true;
        s.to(0);
        s.write(REGULAR, &[]);
        s.to(58);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.to(60);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
    }

    // [MTG-101]
    /// もう一方の Slack の後に起動した Slack が、自分のログを作るまでの間は、マイクでの判定に切り替えない。
    #[test]
    fn a_launching_slack_is_given_time_to_create_its_log() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(10);
        s.exit(STORE);
        s.running.push((Some(REGULAR_EXE), Some(11)));
        s.to(20);
        s.write(REGULAR, &[]);
        s.to(26);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.join(REGULAR, false);
        s.to(100);
        s.leave(REGULAR);
        s.to(160);
        assert_eq!(s.events, [(32, true), (120, false)]);
    }

    // [MTG-121]
    /// マイクの使用で判定している間に初めて読んだログの過去の行では、ログでの判定に戻さない。
    #[test]
    fn past_rows_of_a_new_log_do_not_end_a_mic_meeting() {
        let past = [("huddleState NOT_STARTED,", -50), ("sh_room_join,", -49)];
        for store in [REGULAR, STORE] {
            // 参加の行が無い参加中に、ログが 24 秒見つからない。
            let mut s = Installs::running(&[store]);
            s.write(!store, &[]);
            set_mtime_secs(&s.path(!store), 10);
            s.write(store, &past);
            s.to(10);
            s.mic = true;
            s.to(100);
            s.lose(store, 24);
            s.to(170);
            s.mic = false;
            s.to(230);
            assert_eq!(s.events, [(76, true), (190, false)], "store={store}");

            // もう一方の Slack のログを、参加中に初めて見つける。
            let mut s = Installs::running(&[store, !store]);
            s.write(store, &[]);
            s.write(!store, &past);
            let path = s.path(!store);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(10);
            s.mic = true;
            s.to(100);
            fs::rename(path.with_extension("kept"), &path).unwrap();
            s.to(200);
            s.mic = false;
            s.to(260);
            assert_eq!(s.events, [(76, true), (220, false)], "store={store}");

            // 時刻の無い行を読んだ回に、もう一方のログの過去の行も読む。
            let mut s = Installs::running(&[store, !store]);
            s.write_without_time(store, "sh_room_join");
            s.write(!store, &past);
            set_mtime_secs(&s.path(store), 10);
            s.to(20);
            assert_eq!(
                s.slack.reason,
                Some(SlackFallbackReason::BadTimestamp),
                "store={store}"
            );
        }
    }

    // [MTG-246]
    /// 初めから別々のログを使うときは、片方のログが一時的に消えて戻っても、参加を共有の行とみなさない。
    #[test]
    fn a_returned_log_does_not_turn_a_separate_huddle_into_a_shared_one() {
        for store in [REGULAR, STORE] {
            for exits in [false, true] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                s.write(REGULAR, &[]);
                s.write(STORE, &[]);
                s.to(10);
                s.join(store, false);
                s.to(50);
                s.lose(!store, 24);
                if exits {
                    // 退出の行を書かずに、参加した側だけが終了する。
                    s.to(200);
                    s.exit(store);
                } else {
                    s.write(!store, &[("huddleState NOT_STARTED,", 74)]);
                    s.to(200);
                    s.leave(store);
                }
                s.to(320);
                assert_eq!(
                    s.events,
                    [(16, true), (220, false)],
                    "store={store} exits={exits}"
                );
            }
        }
    }

    // [MTG-256]
    /// ログが分かれた後に、参加している Slack 自身が `STARTED` を書いても、聞くだけの参加は終わらない。
    #[test]
    fn a_started_row_does_not_end_a_shared_huddle() {
        for moved in [false, true] {
            let mut s = Installs::shared_then_split(&[REGULAR, STORE], false, 12, moved);
            s.write(REGULAR, &[]);
            s.write(STORE, &[]);
            s.to(60);
            s.write(STORE, &[("huddleState STARTED,", 60)]);
            s.to(200);
            s.leave(STORE);
            s.to(400);
            assert_eq!(s.events, [(8, true), (220, false)], "moved={moved}");
        }
    }

    // [MTG-257][MTG-266]
    /// 終わりの行を読んだ後にもう一度参加しても、前の参加は残らない。
    #[test]
    fn a_later_started_row_does_not_hide_the_end_of_a_shared_huddle() {
        let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 12, false);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(100);
        s.leave(STORE);
        s.to(150);
        s.join(STORE, true);
        s.to(160);
        s.restart_app();
        s.to(200);
        // 退出の行を書かずに、参加した側だけが終了する。
        s.mic = false;
        s.exit(STORE);
        s.to(400);
        assert_eq!(s.events, [(166, true), (220, false)]);
    }

    // [MTG-264]
    /// 参加の後に起動した Slack が、状態の行を書いて終了しても、参加中の会議は終わらない。
    #[test]
    fn an_install_that_came_and_went_during_the_huddle_does_not_end_it() {
        for exit_at in [60, 80] {
            let mut s = Installs::running(&[REGULAR]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, false);
            s.to(50);
            s.running.push((Some(STORE_EXE), Some(50)));
            s.to(54);
            s.write(STORE, &[("huddleState NOT_STARTED,", 53)]);
            s.to(exit_at);
            s.exit(STORE);
            s.to(200);
            s.leave(REGULAR);
            s.to(400);
            assert_eq!(s.events, [(8, true), (220, false)], "exit_at={exit_at}");
        }
    }

    // [MTG-103][MTG-104][MTG-114][MTG-115]
    /// 時刻の無い行は、動いている Slack が書くログに出たときだけ、マイクでの判定に切り替える。
    #[test]
    fn a_row_without_time_switches_only_in_a_log_in_use() {
        for store in [REGULAR, STORE] {
            // 使っていない側の古いログにある。
            let mut s = Installs::running(&[store]);
            s.write_without_time(!store, "sh_room_join");
            s.write(store, &[]);
            set_mtime_secs(&s.path(!store), 10);
            s.to(10);
            assert_eq!(s.slack.mode, SlackMode::Log, "store={store}");
            s.join(store, false);
            s.to(100);
            s.leave(store);
            s.to(160);
            assert_eq!(s.events, [(16, true), (120, false)], "store={store}");

            // 両方が動いている。
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write_without_time(!store, "sh_room_join");
            s.write(store, &[]);
            s.to(0);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));

            // Slack が動いていない間に読んだ古いログの行は、起動した Slack の検出に使わない。
            let mut s = Installs::running(&[]);
            s.write(store, &[]);
            set_mtime_secs(&s.path(store), 10);
            s.write_without_time(!store, "sh_room_join");
            set_mtime_secs(&s.path(!store), 20);
            s.to(10);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
            s.running.push((Some(exe_of(store)), Some(11)));
            s.to(20);
            assert_eq!(s.slack.mode, SlackMode::Log, "store={store}");

            // Slack が動いていないときと、どの Slack か分からないときは、更新の時刻が最も新しいログを使う。
            for unknown in [false, true] {
                for newest in [false, true] {
                    let mut s = Installs::running(&[]);
                    if unknown {
                        s.running.push((None, Some(-100)));
                    }
                    s.write_without_time(store, "sh_room_join");
                    s.write(!store, &[]);
                    set_mtime_secs(&s.path(store), 20);
                    set_mtime_secs(&s.path(!store), if newest { 10 } else { 30 });
                    s.to(0);
                    let reason = newest.then_some(SlackFallbackReason::BadTimestamp);
                    assert_eq!(s.slack.reason, reason, "store={store} unknown={unknown}");
                }
            }
        }
    }

    // [MTG-049]
    /// パッケージのフォルダ名の大文字と小文字が定数と違っても、同じログを 1 回だけ登録する。
    #[test]
    fn a_package_folder_in_another_case_is_registered_once() {
        let root = dir();
        let local = root.path().join("local");
        let packages = local.join("Packages");
        let log = package_log(&packages.join("91750d7e.slack_ABCD012345678"));
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, started_join_lines()).unwrap();
        // 大文字と小文字を区別するファイルシステムでも、定数の表記のパスで同じファイルを開けるようにする。
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            packages.join("91750d7e.slack_ABCD012345678"),
            packages.join("91750D7E.Slack_abcd012345678"),
        )
        .unwrap();
        let mut slack = SlackWatcher::with_roots(&local, root.path().join("roaming"));
        let processes = [SlackProcess::from_image_path(Some(STORE_EXE), Some(0))];
        for now in [0, 2_000, SEARCH_INTERVAL_MS] {
            let update = slack.poll_with_processes(now, false, &processes, false);
            assert!(update.view.in_huddle());
            assert_eq!(slack.logs.len(), 1, "{now} ms");
        }
    }

    // [MTG-094]
    /// 両方の場所のログを読んでいるときに、回ったファイルがもう一方の場所へ移っても、残りの行を読む。
    #[test]
    fn rows_left_in_a_file_moved_to_the_other_location_are_read() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.write(STORE, &[]);
            s.to(10);
            s.join(store, false);
            s.to(100);
            s.leave(store);
            s.rotate(store, !store);
            s.write(store, &[]);
            s.to(200);
            assert_eq!(s.events, [(16, true), (120, false)], "store={store}");
        }
    }

    // [MTG-088]
    /// 共有のログが分かれた後に、もう一方の Slack で続けて参加しても、同じ時間で検出する。
    #[test]
    fn the_other_slack_can_join_next_after_the_logs_split() {
        for store in [REGULAR, STORE] {
            for moved in [false, true] {
                for mic in [true, false] {
                    let mut s = Installs::shared_then_split(&[REGULAR, STORE], mic, 12, moved);
                    s.write(REGULAR, &[]);
                    s.write(STORE, &[]);
                    s.to(100);
                    s.leave(store);
                    s.to(150);
                    s.join(!store, mic);
                    s.to(250);
                    s.leave(!store);
                    s.to(400);
                    assert_eq!(
                        s.events,
                        [(8, true), (120, false), (156, true), (270, false)],
                        "store={store} moved={moved} mic={mic}"
                    );
                }
            }
        }
    }

    /// 通常版で退出した後、終了の猶予の間に専用のログができても、終わった参加は参加中に戻らない。
    #[test]
    fn a_log_created_during_the_end_grace_does_not_resume_the_huddle() {
        for mic in [true, false] {
            for moved in [false, true] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                s.write(REGULAR, &[]);
                s.to(2);
                s.join(REGULAR, mic);
                s.to(100);
                s.leave(REGULAR);
                s.to(106);
                if moved {
                    s.rotate(REGULAR, STORE);
                    s.write(REGULAR, &[]);
                }
                s.write(STORE, &[]);
                s.to(300);
                assert_eq!(
                    s.events,
                    [(8, true), (120, false)],
                    "mic={mic} moved={moved}"
                );
            }
        }
    }

    /// 参加中のログが無いときは、更新の時刻が新しいログより、最後に行を読んだログを判定の様子に出す。
    // [MTG-093]
    #[test]
    fn the_last_log_with_a_row_is_shown_before_a_newer_file() {
        let mut s = both_logs(&[REGULAR, STORE]);
        for (last, newer) in [(REGULAR, STORE), (STORE, REGULAR)] {
            s.write(last, &[("sh_room_leave,", s.now + 1)]);
            modify_at(&s, last, s.now + 1);
            modify_at(&s, newer, s.now + 600);
            s.to(s.now + 2);
            assert_eq!(s.slack.shown.as_ref(), Some(&s.path(last)), "{last}");
            s.to(s.now + 10);
            assert_eq!(s.slack.shown.as_ref(), Some(&s.path(last)), "{last}");
        }
    }

    /// 動いている Slack のログは 2 秒ごとに、ほかの場所のログは 60 秒ごとに探す。
    // [MTG-089]
    #[test]
    fn a_log_in_another_place_is_searched_every_sixty_seconds() {
        for (running, found) in [(false, 60), (true, 24)] {
            let mut s = Installs::running(&[REGULAR]);
            s.write(REGULAR, &[]);
            s.to(20);
            if running {
                s.running.push((Some(STORE_EXE), Some(-100)));
            }
            s.to(22);
            s.write(STORE, &[]);
            s.to(found - 2);
            assert_eq!(s.slack.logs.len(), 1, "{running}");
            s.to(found);
            assert_eq!(s.slack.logs.len(), 2, "{running}");
        }
    }

    // [MTG-093]
    /// 参加中のログも最後に行を読んだログも無いときは、更新の時刻が最も新しいログを判定の様子に出す。
    #[test]
    fn the_most_recently_updated_log_is_shown() {
        let mut s = Installs::running(&[]);
        let packages = s.root.path().join("local").join("Packages");
        let msix = package_log(&packages.join("com.tinyspeck.slackdesktop_fedc765432109"));
        fs::create_dir_all(msix.parent().unwrap()).unwrap();
        fs::write(&msix, "info: ready\n").unwrap();
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        let (regular, store) = (s.path(REGULAR), s.path(STORE));
        for (path, secs) in [(&msix, 10), (&regular, 20), (&store, 30)] {
            set_mtime_secs(path, secs);
        }
        s.to(0);
        assert_eq!(s.slack.shown.as_ref(), Some(&store));
        set_mtime_secs(&msix, 40);
        fs::remove_file(&store).unwrap();
        s.to(30);
        assert_eq!(s.slack.shown.as_ref(), Some(&msix));
    }

    // [MTG-243]
    /// 直前の参加の時刻は、終了の猶予が過ぎたときと、ログが見つからなくなったときに消す。
    #[test]
    fn the_last_huddle_time_is_cleared_after_the_grace() {
        for lost in [false, true] {
            let mut s = Installs::running(&[REGULAR]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, false);
            s.to(20);
            assert!(s.slack.last_in_huddle_ms.is_some());
            if lost {
                fs::remove_file(s.path(REGULAR)).unwrap();
                s.to(42);
                assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
            } else {
                s.leave(REGULAR);
                s.to(38);
                assert!(s.slack.last_in_huddle_ms.is_some());
                s.to(40);
            }
            assert_eq!(s.slack.last_in_huddle_ms, None, "lost={lost}");
        }
    }

    // [MTG-120]
    /// 専用のログが無い Store 版を起動し直しても、次の参加の行まで、マイクでの判定を保つ。
    #[test]
    fn a_relaunched_store_without_its_own_log_keeps_the_mic_judgement() {
        // 専用のログのフォルダだけが残っている場合も確かめる。
        for leftover in [false, true] {
            let mut s = Installs::running(&[]);
            s.running.push((None, None));
            s.write(REGULAR, &[]);
            if leftover {
                fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            }
            s.to(10);
            s.mic = true;
            s.to(50);
            s.write(REGULAR, &[]);
            s.to(100);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
            s.mic = false;
            s.running.clear();
            s.to(130);
            s.running.push((Some(STORE_EXE), Some(130)));
            s.to(134);
            s.write(REGULAR, &[]);
            s.to(140);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
            s.mic = true;
            s.to(200);
            s.mic = false;
            s.to(240);
            assert_eq!(
                s.events,
                [(76, true), (120, false), (146, true), (220, false)],
                "leftover={leftover}"
            );
        }
    }

    // [MTG-099][MTG-102]
    /// 専用のログが無い Store 版の起動の直後に、ログが見つからない扱いにしない。
    #[test]
    fn a_launched_store_without_its_own_log_is_given_time_to_write() {
        let mut s = Installs::running(&[]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.to(10);
        s.running.push((Some(STORE_EXE), Some(10)));
        for at in (12..=40).step_by(2) {
            if at == 18 {
                s.write(REGULAR, &[]);
            }
            s.to(at);
            assert_eq!(s.slack.reason, None, "{at} 秒");
        }

        // 行を書く前に、ログが 18 秒見つからない。
        let mut s = Installs::running(&[]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.to(10);
        s.running.push((Some(STORE_EXE), Some(10)));
        s.to(18);
        s.mic = true;
        s.lose(REGULAR, 18);
        s.write(REGULAR, &[]);
        s.to(60);
        s.mic = false;
        s.to(100);
        assert_eq!(s.events, []);

        // 20 秒たっても書かないときは、使っていないログとする。
        let mut s = Installs::running(&[]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.to(10);
        s.running.push((Some(STORE_EXE), Some(10)));
        s.to(28);
        assert_eq!(s.slack.reason, None);
        s.to(30);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
    }

    // [MTG-257]
    /// もう一方のログの行で終わった共有の参加は、片方の Slack の終了や再起動の後も、参加中に戻らない。
    #[test]
    fn a_finished_shared_huddle_stays_finished_after_an_install_stops() {
        for joined in [REGULAR, STORE] {
            for moved in [false, true] {
                for restarts in [false, true] {
                    let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 12, moved);
                    s.capture = true;
                    s.write(REGULAR, &[]);
                    s.write(STORE, &[]);
                    s.to(100);
                    if !restarts {
                        s.exit(!joined);
                    }
                    s.to(200);
                    s.leave(joined);
                    s.to(210);
                    if restarts {
                        s.exit(!joined);
                        s.running.push((Some(exe_of(!joined)), Some(210)));
                    }
                    s.to(300);
                    // ハドルの外で、マイクを 10 秒使う。
                    s.mic = true;
                    s.to(310);
                    s.mic = false;
                    s.to(360);
                    assert_eq!(
                        s.events,
                        [(8, true), (220, false)],
                        "joined={joined} moved={moved} restarts={restarts}"
                    );
                }
            }
        }
    }

    // [MTG-115]
    /// 動いている Slack の時刻の無い行で切り替えた後は、そのログが 20 秒以上消えても、マイクでの判定を保つ。
    #[test]
    fn a_lost_log_does_not_cancel_the_switch_by_a_row_without_time() {
        for store in [REGULAR, STORE] {
            for secs in [24, 50] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                s.write(REGULAR, &[]);
                s.write(STORE, &[]);
                s.to(10);
                s.write_without_time(store, "sh_room_join");
                s.mic = true;
                s.to(30);
                s.lose(store, secs);
                s.to(200);
                s.mic = false;
                s.to(240);
                assert_eq!(
                    s.events,
                    [(16, true), (220, false)],
                    "store={store} secs={secs}"
                );
            }
        }
    }

    // [MTG-115]
    /// 時刻の無い行で切り替えた後に Slack が起動しても、その Slack が書くログの行なら、マイクでの判定を保つ。
    #[test]
    fn a_switch_by_a_row_without_time_is_kept_for_the_log_in_use() {
        let bad = Some(SlackFallbackReason::BadTimestamp);
        // 通常版の場所のログに、専用のログが無い Store 版が書く場合も確かめる。
        for (log, launched) in [(REGULAR, REGULAR), (STORE, STORE), (REGULAR, STORE)] {
            let mut s = Installs::running(&[]);
            s.write_without_time(log, "sh_room_join");
            set_mtime_secs(&s.path(log), 10);
            s.to(10);
            assert_eq!(s.slack.reason, bad);
            s.running.push((Some(exe_of(launched)), Some(11)));
            s.to(16);
            assert_eq!(s.slack.reason, bad, "log={log} launched={launched}");
            s.write(log, &[]);
            s.to(60);
            assert_eq!(s.slack.reason, bad, "log={log} launched={launched}");
        }

        // どの Slack か分からないプロセスが動いている間に切り替えた。
        let mut s = Installs::running(&[]);
        s.running.push((None, Some(-100)));
        s.write(STORE, &[]);
        set_mtime_secs(&s.path(STORE), 10);
        s.write_without_time(REGULAR, "sh_room_join");
        s.to(10);
        s.running.push((Some(STORE_EXE), Some(11)));
        s.to(60);
        assert_eq!(s.slack.reason, bad);
    }

    // [MTG-115]
    /// 参加の行でログでの判定に戻った後は、前に読んだ時刻の無い行を、次の切り替えの判定に使わない。
    #[test]
    fn a_recovered_row_without_time_does_not_keep_a_later_switch() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[store]);
            s.write(store, &[]);
            s.to(10);
            s.write_without_time(store, "sh_room_join");
            s.to(20);
            s.join(store, false);
            s.to(30);
            s.leave(store);
            s.to(32);
            assert_eq!(s.slack.mode, SlackMode::Log, "store={store}");
            s.exit(store);
            // Slack が動いていない間に、もう一方の古いログで切り替える。
            set_mtime_secs(&s.path(store), 10);
            s.write_without_time(!store, "sh_room_join");
            set_mtime_secs(&s.path(!store), 20);
            s.to(70);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
            s.running.push((Some(exe_of(store)), Some(71)));
            s.to(80);
            assert_eq!(s.slack.mode, SlackMode::Log, "store={store}");
        }
    }

    // [MTG-217]
    /// 別々のログを使うとき、ほかの人の退出の後に Kiroscribe を再起動しても、次の参加の行で検出する。
    #[test]
    fn a_join_after_a_leave_is_used_when_both_installs_have_logs() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(store, &[]);
            s.write(!store, &[("huddleState NOT_STARTED,", -50)]);
            s.to(10);
            s.join(store, false);
            s.to(20);
            s.write(store, &[("sh_room_leave,", 20)]);
            s.to(50);
            s.restart_app();
            s.to(60);
            s.write(store, &[("sh_room_join,", 60)]);
            s.to(200);
            s.leave(store);
            s.to(260);
            assert_eq!(s.events, [(66, true), (220, false)], "store={store}");
        }
    }

    // [MTG-262][MTG-255][MTG-224]
    /// 2 種類の Slack が動いていても、再起動より前の `STARTED` は、その後の参加と退出の行を隠さない。
    #[test]
    fn an_old_started_row_does_not_hide_new_rows_while_both_installs_run() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[store]);
            s.running.push((Some(exe_of(!store)), Some(-1_000)));
            s.capture = true;
            s.write(!store, &[]);
            s.write(
                store,
                &[("huddleState STARTED,", -500), ("sh_room_join,", -499)],
            );
            s.to(50);
            s.mic = true;
            s.write(store, &[("sh_room_join,", 50)]);
            s.to(150);
            s.write(store, &[("sh_room_leave,", 150)]);
            s.to(200);
            s.mic = false;
            s.to(250);
            s.mic = true;
            s.to(260);
            s.mic = false;
            s.to(300);
            assert_eq!(s.events, [(56, true), (220, false)], "store={store}");
        }
    }

    // [MTG-120]
    /// 共有の行による参加があっても、マイクでの判定からは、次の参加の行でログでの判定に戻る。
    #[test]
    fn a_join_returns_to_log_while_both_installs_run() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(!store, &[]);
            s.write(
                store,
                &[("huddleState STARTED,", -50), ("sh_room_join,", -49)],
            );
            s.to(10);
            s.write_without_time(store, "sh_room_join");
            s.to(20);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
            s.write(store, &[("sh_room_join,", 20)]);
            s.to(22);
            assert_eq!(s.slack.mode, SlackMode::Log, "store={store}");
        }
    }

    // [MTG-098][MTG-102][MTG-111]
    /// ログが見つからなくなった後に Store 版が起動し直しても、20 秒以内に行を書けば、ハドルの外のマイクでは始めない。
    #[test]
    fn a_store_relaunched_after_losing_its_log_is_given_time_to_write() {
        // 使っていない MSIX 版のログの有無と、Slack の終了がログの消失を確かめる前か後かを確かめる。
        for stale in [false, true] {
            for exit_at in [20, 54] {
                let mut s = Installs::running(&[STORE]);
                if stale {
                    let packages = s.root.path().join("local").join("Packages");
                    let msix =
                        package_log(&packages.join("com.tinyspeck.slackdesktop_fedc765432109"));
                    fs::create_dir_all(msix.parent().unwrap()).unwrap();
                    fs::write(&msix, "info: ready\n").unwrap();
                    set_mtime_secs(&msix, 5);
                }
                s.write(REGULAR, &[]);
                s.to(10);
                let path = s.path(REGULAR);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(exit_at);
                s.exit(STORE);
                s.to(60);
                fs::rename(path.with_extension("kept"), &path).unwrap();
                set_mtime_secs(&path, 10);
                s.to(90);
                let case = format!("stale={stale} exit_at={exit_at}");
                if exit_at == 54 {
                    // 使っていないログがあっても、Slack の終了でログでの判定に戻さない。
                    assert_eq!(
                        s.slack.reason,
                        Some(SlackFallbackReason::NotFound),
                        "{case}"
                    );
                }
                s.running.push((Some(STORE_EXE), Some(91)));
                s.mic = true;
                s.to(100);
                s.write(REGULAR, &[]);
                s.to(114);
                s.mic = false;
                s.to(160);
                assert_eq!(s.events, [], "{case}");
                assert_eq!(s.slack.mode, SlackMode::Log, "{case}");
            }
        }
    }

    // [MTG-112]
    /// Slack が動いていないときは、動いていた Slack が書いたログを、ログでの判定に戻す根拠にする。
    #[test]
    fn a_log_written_by_a_stopped_slack_returns_to_log_while_no_slack_runs() {
        let mut s = Installs::running(&[REGULAR]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
        s.to(10);
        s.exit(REGULAR);
        s.running.push((Some(STORE_EXE), Some(11)));
        s.to(40);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
        s.exit(STORE);
        s.to(42);
        assert_eq!(s.slack.mode, SlackMode::Log);
    }

    // [MTG-098]
    /// 使っていない Store 版のログに行が増えても、ログがまだ無い通常版の起動の直後に、マイクでの判定へ切り替える。
    #[test]
    fn a_row_added_to_an_unused_log_does_not_delay_the_mic_judgement() {
        for stale in [false, true] {
            // Slack が動いていない間に行が増える。
            let mut s = Installs::running(&[]);
            s.capture = true;
            if stale {
                s.write(STORE, &[]);
                set_mtime_secs(&s.path(STORE), 10);
            }
            s.to(10);
            if stale {
                s.write(STORE, &[]);
            }
            s.to(20);
            s.running.push((Some(REGULAR_EXE), Some(20)));
            s.mic = true;
            s.to(38);
            s.mic = false;
            s.to(80);
            assert_eq!(s.events, [(26, true), (58, false)], "stale={stale}");

            // 通常版が動いている間に行が増え、通常版のログが消えてから起動し直す。
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[]);
            if stale {
                s.write(STORE, &[]);
                set_mtime_secs(&s.path(STORE), 10);
            }
            s.to(10);
            if stale {
                s.write(STORE, &[]);
            }
            s.to(20);
            s.exit(REGULAR);
            fs::remove_file(s.path(REGULAR)).unwrap();
            s.to(46);
            s.running.push((Some(REGULAR_EXE), Some(46)));
            s.mic = true;
            s.to(64);
            s.mic = false;
            s.to(100);
            assert_eq!(s.events, [(52, true), (84, false)], "stale={stale}");

            // 起動した直後の 1 回だけ、通常版のほかに、どの Slack か分からないプロセスが見える。
            let mut s = Installs::running(&[]);
            s.capture = true;
            if stale {
                s.write(STORE, &[]);
                set_mtime_secs(&s.path(STORE), 10);
            }
            s.to(18);
            s.running = vec![(Some(REGULAR_EXE), Some(19)), (None, None)];
            s.to(20);
            s.running.pop();
            s.mic = true;
            s.to(38);
            s.mic = false;
            s.to(80);
            assert_eq!(s.events, [(26, true), (58, false)], "stale={stale}");
        }
    }

    // [MTG-113][MTG-120][MTG-122]
    /// 専用のログが無い Store 版の再起動まで行が増えなくても、次の参加の行まで、マイクでの判定を保つ。
    #[test]
    fn a_relaunched_store_keeps_the_mic_judgement_without_rows_before_the_exit() {
        // 専用のログのフォルダだけが残っている場合も確かめる。
        for leftover in [false, true] {
            // マイクの使用が続いて切り替えた後に、起動し直す。
            let mut s = Installs::running(&[]);
            s.running.push((None, None));
            s.write(REGULAR, &[]);
            set_mtime_secs(&s.path(REGULAR), 10);
            if leftover {
                fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            }
            s.to(10);
            s.mic = true;
            s.to(100);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
            s.mic = false;
            s.running.clear();
            s.to(130);
            s.running.push((Some(STORE_EXE), Some(130)));
            s.to(134);
            s.write(REGULAR, &[]);
            s.to(140);
            s.mic = true;
            s.to(200);
            s.mic = false;
            s.to(240);
            assert_eq!(
                s.events,
                [(76, true), (120, false), (146, true), (220, false)],
                "leftover={leftover}"
            );

            // 起動時刻を読めずに切り替えた後に、起動し直す。
            let mut s = Installs::running(&[]);
            s.running.push((None, None));
            s.to(10);
            s.write(REGULAR, &[]);
            set_mtime_secs(&s.path(REGULAR), 10);
            if leftover {
                fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            }
            s.to(70);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::StartUnavailable));
            s.running.clear();
            s.to(100);
            s.running.push((Some(STORE_EXE), Some(100)));
            s.to(104);
            s.write(REGULAR, &[]);
            s.to(130);
            s.mic = true;
            s.to(180);
            s.mic = false;
            s.to(220);
            assert_eq!(s.events, [(136, true), (200, false)], "leftover={leftover}");
        }
    }

    // [MTG-115][MTG-116]
    /// マイクでの判定中に、Slack が動いていない間の時刻の無い行を読んでも、Slack の起動でログでの判定に戻さない。
    #[test]
    fn a_row_without_time_read_while_stopped_does_not_cancel_the_mic_judgement() {
        // 動いている Slack の時刻の無い行で切り替え、終了の直前の行も時刻が無い。
        let bad = Some(SlackFallbackReason::BadTimestamp);
        let mut s = Installs::running(&[REGULAR]);
        s.write(STORE, &[]);
        set_mtime_secs(&s.path(STORE), 10);
        s.write(REGULAR, &[]);
        s.to(10);
        s.write_without_time(REGULAR, "sh_room_join");
        s.to(20);
        assert_eq!(s.slack.reason, bad);
        s.exit(REGULAR);
        s.write_without_time(REGULAR, "sh_room_leave");
        s.to(24);
        s.running.push((Some(STORE_EXE), Some(24)));
        s.to(30);
        s.running.push((Some(REGULAR_EXE), Some(30)));
        s.to(40);
        assert_eq!(s.slack.reason, bad);

        // マイクの使用が続いて切り替え、終了した後に、使っていないログの時刻の無い行を読む。
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.to(10);
        s.mic = true;
        s.to(80);
        s.mic = false;
        s.exit(REGULAR);
        s.write_without_time(STORE, "sh_room_join");
        s.to(130);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
        s.running.push((Some(REGULAR_EXE), Some(130)));
        s.to(140);
        s.mic = true;
        s.to(190);
        s.mic = false;
        s.to(220);
        assert_eq!(
            s.events,
            [(76, true), (100, false), (146, true), (210, false)]
        );

        // 動いていない間の行による切り替えを取り消したら、動いていなかったことも残さない。
        let mut s = Installs::running(&[]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.write_without_time(STORE, "sh_room_join");
        s.to(10);
        assert_eq!(s.slack.reason, bad);
        assert!(s.slack.switched_while_stopped);
        s.running.push((Some(REGULAR_EXE), Some(11)));
        s.to(12);
        assert_eq!(s.slack.mode, SlackMode::Log);
        assert!(!s.slack.switched_while_stopped);
    }

    // [MTG-267]
    /// 参加とログの分割が同じ回の読み取りに入っても、分割の後のほかの人の退出の行で、聞くだけの参加を終わらせない。
    #[test]
    fn a_join_and_a_split_in_the_same_read_keep_the_huddle() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(0);
        s.write(STORE, &[]);
        s.write(
            REGULAR,
            &[
                ("huddleState STARTED,", 1),
                ("sh_room_join,", 1),
                ("sh_room_leave,", 2),
            ],
        );
        s.to(100);
        s.leave(STORE);
        s.to(140);
        assert_eq!(s.events, [(6, true), (120, false)]);
    }

    // [MTG-262]
    /// 分割の後に起動し直した通常版の参加の行は、起動より前の参加の行が残っていても使う。
    #[test]
    fn a_join_of_a_relaunched_install_is_used_after_the_split() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.write(REGULAR, &[("huddleState STARTED,", 2)]);
        s.to(4);
        s.write(STORE, &[]);
        s.to(6);
        s.write(REGULAR, &[("sh_room_join,", 6)]);
        s.to(50);
        s.exit(REGULAR);
        s.running.push((Some(REGULAR_EXE), Some(50)));
        s.to(90);
        s.write(REGULAR, &[("sh_room_join,", 90)]);
        s.to(92);
        let log = s.slack.logs.iter().find(|log| log.path == s.path(REGULAR));
        let join_at = log.unwrap().join_at_ms;
        assert_eq!(join_at, Some(s.base_ms + 90_000));
    }

    // [MTG-214]
    /// 起動より後の参加の行があれば、ログの分割の前に会議を開始する。
    /// 起動と同じ時刻か前の参加の行では開始せず、分割の後の参加の行で開始する。
    #[test]
    fn a_join_after_the_split_is_used_when_the_first_join_is_not_after_the_launch() {
        for (launch, started) in [(3, 8), (4, 26), (5, 26)] {
            let mut s = Installs::running(&[]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.running = [REGULAR_EXE, STORE_EXE]
                .map(|exe| (Some(exe), Some(launch)))
                .to_vec();
            s.write(
                REGULAR,
                &[("sh_room_join,", 4), ("huddleState STARTED,", 6)],
            );
            s.to(12);
            s.write(STORE, &[]);
            s.to(20);
            s.write(REGULAR, &[("sh_room_join,", 20)]);
            s.to(60);
            assert_eq!(s.events, [(started, true)], "launch={launch}");
        }
    }

    // [MTG-217]
    /// ほかの人の退出の後に Kiroscribe を再起動し、マイクを使って参加しても、次の参加の行を使う。
    #[test]
    fn a_join_after_a_leave_is_used_while_the_mic_is_on() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(store, &[]);
            s.write(!store, &[("huddleState NOT_STARTED,", -50)]);
            s.to(10);
            s.join(store, false);
            s.to(20);
            s.write(store, &[("sh_room_leave,", 20)]);
            s.to(50);
            s.restart_app();
            s.to(60);
            s.mic = true;
            s.write(store, &[("sh_room_join,", 60)]);
            s.to(80);
            s.mic = false;
            s.to(200);
            s.leave(store);
            s.to(260);
            assert_eq!(s.events, [(66, true), (220, false)], "store={store}");
        }
    }

    // [MTG-259]
    /// もう一方のログの行で共有の参加が終わった後に通常版を起動し直しても、参加の行だけで次の参加を検出する。
    #[test]
    fn a_join_without_a_state_row_is_used_after_a_shared_huddle_ends() {
        let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 12, false);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(200);
        s.leave(STORE);
        s.to(250);
        s.exit(REGULAR);
        s.running.push((Some(REGULAR_EXE), Some(250)));
        s.to(300);
        s.mic = true;
        s.write(REGULAR, &[("sh_room_join,", 300)]);
        s.to(420);
        s.leave(REGULAR);
        s.to(460);
        assert_eq!(
            s.events,
            [(8, true), (220, false), (306, true), (440, false)]
        );
    }

    // [MTG-257]
    /// 分割の後の参加の行があっても、もう一方のログの行で終わった共有の参加は、Slack の終了の後も参加中に戻らない。
    #[test]
    fn a_shared_huddle_joined_after_the_split_stays_finished() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.write(REGULAR, &[("huddleState STARTED,", 2)]);
        s.to(4);
        s.rotate(REGULAR, REGULAR);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.exit(REGULAR);
        s.running.push((Some(REGULAR_EXE), Some(4)));
        s.to(6);
        s.write(REGULAR, &[("sh_room_join,", 6)]);
        s.to(200);
        s.leave(STORE);
        s.to(210);
        let joined = |line: &SlackKept| line.kind == SlackLineKind::Join;
        for log in &s.slack.logs {
            assert!(log.join_at_ms.is_none() && !log.room.as_ref().is_some_and(joined));
        }
        s.exit(STORE);
        s.to(300);
        s.mic = true;
        s.to(310);
        s.mic = false;
        s.to(360);
        assert_eq!(s.events, [(12, true), (220, false)]);
    }

    // [MTG-259]
    /// 専用のログを見つける前に共有の参加が終わっても、起動し直した通常版は、参加の行だけで次の参加をすぐに検出する。
    #[test]
    fn a_join_without_a_state_row_is_used_after_a_huddle_ends_before_the_split_is_found() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, true);
        s.to(10);
        s.mic = false;
        // 専用のログは、12 秒の読み取りで見つかる。
        let ended = [("huddleState NOT_STARTED,", 11), ("sh_room_leave,", 11)];
        s.write(STORE, &ended);
        s.to(50);
        s.exit(REGULAR);
        s.running.push((Some(REGULAR_EXE), Some(50)));
        s.to(100);
        s.mic = true;
        s.write(REGULAR, &[("sh_room_join,", 100)]);
        s.to(220);
        s.leave(REGULAR);
        s.to(260);
        assert_eq!(
            s.events,
            [(8, true), (30, false), (106, true), (240, false)]
        );
    }

    // [MTG-267]
    /// 分かれた後に通常版で共有の参加を終えて起動し直すと、ハドルの外の短い録音では始まらない。
    #[test]
    fn a_recording_after_a_shared_huddle_ends_in_the_regular_log_does_not_start() {
        let (leave, state) = (("sh_room_leave,", 100), ("huddleState NOT_STARTED,", 101));
        for (rows, gap, ended) in [
            ([leave, state], 0, 120),
            ([leave, state], 4, 124),
            ([state, leave], 0, 120),
        ] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, true);
            s.to(4);
            s.write(STORE, &[]);
            s.to(100);
            s.mic = false;
            s.write(REGULAR, &rows[..1]);
            s.to(100 + gap);
            s.write(REGULAR, &rows[1..]);
            s.to(150);
            s.exit(REGULAR);
            s.running.push((Some(REGULAR_EXE), Some(150)));
            s.to(200);
            s.mic = true;
            s.to(210);
            s.mic = false;
            s.to(260);
            assert_eq!(s.events, [(8, true), (ended, false)], "{rows:?} gap={gap}");
        }
    }

    // [MTG-267]
    /// 参加していない通常版が状態の行を書いて終了しても、Store 版の共有の参加は途切れない。
    #[test]
    fn a_state_row_of_the_other_slack_before_it_exits_does_not_interrupt_the_shared_huddle() {
        let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 12, false);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(40);
        let rows = [
            ("sh_room_leave,", 40),
            ("sh_room_join,", 41),
            ("huddleState NOT_STARTED,", 42),
        ];
        s.write(REGULAR, &rows);
        s.to(50);
        s.exit(REGULAR);
        s.to(200);
        s.leave(STORE);
        s.to(260);
        assert_eq!(s.events, [(8, true), (220, false)]);
    }

    // [MTG-267]
    /// 分かれた後にほかの人の退出の行が出ても、起動時刻を 1 回読めないだけでは、聞くだけの参加は途切れない。
    #[test]
    fn unreadable_starts_after_a_peer_leave_do_not_interrupt_the_huddle_after_split() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(12);
        s.write(STORE, &[]);
        s.to(20);
        s.write(REGULAR, &[("sh_room_leave,", 20)]);
        s.to(30);
        let unreadable = vec![(Some(REGULAR_EXE), None), (Some(STORE_EXE), None)];
        let readable = std::mem::replace(&mut s.running, unreadable);
        s.to(32);
        s.running = readable;
        s.to(80);
        s.leave(STORE);
        s.to(120);
        assert_eq!(s.events, [(8, true), (100, false)]);
    }

    // [MTG-243]
    /// 2 つの Slack の起動時刻を一時的に読めない間に、ほかの人の退出の行が出ても、聞くだけの参加は途切れない。
    #[test]
    fn a_peer_leave_while_the_starts_are_unreadable_does_not_interrupt_the_huddle_after_split() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(12);
        s.write(STORE, &[]);
        s.to(20);
        let readable =
            std::mem::replace(&mut s.running, vec![(None, None), (Some(STORE_EXE), None)]);
        s.write(REGULAR, &[("sh_room_leave,", 22)]);
        s.to(24);
        s.running = readable;
        s.to(80);
        s.leave(STORE);
        s.to(120);
        assert_eq!(s.events, [(8, true), (100, false)]);
    }
    // [MTG-267]
    /// 分かれた後のほかの人の退出の行の後に `STARTED` の行が出ても、共有の参加は途切れない。
    #[test]
    fn a_started_row_after_a_peer_leave_does_not_interrupt_the_shared_huddle() {
        for (gap, mic) in [(0, false), (60, false), (0, true)] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, mic);
            s.to(12);
            s.write(STORE, &[]);
            s.to(30);
            s.write(REGULAR, &[("sh_room_leave,", 30)]);
            s.to(30 + gap);
            s.write(REGULAR, &[("huddleState STARTED,", 30 + gap)]);
            if mic {
                s.to(40);
                s.mic = false;
                s.to(70);
                s.mic = true;
            }
            s.to(160);
            s.leave(REGULAR);
            s.to(200);
            assert_eq!(s.events, [(8, true), (180, false)], "gap={gap} mic={mic}");
        }
    }

    /// 4 秒からマイクを使い、64 秒にマイクでの判定へ切り替わる。`at` 秒の参加の行を `read` 秒に読む。
    /// 120 秒にマイクを切り、次に調べた後の判定の方法を返す。
    fn mode_after_the_mic_stops(s: &mut Installs, at: i64, read: i64) -> SlackMode {
        s.capture = true;
        s.write(REGULAR, &[("huddleState NOT_STARTED,", -10)]);
        s.to(2);
        s.mic = true;
        s.to(62);
        s.now = read - 2;
        s.write(REGULAR, &[("sh_room_join,", at)]);
        s.to(120);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
        s.mic = false;
        s.to(122);
        s.slack.mode
    }

    // [MTG-120][MTG-124]
    /// 起動時刻を確認できない参加の行は、マイクの使用が終わっても、ログでの判定に戻す根拠にしない。
    #[test]
    fn a_join_with_an_unreadable_start_does_not_end_the_mic_judgement() {
        for (exe, at, read) in [
            (Some(REGULAR_EXE), 64, 64),
            (None, 64, 64),
            (Some(REGULAR_EXE), 65, 66),
        ] {
            let mut s = Installs::running(&[]);
            s.running = vec![(exe, None)];
            let mode = mode_after_the_mic_stops(&mut s, at, read);
            assert_eq!(mode, SlackMode::Microphone, "{exe:?} {at} {read}");
            s.mic = true;
            s.to(200);
            s.mic = false;
            s.to(240);
            let started = read + 4;
            assert_eq!(s.events, [(started, true), (220, false)], "{exe:?} {at}");
        }
    }

    // [MTG-124]
    /// 使っていない Slack のログの参加の行は、マイクの使用が終わっても、ログでの判定に戻す根拠にしない。
    #[test]
    fn a_join_in_an_unused_log_does_not_end_the_mic_judgement() {
        let mut s = Installs::running(&[]);
        s.running = vec![(Some(STORE_EXE), None)];
        s.write(REGULAR, &[("sh_room_join,", 500)]);
        let old = SystemTime::now() - Duration::from_secs(1_000);
        let file = OpenOptions::new().append(true).open(s.path(REGULAR));
        file.unwrap().set_modified(old).unwrap();
        s.write(STORE, &[("huddleState NOT_STARTED,", -10)]);
        s.to(2);
        s.mic = true;
        s.to(80);
        s.mic = false;
        s.to(82);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
    }

    // [MTG-124]
    /// 参加の行を書いた Slack が別の Slack に替わったら、その行をログでの判定に戻す根拠にしない。
    #[test]
    fn a_join_written_by_an_exited_slack_does_not_end_the_mic_judgement() {
        let mut s = Installs::running(&[REGULAR]);
        assert_eq!(
            mode_after_the_mic_stops(&mut s, 64, 64),
            SlackMode::Log,
            "書いた Slack が動いている"
        );
        let mut s = Installs::running(&[REGULAR]);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", -10)]);
        s.to(2);
        s.mic = true;
        s.to(64);
        s.write(REGULAR, &[("sh_room_join,", 64)]);
        let written = SystemTime::UNIX_EPOCH + Duration::from_millis((s.base_ms + 64_000) as u64);
        let file = OpenOptions::new().append(true).open(s.path(REGULAR));
        file.unwrap().set_modified(written).unwrap();
        s.to(68);
        s.running = vec![(Some(STORE_EXE), Some(69))];
        s.mic = false;
        s.to(70);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
    }

    // [MTG-124]
    /// マイクでの判定へ切り替わった時刻から後の参加の行だけを、ログでの判定に戻す根拠にする。
    #[test]
    fn only_a_join_after_the_switch_ends_the_mic_judgement() {
        for (at, expected) in [
            (40, SlackMode::Microphone),
            (63, SlackMode::Microphone),
            (64, SlackMode::Log),
            (66, SlackMode::Log),
        ] {
            let mut s = Installs::running(&[REGULAR]);
            let mode = mode_after_the_mic_stops(&mut s, at, at.max(64));
            assert_eq!(mode, expected, "{at}");
        }
    }

    // [MTG-221][MTG-227][MTG-143][MTG-144][MTG-145]
    /// 録音セッションの一覧を読み切れない回があっても、60 秒の間は、ほかの人の退出の後も途切れない。
    /// 60 秒を過ぎるか、Slack が終了すると、参加中をやめる。記録の再生でも、同じ結果になる。
    #[test]
    fn an_unread_capture_list_does_not_interrupt_the_huddle_after_a_peer_leave() {
        for opened in [false, true] {
            for (leave, unread, until, ended) in [
                (50, 60, 62, 170),
                (54, 50, 52, 170),
                (52, 50, 54, 170),
                (50, 60, 110, 170),
                (50, 60, 150, 140),
            ] {
                let mut s = Installs::running(&[REGULAR]);
                s.capture = true;
                s.write(REGULAR, &[("sh_room_join,", 0)]);
                s.to(4);
                s.mic = true;
                for at in (6..=150).step_by(2) {
                    s.unread_capture = (unread < at && at <= until).then_some(opened);
                    if at == leave + 2 {
                        s.write(REGULAR, &[("sh_room_leave,", leave)]);
                    }
                    s.to(at);
                }
                s.unread_capture = None;
                s.mic = false;
                s.to(200);
                let expected = [(10, true), (ended, false)];
                assert_eq!(s.events, expected, "{opened} {leave} {unread}..{until}");
                assert_eq!(s.replayed(), [true, false], "{opened} {leave} {unread}");
            }
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[("sh_room_join,", 0)]);
            s.to(4);
            s.mic = true;
            s.to(50);
            s.write(REGULAR, &[("sh_room_leave,", 50)]);
            s.to(60);
            s.unread_capture = Some(opened);
            s.to(70);
            s.running.clear();
            s.mic = false;
            s.to(100);
            assert_eq!(s.events, [(10, true), (90, false)], "exit {opened}");
        }
    }

    // [MTG-052][MTG-125][MTG-126]
    /// ログが見つからない間にマイクでの判定へ移ったハドルが終わったら、ログでの判定に戻り、
    /// ハドルの外の短い録音では始まらない。マイクを使っている間は、ログが見つかっても途切れない。
    #[test]
    fn a_huddle_that_lost_its_log_does_not_leave_the_mic_judgement() {
        for exit in [false, true] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, true);
            s.to(50);
            let path = s.path(REGULAR);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(80);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
            // 見つからない間に 2 回切り替わり、参加と状態の行が残らない。
            s.write(REGULAR, &[]);
            s.to(150);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
            if exit {
                s.running.clear();
                s.mic = false;
            } else {
                s.leave(REGULAR);
            }
            s.to(200);
            assert_eq!(s.slack.mode, SlackMode::Log);
            s.running = vec![(Some(REGULAR_EXE), Some(200))];
            s.to(250);
            s.mic = true;
            s.to(270);
            s.mic = false;
            s.to(320);
            assert_eq!(s.events, [(8, true), (170, false)], "exit={exit}");
        }
    }

    // [MTG-125][MTG-126][MTG-127][MTG-007]
    /// ログが見つからない間に始まった会議は、ログが見つかっても途切れず、マイクの使用が終わると終わる。
    /// 会議の開始が確定する前にログが見つかったら、ログで判定し、短い録音では始まらない。
    #[test]
    fn a_mic_meeting_started_without_a_log_continues_after_the_log_is_found() {
        for (mic_at, seconds, expected) in [
            (44, 66, vec![(48, true), (128, false)]),
            (38, 78, vec![(42, true), (134, false)]),
            (44, 30, vec![(48, true), (92, false)]),
            (58, 30, vec![]),
        ] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.to(0);
            s.write(REGULAR, &[("huddleState NOT_STARTED,", 1)]);
            s.to(mic_at - 2);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
            s.mic = true;
            s.to(mic_at - 2 + seconds);
            s.mic = false;
            s.to(mic_at + seconds);
            assert_eq!(s.slack.mode, SlackMode::Log, "{mic_at} {seconds}");
            s.to(200);
            s.mic = true;
            s.to(210);
            s.mic = false;
            s.to(260);
            let expected: Vec<(i64, bool)> = expected;
            assert_eq!(s.events, expected, "{mic_at} {seconds}");
        }
    }

    // [MTG-126]
    /// ログが見つからない間に始まった会議は、再び読めたログで自分が参加中なら、ログでの判定に戻り、退出の行で終わる。
    #[test]
    fn a_mic_meeting_started_without_a_log_ends_on_the_leave_row_of_its_own_huddle() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.to(30);
        s.join(REGULAR, true);
        s.to(58);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
        s.to(60);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.to(80);
        s.leave(REGULAR);
        s.mic = true;
        s.to(90);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.mic = false;
        s.to(140);
        assert_eq!(s.events, [(36, true), (100, false)]);
    }

    // [MTG-124]
    /// マイクでの判定中に参加の行を読んでいれば、Slack の終了でマイクの使用が終わっても、ログでの判定に戻る。
    #[test]
    fn the_mic_meeting_returns_to_log_when_slack_exits_after_a_peer_join() {
        let mut s = mic_meeting_with_peers(&["sh_room_join,"]);
        s.running.clear();
        s.mic = false;
        s.to(302);
        assert_eq!(s.slack.mode, SlackMode::Log);
    }

    // [MTG-268]
    /// パスを読めないプロセスがあっても、起動時からある使っていない Store 版のログは、退出の行を使わない根拠にしない。
    #[test]
    fn an_unused_log_does_not_hide_a_leave_row_while_the_path_is_unreadable() {
        for unused in [false, true] {
            let mut s = Installs::running(&[]);
            s.running = vec![(None, Some(-100))];
            if unused {
                s.write(STORE, &[("huddleState NOT_STARTED,", -90)]);
            }
            let joined = [("huddleState STARTED,", -50), ("sh_room_join,", -49)];
            s.write(REGULAR, &joined);
            s.to(40);
            s.write(REGULAR, &[("sh_room_leave,", 40)]);
            s.to(100);
            assert_eq!(s.events, [(4, true), (60, false)], "unused={unused}");
        }
    }

    // [MTG-091]
    /// パスを読めないプロセスの動作中に使っていない古い Store 版のログは、Slack の終了後に、ログがある根拠にしない。
    #[test]
    fn an_old_log_unused_while_the_path_is_unreadable_is_not_evidence_after_slack_exits() {
        for unused in [false, true] {
            let mut s = Installs::running(&[]);
            s.running = vec![(None, Some(-100))];
            if unused {
                s.write(STORE, &[("huddleState NOT_STARTED,", -90)]);
                make_old(&s, STORE);
            }
            s.write(REGULAR, &[("huddleState NOT_STARTED,", -80)]);
            s.to(10);
            assert_eq!(regular_state(&s).used, Some(true), "unused={unused}");
            s.running.clear();
            let path = s.path(REGULAR);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(100);
            s.mic = true;
            s.to(120);
            s.mic = false;
            s.to(200);
            assert_eq!(s.events, [(106, true), (140, false)], "unused={unused}");
        }
    }

    // [MTG-259]
    /// 専用のログを見つける前に共有の参加が終わっても、起動し直した Store 版は、参加の行だけで次の参加をすぐに検出する。
    #[test]
    fn a_relaunched_store_joins_without_a_state_row_after_a_huddle_ends_before_the_split_is_found()
    {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, true);
        s.to(10);
        s.mic = false;
        let ended = [("huddleState NOT_STARTED,", 11), ("sh_room_leave,", 11)];
        s.write(STORE, &ended);
        s.to(50);
        s.exit(STORE);
        s.running.push((Some(STORE_EXE), Some(50)));
        s.to(100);
        s.mic = true;
        s.write(STORE, &[("sh_room_join,", 100)]);
        s.to(220);
        s.leave(STORE);
        s.to(260);
        assert_eq!(
            s.events,
            [(8, true), (30, false), (106, true), (240, false)]
        );
    }

    // [MTG-226][MTG-007]
    /// 会議の開始が確定した後に PC の時計が戻っても、ほかの人の退出の行では終わらない。
    #[test]
    fn a_clock_rollback_does_not_interrupt_the_huddle_after_a_peer_leave() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[("sh_room_join,", 0)]);
        s.to(98);
        s.mic = true;
        s.to(130);
        s.now = 68;
        s.to(70);
        s.write(REGULAR, &[("sh_room_leave,", 72)]);
        s.to(102);
        s.mic = false;
        s.to(140);
        assert_eq!(s.events, [(104, true), (122, false)]);
    }

    // [MTG-225][MTG-120][MTG-007]
    /// マイクでの判定で確定した会議は、ログでの判定に戻った直後の、ほかの人の退出の行では終わらない。
    #[test]
    fn a_mic_meeting_returned_to_log_is_not_interrupted_by_a_peer_leave() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.mic = true;
        s.to(98);
        s.write(REGULAR, &[("sh_room_join,", 99)]);
        s.to(100);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.write(REGULAR, &[("sh_room_leave,", 101)]);
        s.to(200);
        s.mic = false;
        s.to(240);
        assert_eq!(s.events, [(68, true), (220, false)]);
    }

    // [MTG-224][MTG-007]
    /// 会議の開始が確定した次の回から、退出の行で途切れない。次のハドルでは、確定するまで数え直す。
    #[test]
    fn a_leave_row_is_kept_only_after_each_meeting_start_is_confirmed() {
        for (leave, expected) in [(112, vec![]), (114, vec![(114, true), (160, false)])] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[("sh_room_join,", 0)]);
            s.to(4);
            s.mic = true;
            s.to(50);
            s.mic = false;
            s.to(108);
            s.mic = true;
            s.to(leave);
            s.write(REGULAR, &[("sh_room_leave,", leave)]);
            s.to(140);
            s.mic = false;
            s.to(200);
            let mut events = vec![(10, true), (70, false)];
            events.extend(expected);
            assert_eq!(s.events, events, "leave={leave}");
        }
    }

    // [MTG-218]
    /// ほかの人の退出の後に参加の行が出たら、保留した退出の行は使わない。
    #[test]
    fn a_join_after_a_kept_leave_row_replaces_it() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[("sh_room_join,", 0)]);
        s.to(4);
        s.mic = true;
        s.to(50);
        s.write(REGULAR, &[("sh_room_leave,", 50)]);
        s.to(60);
        s.write(REGULAR, &[("sh_room_join,", 60)]);
        s.to(100);
        s.mic = false;
        s.to(110);
        s.mic = true;
        s.to(150);
        s.mic = false;
        s.to(200);
        assert_eq!(s.events, [(10, true), (170, false)]);
    }

    /// 共有のログに聞くだけで参加し、12 秒に分かれる。20〜24 秒に `running` のとおりに読めず、
    /// その間にほかの人の退出の行が出る。80 秒に Store 版で退出する。
    fn peer_leave_while_unreadable(
        running: &[(Option<&'static str>, Option<i64>)],
        seconds: i64,
    ) -> Installs {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(12);
        s.write(STORE, &[]);
        s.to(20);
        let readable = std::mem::replace(&mut s.running, running.to_vec());
        s.write(REGULAR, &[("sh_room_leave,", 22)]);
        s.to(20 + seconds);
        s.running = readable;
        s.to(80);
        s
    }

    // [MTG-243][MTG-268]
    /// プロセスの情報を一部だけ読めない間に、ほかの人の退出の行が出ても、聞くだけの参加は途切れない。
    #[test]
    fn a_peer_leave_while_some_processes_are_unreadable_does_not_interrupt_the_huddle_after_split()
    {
        let (regular, store) = ((Some(REGULAR_EXE), None), (Some(STORE_EXE), None));
        let unknown = (None, None);
        for (running, seconds) in [
            ([unknown, regular], 2),
            ([regular, unknown], 2),
            ([regular, store], 2),
            ([unknown, unknown], 6),
            ([(Some(REGULAR_EXE), Some(-100)), unknown], 6),
        ] {
            let mut s = peer_leave_while_unreadable(&running, seconds);
            s.leave(STORE);
            s.to(120);
            let expected = [(8, true), (100, false)];
            assert_eq!(s.events, expected, "{running:?} {seconds}");
        }
    }

    // [MTG-243]
    /// 起動時刻を読めない間が終了の猶予の近くまで続いても、その間のほかの人の退出の行では途切れない。
    #[test]
    fn a_peer_leave_during_a_long_unreadable_period_does_not_interrupt_the_huddle_after_split() {
        let mut s = peer_leave_while_unreadable(&[(None, None), (Some(STORE_EXE), None)], 18);
        s.leave(STORE);
        s.to(120);
        assert_eq!(s.events, [(8, true), (100, false)]);
    }

    // [MTG-243]
    /// 起動時刻を読めない間があっても、Slack が終了するか起動し直したら、直前の起動時刻は使わない。
    #[test]
    fn the_previous_start_is_not_used_after_slack_exits_or_relaunches() {
        for stores in [&[REGULAR][..], &[REGULAR, STORE]] {
            for relaunched in [None, Some(None), Some(Some(62))] {
                let mut s = Installs::running(stores);
                s.write(REGULAR, &[]);
                s.to(2);
                s.join(REGULAR, false);
                s.to(40);
                let exes: Vec<_> = s.running.iter().map(|(exe, _)| *exe).collect();
                s.running = exes.iter().map(|exe| (*exe, None)).collect();
                s.to(60);
                s.running.clear();
                s.to(62);
                if let Some(started) = relaunched {
                    s.running = exes.iter().map(|exe| (*exe, started)).collect();
                }
                s.to(120);
                let expected = [(8, true), (80, false)];
                assert_eq!(s.events, expected, "{} {relaunched:?}", stores.len());
            }
        }
    }

    // [MTG-243]
    /// 別々のログを使う間は、もう一方の Slack の起動時刻を読めなくても、終了した Slack の参加を続けない。
    #[test]
    fn an_unreadable_start_of_the_other_slack_does_not_keep_a_finished_huddle() {
        for store in [REGULAR, STORE] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.write(STORE, &[]);
            s.to(10);
            s.join(store, false);
            s.to(60);
            s.running = vec![(Some(exe_of(!store)), None)];
            s.to(120);
            assert_eq!(s.events, [(16, true), (80, false)], "store={store}");
        }
    }
    /// `store` のログの `name` のファイルに、`text` をそのまま足す。
    fn append(s: &Installs, store: bool, name: &str, text: &str) {
        use std::io::Write;

        let path = s.path(store).with_file_name(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = OpenOptions::new().create(true).append(true).open(path);
        file.unwrap().write_all(text.as_bytes()).unwrap();
    }

    /// `base` から `at_ms` ミリ秒後の時刻の行。改行は付けない。
    fn row_at(s: &Installs, at_ms: i64, row: &str) -> String {
        let at = Local.timestamp_millis_opt(s.base_ms + at_ms).unwrap();
        let at = at.format("%m/%d/%y, %H:%M:%S:%3f");
        format!("[{at}] info: [HUDDLES] {row}")
    }

    /// `store` のログの更新の時刻を、ほかのログより古くする。
    fn make_old(s: &Installs, store: bool) {
        let old = SystemTime::now() - Duration::from_secs(1_000);
        let file = OpenOptions::new().append(true).open(s.path(store));
        file.unwrap().set_modified(old).unwrap();
    }

    // [MTG-091][MTG-124]
    /// Slack の終了と同時にマイクの使用が終わっても、使っていないログの参加の行では、ログでの判定に戻さない。
    #[test]
    fn a_join_in_an_unused_log_does_not_end_the_mic_judgement_after_slack_exits() {
        for started in [None, Some(-100)] {
            for unused in [false, true] {
                let mut s = Installs::running(&[]);
                s.running = vec![(Some(STORE_EXE), started)];
                s.capture = true;
                if unused {
                    s.write(REGULAR, &[("sh_room_join,", 500)]);
                    make_old(&s, REGULAR);
                }
                s.write(STORE, &[("huddleState NOT_STARTED,", -10)]);
                s.to(2);
                s.mic = true;
                s.to(80);
                s.mic = false;
                s.running.clear();
                s.to(82);
                let reason = s.slack.reason;
                assert_eq!(reason, Some(SlackFallbackReason::MicWhileIdle), "{unused}");
                s.running = vec![(Some(STORE_EXE), started.map(|_| 100))];
                s.to(100);
                s.mic = true;
                s.to(120);
                s.mic = false;
                s.to(160);
                let expected = [(68, true), (100, false), (106, true), (140, false)];
                assert_eq!(s.events, expected, "{started:?} unused={unused}");
            }
        }
    }

    // [MTG-091][MTG-124]
    /// 使っていたログが一時的に見つからない間に Slack が終了しても、古いログの有無で判定は変わらない。
    #[test]
    fn a_join_in_the_used_log_ends_the_mic_judgement_after_slack_exits_while_it_is_missing() {
        for unused in [false, true] {
            let mut s = Installs::running(&[STORE]);
            s.capture = true;
            if unused {
                s.write(REGULAR, &[("huddleState NOT_STARTED,", -500)]);
                make_old(&s, REGULAR);
            }
            s.write(STORE, &[("huddleState NOT_STARTED,", -10)]);
            s.to(2);
            s.mic = true;
            s.to(70);
            s.write(STORE, &[("sh_room_join,", 70)]);
            s.to(80);
            s.mic = false;
            s.running.clear();
            s.lose(STORE, 4);
            assert_eq!(s.slack.mode, SlackMode::Log, "unused={unused}");
        }
    }

    // [MTG-124]
    /// 2 種類の Slack がどちらも終了していたら、更新の時刻が古いログの参加の行では、ログでの判定に戻さない。
    #[test]
    fn a_join_in_the_older_log_does_not_end_the_mic_judgement_after_both_slacks_exit() {
        for first in [REGULAR, STORE] {
            for known in [false, true] {
                let mut s = Installs::running(&[first]);
                s.capture = true;
                if known {
                    s.write(!first, &[("huddleState NOT_STARTED,", -500)]);
                    make_old(&s, !first);
                }
                s.write(first, &[("huddleState NOT_STARTED,", -10)]);
                s.to(2);
                s.mic = true;
                s.to(64);
                s.write(first, &[("sh_room_join,", 66)]);
                s.to(68);
                make_old(&s, first);
                s.running = vec![(Some(exe_of(!first)), Some(69))];
                s.write(!first, &[("huddleState NOT_STARTED,", 72)]);
                s.to(78);
                s.mic = false;
                s.running.clear();
                s.to(80);
                let reason = s.slack.reason;
                let expected = Some(SlackFallbackReason::MicWhileIdle);
                assert_eq!(reason, expected, "first={first} known={known}");
            }
        }
    }

    // [MTG-103][MTG-120]
    /// パスを読めず起動時刻だけを読める間は、更新の時刻が古いログの参加の行で、ログでの判定に戻さない。
    #[test]
    fn a_join_in_the_older_log_does_not_end_the_mic_judgement_while_the_path_is_unreadable() {
        for (store, expected) in [(REGULAR, SlackMode::Microphone), (STORE, SlackMode::Log)] {
            let mut s = Installs::running(&[]);
            s.running = vec![(None, Some(-100))];
            s.capture = true;
            s.write(REGULAR, &[("huddleState NOT_STARTED,", -500)]);
            make_old(&s, REGULAR);
            s.write(STORE, &[("huddleState NOT_STARTED,", -10)]);
            s.to(2);
            s.mic = true;
            s.to(80);
            s.mic = false;
            s.to(90);
            s.write(store, &[("sh_room_join,", 90)]);
            if store == REGULAR {
                make_old(&s, REGULAR);
            }
            s.to(94);
            assert_eq!(s.slack.mode, expected, "store={store}");
        }
    }

    // [MTG-091][MTG-112]
    /// ログの消失と Slack の終了が重なっても、使っていない古いログの有無で、開始と終了の時刻は変わらない。
    #[test]
    fn an_unused_log_does_not_keep_the_mic_judgement_after_the_used_log_is_gone() {
        for store in [REGULAR, STORE] {
            for (exit, back, helper) in [(2, 40, false), (10, 24, false), (10, 24, true)] {
                for unused in [false, true] {
                    let mut s = Installs::running(&[store]);
                    if helper {
                        s.running.push((None, None));
                    }
                    s.capture = true;
                    if unused {
                        s.write(!store, &[("huddleState NOT_STARTED,", -500)]);
                        make_old(&s, !store);
                    }
                    s.write(store, &[("huddleState NOT_STARTED,", -10)]);
                    s.to(2);
                    s.mic = true;
                    s.to(80);
                    s.mic = false;
                    s.to(110);
                    let path = s.path(store);
                    fs::rename(&path, path.with_extension("kept")).unwrap();
                    s.to(110 + exit);
                    s.running.clear();
                    s.to(110 + back);
                    assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
                    fs::rename(path.with_extension("kept"), &path).unwrap();
                    s.to(200);
                    s.running = vec![(Some(exe_of(store)), Some(200))];
                    s.to(204);
                    s.mic = true;
                    s.to(230);
                    s.mic = false;
                    s.to(300);
                    let expected = [(68, true), (100, false)];
                    assert_eq!(s.events, expected, "{store} {exit}-{back} unused={unused}");
                }
            }
        }
    }

    // [MTG-112]
    /// Kiroscribe を起動してから Slack が一度も動いていない間は、ログがあればログでの判定を保つ。
    #[test]
    fn logs_found_before_slack_runs_keep_the_log_judgement() {
        for logs in [&[REGULAR][..], &[STORE], &[REGULAR, STORE]] {
            for store in logs.iter().copied() {
                let mut s = Installs::running(&[]);
                for log in logs {
                    s.write(*log, &[("huddleState NOT_STARTED,", -500)]);
                }
                s.to(100);
                assert_eq!(s.slack.mode, SlackMode::Log, "{logs:?}");
                s.running = vec![(Some(exe_of(store)), Some(100))];
                s.write(store, &[]);
                s.to(110);
                s.join(store, false);
                s.to(160);
                s.leave(store);
                s.to(200);
                assert_eq!(s.events, [(116, true), (180, false)], "{logs:?} {store}");
            }
        }
    }

    // [MTG-243]
    /// 参加していない Slack の再起動の後に、参加した Slack の起動時刻を読めない回と、
    /// ほかの人の退出の行が重なっても、聞くだけの共有の参加は途切れない。
    #[test]
    fn a_peer_leave_after_the_other_slack_relaunches_does_not_interrupt_the_shared_huddle() {
        for store in [
            (Some(STORE_EXE), None),
            (None, None),
            (Some(STORE_EXE), Some(-100)),
        ] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, false);
            s.to(12);
            s.write(STORE, &[]);
            s.to(16);
            s.running[0].1 = Some(16);
            s.to(20);
            s.running[1] = store;
            s.write(REGULAR, &[("sh_room_leave,", 22)]);
            s.to(22);
            s.running[1] = (Some(STORE_EXE), Some(-100));
            s.to(80);
            s.leave(STORE);
            s.to(120);
            assert_eq!(s.events, [(8, true), (100, false)], "{store:?}");
        }
    }

    /// 専用のログの最初の行を、見つけた回に共有の期間の終わりとして読めない場合。
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum FirstRow {
        /// 比べるため、見つけた回に読める場合。
        Readable,
        /// 行の終わりの改行がまだ無い。
        Unfinished,
        /// ファイルを作った後で、まだ行が無い。
        Empty,
        /// 見つける前にログが回り、1 つ前のファイルに移った。
        Rotated,
        /// 前に探した時刻より前の時刻が付いている。
        BeforeSearch,
    }

    /// 共有の間にどちらかの Slack で参加し、分かれた直後に終わる。`restarts` の Slack を起動し直し、
    /// 次のハドルに状態の行なしで参加する。参加した秒と、会議の出来事を返す。
    fn next_huddle_after_split(case: FirstRow, restarts: bool) -> (i64, Vec<(i64, bool)>) {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, true);
        s.to(if case == FirstRow::BeforeSearch {
            60
        } else {
            10
        });
        s.mic = false;
        let at_ms = if case == FirstRow::BeforeSearch {
            59_500
        } else {
            11_000
        };
        let ended = row_at(&s, at_ms, "huddleState NOT_STARTED,");
        let left = row_at(&s, at_ms, "sh_room_leave,");
        match case {
            FirstRow::Readable | FirstRow::BeforeSearch => {
                append(&s, STORE, LOG_FILE_NAME, &format!("{ended}\n{left}\n"));
            }
            FirstRow::Unfinished | FirstRow::Empty => {
                let half = if case == FirstRow::Empty {
                    0
                } else {
                    ended.len()
                };
                append(&s, STORE, LOG_FILE_NAME, &ended[..half]);
                s.to(12);
                let rest = format!("{}\n{left}\n", &ended[half..]);
                append(&s, STORE, LOG_FILE_NAME, &rest);
            }
            FirstRow::Rotated => {
                append(&s, STORE, ROTATED_FILE_NAME, &format!("{ended}\n{left}\n"));
                let next = row_at(&s, at_ms + 500, "ready");
                append(&s, STORE, LOG_FILE_NAME, &format!("{next}\n"));
            }
        }
        let relaunch = s.now + 40;
        s.to(relaunch);
        s.running[usize::from(restarts)].1 = Some(relaunch);
        let joined = relaunch + 50;
        s.to(joined);
        s.mic = true;
        s.write(restarts, &[("sh_room_join,", joined)]);
        s.to(joined + 120);
        s.leave(restarts);
        s.to(joined + 160);
        (joined, s.events)
    }

    // [MTG-259]
    /// 分かれた直後に終わったハドルの後は、どちらの Slack を起動し直しても、次の参加をすぐに検出する。
    #[test]
    fn the_next_huddle_starts_without_delay_after_either_slack_relaunches() {
        for case in [
            FirstRow::Readable,
            FirstRow::Unfinished,
            FirstRow::Empty,
            FirstRow::Rotated,
            FirstRow::BeforeSearch,
        ] {
            for restarts in [REGULAR, STORE] {
                let (joined, events) = next_huddle_after_split(case, restarts);
                let expected = [(joined + 6, true), (joined + 140, false)];
                assert_eq!(events[2..], expected, "{case:?} restarts={restarts}");
            }
        }
    }

    // [MTG-245][MTG-249][MTG-309][MTG-310]
    /// 共有の参加が無くても、見つけた回に読んだ専用のログの最初の行は、共有の行としない。
    /// 見つけた回に最初の行の時刻を確かめられないときは、見つけた時刻より前の行を共有の行とする。
    /// このときに Store 版を起動し直すと、次の参加の検出は、マイクを 60 秒使った後になる。
    #[test]
    fn the_first_row_of_the_package_log_is_not_shared_without_a_shared_huddle() {
        for found_first in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(10);
            append(&s, STORE, LOG_FILE_NAME, "info: ready\n");
            if found_first {
                s.to(12);
            }
            let row = row_at(&s, 11_000, "huddleState NOT_STARTED,");
            append(&s, STORE, LOG_FILE_NAME, &format!("{row}\n"));
            s.to(50);
            s.running[1].1 = Some(50);
            s.to(100);
            s.mic = true;
            s.write(STORE, &[("sh_room_join,", 100)]);
            s.to(220);
            s.leave(STORE);
            s.to(260);
            let start = if found_first { 166 } else { 106 };
            let expected = [(start, true), (240, false)];
            assert_eq!(s.events, expected, "found_first={found_first}");
        }
    }

    // [MTG-245]
    /// 専用のログの 2 つ目以降の行の時刻が、時計の巻き戻りで前になっても、共有の期間を縮めない。
    #[test]
    fn a_clock_rollback_after_the_split_does_not_shorten_the_shared_period() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.running[0].1 = Some(3);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(12);
        s.write(STORE, &[("sh_room_join,", 12)]);
        s.to(20);
        s.now = -60;
        s.write(STORE, &[("sh_room_join,", -60)]);
        s.to(40);
        assert_eq!(s.events, [(8, true)]);
    }

    // [MTG-245]
    /// 専用のログの最初の行が後の時刻でも、共有の期間は、見つけた時刻までとする。
    #[test]
    fn a_future_first_row_does_not_extend_the_shared_period() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(12);
        let row = row_at(&s, 500_000, "ready");
        append(&s, STORE, LOG_FILE_NAME, &format!("{row}\n"));
        s.to(30);
        s.write(REGULAR, &[("sh_room_leave,", 30)]);
        s.to(100);
        s.leave(STORE);
        s.to(140);
        assert_eq!(s.events, [(8, true), (120, false)]);
    }
    // [MTG-091]
    /// 使っていない古いログに `STARTED` の行があっても、Kiroscribe の起動より前の、
    /// 動いている Slack の状態の行の扱いは変わらない。
    #[test]
    fn an_old_started_row_in_an_unused_log_does_not_change_the_state_after_kiroscribe_restarts() {
        for store in [REGULAR, STORE] {
            for started in [false, true] {
                for unused in [false, true] {
                    let mut s = Installs::running(&[store]);
                    if unused {
                        let rows = [("huddleState STARTED,", -300), ("sh_room_join,", -299)];
                        s.write(!store, &rows);
                        make_old(&s, !store);
                    }
                    s.write(store, &[("huddleState NOT_STARTED,", 10)]);
                    if started {
                        // 退出の行を書かずに終了した。
                        s.write(
                            store,
                            &[("huddleState STARTED,", 20), ("sh_room_join,", 21)],
                        );
                    }
                    s.running[0].1 = Some(60);
                    s.write(store, &[("sh_room_join,", 70)]);
                    s.now = 80;
                    s.capture = true;
                    s.to(130);
                    s.mic = true;
                    s.to(200);
                    s.mic = false;
                    s.to(240);
                    let expected = [(136, true), (220, false)];
                    assert_eq!(s.events, expected, "{store} {started} unused={unused}");
                }
            }
        }
    }
    // [MTG-261]
    /// 共有の参加を終えた行より後の `STARTED` の行は、Slack の再起動より前なら、未取得のままにする。
    #[test]
    fn a_started_row_after_the_end_of_a_shared_huddle_is_not_used_after_a_relaunch() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(60);
        // 前に探した時刻（60 秒）より前の時刻の行を、62 秒に見つける。Store 版は 61 秒に起動し直した。
        for (at_ms, row) in [
            (59_500, "huddleState NOT_STARTED,"),
            (59_800, "huddleState STARTED,"),
        ] {
            append(&s, STORE, LOG_FILE_NAME, &(row_at(&s, at_ms, row) + "\n"));
        }
        s.running[1].1 = Some(61);
        s.to(62);
        s.exit(REGULAR);
        s.to(100);
        s.write(STORE, &[("sh_room_join,", 100)]);
        s.to(140);
        assert_eq!(s.events, [(8, true), (80, false)]);
    }

    /// `store` のログの更新の時刻を、`base` から `at` 秒後にする。
    fn modify_at(s: &Installs, store: bool, at: i64) {
        let at_ms = u64::try_from(s.base_ms + at * 1_000).unwrap();
        let file = OpenOptions::new().append(true).open(s.path(store));
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(at_ms);
        file.unwrap().set_modified(at).unwrap();
    }

    // [MTG-091][MTG-112][MTG-124]
    /// Slack の終了後に見つけたログがあるときも、使っていないと確かめた古いログの参加の行では、
    /// ログでの判定に戻さない。
    #[test]
    fn a_join_in_an_unused_log_is_ignored_for_a_log_found_after_slack_exits() {
        for unused in [false, true] {
            let mut s = Installs::running(&[STORE]);
            s.capture = true;
            if unused {
                s.write(REGULAR, &[("sh_room_join,", 500)]);
                modify_at(&s, REGULAR, -500);
            }
            s.to(2);
            s.running.clear();
            s.to(58);
            s.write(STORE, &[("huddleState NOT_STARTED,", 58)]);
            s.to(60);
            assert_eq!(s.slack.mode, SlackMode::Log, "unused={unused}");
            s.mic = true;
            s.to(130);
            s.mic = false;
            s.to(132);
            let reason = s.slack.reason;
            assert_eq!(reason, Some(SlackFallbackReason::MicWhileIdle), "{unused}");
            s.running = vec![(Some(STORE_EXE), Some(150))];
            s.to(150);
            s.mic = true;
            s.to(170);
            s.mic = false;
            s.to(210);
            let expected = [(126, true), (150, false), (156, true), (190, false)];
            assert_eq!(s.events, expected, "unused={unused}");
        }
    }

    // [MTG-091]
    /// Slack が一度も動いていない間のログは、起動した Slack がこれから作るログを待つ根拠にしない。
    #[test]
    fn a_log_never_used_does_not_wait_for_the_log_of_a_launched_slack() {
        for old in [false, true] {
            let mut s = Installs::running(&[]);
            if old {
                s.write(REGULAR, &[("huddleState NOT_STARTED,", -500)]);
                modify_at(&s, REGULAR, -500);
            }
            s.to(10);
            s.running = vec![(Some(STORE_EXE), Some(11))];
            s.write(STORE, &[("huddleState NOT_STARTED,", 11)]);
            s.to(12);
            let reason = s.slack.reason;
            assert_eq!(reason, Some(SlackFallbackReason::NotFound), "old={old}");
            s.mic = true;
            s.to(24);
            s.mic = false;
            s.to(80);
            assert_eq!(s.events, [(18, true), (44, false)], "old={old}");
        }
    }

    // [MTG-245]
    /// 専用のログの最初の行がハドルの行でなくても、その後の、時刻が前の行で、共有の期間を縮めない。
    #[test]
    fn a_clock_rollback_after_a_plain_first_row_does_not_shorten_the_shared_period() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.running[0].1 = Some(3);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(12);
        let ready = row_at(&s, 12_000, "ready").replace("[HUDDLES] ", "");
        append(&s, STORE, LOG_FILE_NAME, &format!("{ready}\n"));
        s.to(20);
        s.now = -62;
        s.write(STORE, &[("sh_room_join,", -60)]);
        s.to(40);
        assert_eq!(s.events, [(8, true)]);
    }

    // [MTG-245]
    /// 専用のログが消えて戻った後に、消える前の時刻の行を読んでも、聞くだけの共有の参加は途切れない。
    #[test]
    fn a_row_before_the_package_log_was_lost_does_not_interrupt_the_shared_huddle() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[("huddleState NOT_STARTED,", 0)]);
        s.to(10);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("old")).unwrap();
        s.to(102);
        s.join(REGULAR, false);
        s.to(112);
        s.running[0].1 = Some(112);
        s.to(120);
        let ready = row_at(&s, 120_000, "ready").replace("[HUDDLES] ", "");
        append(&s, STORE, LOG_FILE_NAME, &format!("{ready}\n"));
        s.to(124);
        s.write(STORE, &[("huddleState NOT_STARTED,", 5)]);
        s.to(160);
        s.leave(STORE);
        s.to(200);
        assert_eq!(s.events, [(108, true), (180, false)]);
    }

    // [MTG-245]
    /// 専用のログを見つけた後に、前に探した時刻より前の行を読んでも、聞くだけの共有の参加は途切れない。
    #[test]
    fn a_row_before_the_last_search_does_not_interrupt_the_shared_huddle() {
        for first in ["ready", ""] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.to(60);
            let rows = [("huddleState STARTED,", 62), ("sh_room_join,", 62)];
            s.write(REGULAR, &rows);
            s.to(62);
            s.running[0].1 = Some(63);
            s.to(64);
            let ready = row_at(&s, 64_000, "ready").replace("[HUDDLES] ", "");
            let text = if first.is_empty() {
                first.into()
            } else {
                ready + "\n"
            };
            append(&s, STORE, LOG_FILE_NAME, &text);
            s.to(66);
            let row = row_at(&s, 59_500, "sh_room_join,");
            append(&s, STORE, LOG_FILE_NAME, &(row + "\n"));
            s.to(100);
            s.leave(STORE);
            s.to(140);
            let start = s.events[0].0;
            assert!((66..=68).contains(&start), "{first:?} {start}");
            assert_eq!(s.events, [(start, true), (120, false)], "{first:?}");
        }
    }

    // [MTG-259]
    /// 共有の参加を終えた行から、専用のログを見つけるまでの間に Slack を起動し直しても、
    /// 起動し直す前の状態の行は未取得とし、次の参加をすぐに検出する。
    /// もう一方の Slack が後で終了するか起動し直す場合と、起動時刻を一時的に読めない場合も同じとする。
    #[test]
    fn a_relaunch_before_the_split_is_found_does_not_delay_the_next_huddle() {
        for case in [
            FirstRow::Readable,
            FirstRow::Unfinished,
            FirstRow::Empty,
            FirstRow::Rotated,
            FirstRow::BeforeSearch,
        ] {
            for restarts in [REGULAR, STORE] {
                for (exits, unreadable) in
                    [(true, false), (true, true), (false, false), (false, true)]
                {
                    let mut s = Installs::running(&[REGULAR, STORE]);
                    s.capture = true;
                    s.write(REGULAR, &[]);
                    s.to(2);
                    s.join(REGULAR, true);
                    let before = case == FirstRow::BeforeSearch;
                    s.to(if before { 60 } else { 10 });
                    s.mic = false;
                    let (at_ms, relaunch) = if before { (59_500, 61) } else { (11_000, 13) };
                    if !before {
                        s.to(12);
                    }
                    let process = usize::from(restarts);
                    s.running[process].1 = Some(relaunch).filter(|_| !unreadable);
                    let ended = row_at(&s, at_ms, "huddleState NOT_STARTED,");
                    let left = row_at(&s, at_ms, "sh_room_leave,");
                    let rows = format!("{ended}\n{left}\n");
                    let half = if case == FirstRow::Empty {
                        0
                    } else {
                        ended.len()
                    };
                    match case {
                        FirstRow::Readable | FirstRow::BeforeSearch => {
                            append(&s, STORE, LOG_FILE_NAME, &rows);
                        }
                        FirstRow::Unfinished | FirstRow::Empty => {
                            append(&s, STORE, LOG_FILE_NAME, &rows[..half]);
                            s.to(14);
                            append(&s, STORE, LOG_FILE_NAME, &rows[half..]);
                        }
                        FirstRow::Rotated => {
                            append(&s, STORE, ROTATED_FILE_NAME, &rows);
                            let next = row_at(&s, 13_500, "ready");
                            append(&s, STORE, LOG_FILE_NAME, &(next + "\n"));
                        }
                    }
                    s.to(s.now + 2);
                    s.running[process].1 = Some(relaunch);
                    if exits {
                        s.exit(!restarts);
                    } else {
                        s.running[usize::from(!restarts)].1 = Some(s.now + 2);
                    }
                    s.to(100);
                    s.mic = true;
                    s.write(restarts, &[("sh_room_join,", 100)]);
                    s.to(220);
                    s.leave(restarts);
                    s.to(260);
                    let label = format!("{case:?} {restarts} exits={exits} {unreadable}");
                    assert_eq!(s.events[2..], [(106, true), (240, false)], "{label}");
                }
            }
        }
    }

    // [MTG-261]
    /// 共有の参加を終えた行より後の `STARTED` の行も、そのログの Slack の起動時刻だけと比べる。
    /// もう一方の Slack が動き続けていても、Slack の再起動より前の `STARTED` は使わない。
    #[test]
    fn a_started_row_after_the_end_is_not_used_while_the_other_slack_keeps_running() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(60);
        for (at_ms, row) in [
            (59_500, "huddleState NOT_STARTED,"),
            (59_800, "huddleState STARTED,"),
        ] {
            append(&s, STORE, LOG_FILE_NAME, &(row_at(&s, at_ms, row) + "\n"));
        }
        s.running[1].1 = Some(61);
        s.to(100);
        s.write(STORE, &[("sh_room_join,", 100)]);
        s.to(140);
        assert_eq!(s.events, [(8, true), (80, false)]);
    }

    // [MTG-243]
    /// 共有の参加が終わった後に補う起動時刻は、ログと同じ種類の Slack の起動時刻とする。
    #[test]
    fn the_start_kept_after_a_shared_huddle_ends_is_of_the_slack_of_the_log() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, true);
        s.to(60);
        s.mic = false;
        let ended = row_at(&s, 59_500, "huddleState NOT_STARTED,");
        append(&s, STORE, LOG_FILE_NAME, &(ended + "\n"));
        s.running[1].1 = Some(61);
        s.to(64);
        s.running[1].1 = None;
        s.to(66);
        s.mic = true;
        s.write(STORE, &[("sh_room_join,", 66)]);
        s.to(90);
        s.running[1].1 = Some(61);
        s.to(120);
        s.leave(STORE);
        s.to(160);
        assert_eq!(s.events, [(8, true), (140, false)]);
    }

    // [MTG-124]
    /// Slack の終了後に更新の新しいログが見つかっても、動いていた Slack が書いたログの参加の行で、
    /// ログでの判定に戻す。
    #[test]
    fn a_join_in_the_used_log_ends_the_mic_judgement_after_a_newer_log_is_found() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(STORE, &[("huddleState NOT_STARTED,", -10)]);
        modify_at(&s, STORE, -10);
        s.to(2);
        s.mic = true;
        s.to(70);
        s.write(STORE, &[("sh_room_join,", 70)]);
        modify_at(&s, STORE, 70);
        s.to(110);
        s.running.clear();
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 118)]);
        modify_at(&s, REGULAR, 118);
        s.to(124);
        assert_eq!(s.slack.logs.len(), 2);
        s.mic = false;
        s.to(126);
        assert_eq!(s.slack.mode, SlackMode::Log);
    }

    fn split_with_state_rows(started: bool, join: bool, restart: Option<bool>) -> Installs {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, !started);
        s.to(60);
        s.mic = false;
        let mut rows = vec![(59_500, "huddleState NOT_STARTED,")];
        if started {
            rows.push((59_800, "huddleState STARTED,"));
            if join {
                rows.push((59_800, "sh_room_join,"));
            }
        }
        for (at, row) in rows {
            append(&s, STORE, LOG_FILE_NAME, &(row_at(&s, at, row) + "\n"));
        }
        if let Some(store) = restart {
            s.running[usize::from(store)].1 = Some(61);
        }
        s.to(62);
        s
    }

    // [MTG-261]
    #[test]
    fn a_regular_state_does_not_delay_the_next_join_after_the_store_restarts() {
        let mut s = split_with_state_rows(true, false, Some(STORE));
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 64)]);
        s.to(100);
        s.mic = true;
        s.write(STORE, &[("sh_room_join,", 100)]);
        s.to(220);
        s.leave(STORE);
        s.to(260);
        assert_eq!(
            s.events,
            [(8, true), (80, false), (106, true), (240, false)]
        );
    }

    // [MTG-261]
    #[test]
    fn a_regular_state_does_not_end_the_next_listen_only_huddle() {
        let mut s = split_with_state_rows(true, true, None);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 64)]);
        s.to(140);
        assert_eq!(s.events, [(8, true)]);
    }

    // [MTG-222]
    #[test]
    fn a_store_leave_ends_the_next_listen_only_huddle() {
        let mut s = split_with_state_rows(true, true, None);
        s.to(64);
        s.write(STORE, &[("sh_room_leave,", 66)]);
        s.to(140);
        assert_eq!(s.events, [(8, true), (84, false)]);
    }

    // [MTG-222]
    #[test]
    fn a_store_leave_written_just_after_polling_ends_the_recording_in_twenty_seconds() {
        let mut s = split_with_state_rows(true, true, None);
        s.to(66);
        s.write(STORE, &[("sh_room_leave,", 66)]);
        s.to(140);
        assert_eq!(s.events, [(8, true), (86, false)]);
    }

    fn join_after_clock_rollback(ended_at: i64) -> Installs {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, true);
        s.to(10);
        s.write(STORE, &[]);
        s.to(12);
        s.now = -2;
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(26);
        s.write(STORE, &[("huddleState NOT_STARTED,", ended_at)]);
        s.to(32);
        s.mic = false;
        s.running[1].1 = Some(29);
        s.to(100);
        s.mic = true;
        s.write(STORE, &[("sh_room_join,", 100)]);
        s
    }

    // [MTG-260]
    #[test]
    fn overlapping_periods_after_a_rollback_do_not_share_the_end_again() {
        let mut s = join_after_clock_rollback(28);
        s.to(220);
        s.leave(STORE);
        s.to(260);
        assert_eq!(s.events[2..], [(106, true), (240, false)]);
    }

    // [MTG-243]
    #[test]
    fn the_first_unreadable_start_after_the_shared_end_keeps_the_next_recording() {
        for store in [REGULAR, STORE] {
            let mut s = split_with_state_rows(false, false, Some(store));
            s.running[usize::from(store)].1 = None;
            s.to(66);
            s.mic = true;
            s.write(store, &[("sh_room_join,", 66)]);
            s.to(90);
            s.running[usize::from(store)].1 = Some(61);
            s.to(120);
            s.leave(store);
            s.to(160);
            assert_eq!(s.events, [(8, true), (140, false)], "store={store}");
        }
    }

    // [MTG-261]
    #[test]
    fn a_shared_end_clears_the_restarted_state_on_the_same_poll() {
        let mut s = split_with_state_rows(true, true, Some(STORE));
        let view = s.slack.view();
        assert_ne!(view.huddle_state.as_deref(), Some("STARTED"));
        assert!(!view.in_huddle_with_capture(false));
        s.running[1].1 = None;
        s.to(64);
        assert!(!s.slack.view().in_huddle_with_capture(false));
    }

    // [MTG-261]
    #[test]
    fn a_late_state_in_the_log_that_ended_the_huddle_is_not_shared() {
        let mut s = split_with_state_rows(false, false, Some(STORE));
        let row = row_at(&s, 59_800, "huddleState STARTED,");
        append(&s, STORE, LOG_FILE_NAME, &(row + "\n"));
        s.write(STORE, &[("sh_room_join,", 64)]);
        s.to(100);
        assert_eq!(s.events, [(8, true), (80, false)]);
    }

    // [MTG-261]
    #[test]
    fn a_new_shared_period_allows_a_new_shared_state() {
        let mut s = split_with_state_rows(false, false, None);
        s.to(100);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(130);
        s.exit(REGULAR);
        s.join(REGULAR, false);
        modify_at(&s, REGULAR, 130);
        s.to(160);
        s.leave(STORE);
        s.to(200);
        assert_eq!(
            s.events,
            [(8, true), (80, false), (136, true), (180, false)]
        );
    }

    // [MTG-124]
    #[test]
    fn a_join_in_the_only_unchecked_log_ends_the_mic_judgement() {
        let mut s = Installs::running(&[]);
        assert_eq!(mode_after_the_mic_stops(&mut s, 64, 64), SlackMode::Log);
        assert_eq!(s.slack.logs[0].used, None);
    }

    // [MTG-215]
    #[test]
    fn a_state_at_the_exact_launch_time_is_unavailable() {
        let mut s = Installs::running(&[REGULAR]);
        s.running[0].1 = Some(0);
        s.write(
            REGULAR,
            &[("huddleState STARTED,", 0), ("sh_room_join,", 1)],
        );
        s.to(10);
        assert_eq!(s.slack.view().huddle_state, None);
        assert!(s.events.is_empty());
    }

    // [MTG-091][MTG-100]
    #[test]
    fn an_old_msix_log_does_not_hide_a_store_join_in_the_regular_log() {
        let mut s = Installs::running(&[STORE]);
        let packages = s.root.path().join("local/Packages");
        let old = package_log(&packages.join("com.tinyspeck.slackdesktop_fedc765432109"));
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        let row = row_at(&s, -300_000, "huddleState STARTED,");
        fs::write(&old, row + "\n").unwrap();
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 0)]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(60);
        s.leave(REGULAR);
        s.to(100);
        assert_eq!(s.events, [(16, true), (80, false)]);
    }

    // [MTG-260]
    #[test]
    fn a_delayed_end_inside_a_second_period_stays_local() {
        let mut s = join_after_clock_rollback(19);
        s.to(140);
        assert_eq!(s.events[2..], [(106, true)]);
    }

    // [MTG-256][MTG-261]
    #[test]
    fn a_shared_join_during_the_missing_grace_ends_in_the_store_log() {
        let mut s = split_with_state_rows(false, false, None);
        s.to(100);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(110);
        s.join(REGULAR, false);
        s.to(160);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(220);
        s.leave(STORE);
        s.to(320);
        assert_eq!(s.events[2..], [(116, true), (240, false)]);
    }

    // [MTG-243]
    #[test]
    fn an_unreadable_store_start_from_the_end_poll_keeps_the_next_join() {
        let mut s = Installs::shared_then_split(&[REGULAR, STORE], true, 60, REGULAR);
        s.write(REGULAR, &[]);
        s.mic = false;
        s.running[1].1 = None;
        s.leave(STORE);
        s.to(66);
        s.join(STORE, true);
        s.to(88);
        s.running[1].1 = Some(-100);
        s.to(200);
        s.leave(STORE);
        s.to(260);
        assert_eq!(s.events, [(8, true), (220, false)]);
    }

    fn join_before_store_log_creation(both: bool, restart: bool, mic: bool) {
        for gap in [4, 8, 16, 40] {
            let installs = if both {
                &[REGULAR, STORE][..]
            } else {
                &[STORE][..]
            };
            let mut s = Installs::shared_then_split(installs, true, 60, STORE);
            s.write(REGULAR, &[]);
            s.to(60 + gap - 4);
            for (ms, row) in [
                (0, "huddleState NOT_STARTED,"),
                (1, "sh_room_leave,"),
                (400, "huddleState STARTED,"),
                (401, "sh_room_join,"),
            ] {
                let text = row_at(&s, (57 + gap) * 1000 + ms, row);
                append(&s, REGULAR, LOG_FILE_NAME, &(text + "\n"));
            }
            s.mic = mic;
            s.to(60 + gap);
            s.write(STORE, &[]);
            s.to(64 + gap);
            if restart {
                s.restart_app();
            }
            s.to(160);
            s.mic = false;
            s.to(162);
            s.leave(STORE);
            s.to(300);
            let start = if restart { 70 + gap } else { 8 };
            if restart && !both && !mic {
                assert!(s.events.is_empty(), "{gap} {:?}", s.events);
            } else {
                let end = if mic { 180 } else { 182 };
                assert_eq!(s.events, [(start, true), (end, false)], "{gap} {restart}");
            }
        }
    }

    // [MTG-256][MTG-096]
    #[test]
    fn a_join_after_a_move_ends_with_the_store_leave() {
        join_before_store_log_creation(true, false, false);
        join_before_store_log_creation(true, true, false);
    }

    // [MTG-256]
    #[test]
    fn a_store_only_join_after_a_move_continues_until_the_leave() {
        join_before_store_log_creation(false, false, false);
    }

    // [MTG-296][MTG-297][MTG-096]
    #[test]
    fn a_restart_after_a_move_uses_only_the_store_log() {
        join_before_store_log_creation(false, true, false);
        join_before_store_log_creation(false, true, true);
    }

    // [MTG-260]
    #[test]
    fn rereading_the_store_log_preserves_the_end_of_the_shared_huddle() {
        for case in 1..=3 {
            let mut s = split_with_state_rows(true, case != 1, (case == 1).then_some(STORE));
            s.to(66);
            s.lose(STORE, 30);
            s.to(100);
            if case != 3 {
                s.write(REGULAR, &[("huddleState NOT_STARTED,", 100)]);
            }
            if case == 1 {
                s.to(150);
                s.mic = true;
                s.write(STORE, &[("sh_room_join,", 150)]);
            }
            s.to(200);
            s.mic = false;
            s.write(STORE, &[("sh_room_leave,", 200)]);
            s.to(300);
            if case == 1 {
                assert_eq!(s.events[2..], [(156, true), (220, false)]);
            } else {
                assert_eq!(s.events, [(8, true), (220, false)], "{case}");
            }
        }
    }

    // [MTG-254]
    #[test]
    fn a_shared_leave_during_a_short_absence_ends_a_store_huddle() {
        for both in [false, true] {
            for gap in [10, 18] {
                let mut s = Installs::running(&[STORE]);
                if both {
                    s.running.push((Some(REGULAR_EXE), Some(-100)));
                    s.write(REGULAR, &[]);
                }
                s.write(STORE, &[]);
                s.to(20);
                s.join(STORE, true);
                s.to(60);
                let path = s.path(STORE);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(64);
                s.leave(REGULAR);
                s.to(60 + gap);
                fs::rename(path.with_extension("kept"), path).unwrap();
                s.to(160);
                assert_eq!(s.events, [(26, true), (84, false)], "{gap} {both}");
            }
        }
    }

    /// 専用ログが消えている間に退出の行だけが書かれ、状態の行が無いと、消えていた長さにかかわらず退出とみなさない。
    /// 専用ログの復帰が終了の猶予に間に合えば録音が続き、間に合わなければ復帰後に再開する。
    // [MTG-276]
    #[test]
    fn a_leave_without_a_state_row_does_not_end_the_huddle_for_any_length_of_absence() {
        // 消失は 60 秒に始まる。20 秒未満で戻れば、読み取り位置を保って判定を続ける（MTG-095）。
        // 20 秒たっても戻らなければ参加中でなくなり、80 秒から 20 秒後の 100 秒で終了する（MTG-008）。
        // 復帰した専用ログは 2 秒以内に見つける（MTG-089）。
        // 終了の前に見つければ録音が続き、後なら 4 秒の開始の確定で再開する（MTG-007）。
        let continued: &[(i64, bool)] = &[(26, true)];
        for (gap, events) in [
            (10, continued),
            (18, continued),
            (24, continued),
            (36, continued),
            (40, &[(26, true), (100, false), (106, true)]),
            (60, &[(26, true), (100, false), (126, true)]),
            (200, &[(26, true), (100, false), (266, true)]),
        ] {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[]);
            s.to(20);
            s.join(STORE, true);
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(64);
            s.mic = false;
            s.write(REGULAR, &[("sh_room_leave,", 64)]);
            modify_at(&s, REGULAR, 64);
            s.to(60 + gap);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(400);
            assert_eq!(s.events, events, "gap={gap}");
        }
    }

    // [MTG-246]
    #[test]
    fn a_join_before_the_first_missing_poll_uses_the_shared_log() {
        for both in [false, true] {
            for mic in [false, true] {
                let mut s = Installs::running(&[STORE]);
                if both {
                    s.running.push((Some(REGULAR_EXE), Some(-100)));
                }
                s.write(STORE, &[]);
                s.write(REGULAR, &[]);
                s.to(60);
                let path = s.path(STORE);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.join(REGULAR, mic);
                modify_at(&s, REGULAR, 61);
                s.to(100);
                fs::rename(path.with_extension("kept"), path).unwrap();
                s.to(200);
                s.leave(STORE);
                s.to(300);
                assert_eq!(s.events, [(66, true), (220, false)], "{mic} {both}");
            }
        }
    }

    // [MTG-265][MTG-261]
    #[test]
    fn a_shared_end_survives_a_busy_mic_or_temporarily_unknown_paths() {
        for mic in [true, false] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, true);
            s.to(60);
            s.mic = mic;
            for (ms, row) in [
                (59_500, "huddleState NOT_STARTED,"),
                (59_800, "huddleState STARTED,"),
            ] {
                append(&s, STORE, LOG_FILE_NAME, &(row_at(&s, ms, row) + "\n"));
            }
            s.running[1].1 = Some(61);
            if !mic {
                s.running.iter_mut().for_each(|p| p.0 = None);
            }
            s.to(70);
            s.mic = false;
            s.running = vec![(Some(REGULAR_EXE), Some(-100)), (Some(STORE_EXE), Some(61))];
            s.write(REGULAR, &[("huddleState NOT_STARTED,", 72)]);
            s.to(100);
            s.mic = true;
            s.write(STORE, &[("sh_room_join,", 100)]);
            s.to(200);
            assert_eq!(s.events.last(), Some(&(106, true)), "{mic}");
        }
    }

    fn regular_state(s: &Installs) -> &SlackLog {
        s.slack
            .logs
            .iter()
            .find(|log| log.install == Some(SlackInstall::Regular))
            .unwrap()
    }

    // [MTG-263]
    #[test]
    fn either_audio_signal_defers_the_shared_end() {
        for (mic, capture) in [(false, true), (true, false)] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, true);
            s.to(60);
            s.leave(STORE);
            let processes = [REGULAR_EXE, STORE_EXE]
                .map(|exe| SlackProcess::from_image_path(Some(exe), Some(s.base_ms)));
            s.slack
                .poll_with_processes(s.base_ms + 62_000, mic, &processes, capture);
            assert_eq!(regular_state(&s).huddle_state.as_deref(), Some("STARTED"));
            s.to(64);
            assert_eq!(
                regular_state(&s).huddle_state.as_deref(),
                Some("NOT_STARTED")
            );
            assert!(regular_state(&s).room.is_none());
        }
    }

    // [MTG-256][MTG-264]
    #[test]
    fn shared_end_requires_a_later_state_from_an_eligible_writer() {
        for (start, end, finished) in [
            (None, 2, false),
            (None, 3, true),
            (Some(2), 3, false),
            (Some(3), 3, false),
            (Some(4), 3, true),
        ] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.running = vec![
                (Some(REGULAR_EXE), start.map(|_| -100)),
                (Some(STORE_EXE), start),
            ];
            s.write(REGULAR, &[]);
            s.to(0);
            s.write(
                REGULAR,
                &[("huddleState STARTED,", 2), ("sh_room_join,", 2)],
            );
            s.to(2);
            s.write(STORE, &[("huddleState NOT_STARTED,", end)]);
            s.to(6);
            assert_eq!(
                regular_state(&s).room.is_none(),
                finished,
                "{start:?} {end}"
            );
        }
    }

    // [MTG-267]
    #[test]
    fn an_unreadable_peer_start_does_not_make_a_leave_after_the_split_local() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(20);
        s.write(STORE, &[]);
        s.to(24);
        s.running[1].1 = None;
        s.write(REGULAR, &[("sh_room_leave,", 25)]);
        s.to(70);
        assert_eq!(s.events, [(8, true)]);
    }

    // [MTG-257]
    #[test]
    fn ending_a_shared_huddle_discards_a_pending_leave() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.mic = true;
        s.write(REGULAR, &[("sh_room_join,", 3)]);
        s.to(10);
        s.write(REGULAR, &[("sh_room_leave,", 11)]);
        s.to(12);
        assert!(regular_state(&s).pending_leave.is_some());
        s.write(REGULAR, &[("huddleState STARTED,", 13)]);
        s.write(STORE, &[("huddleState NOT_STARTED,", 14)]);
        s.mic = false;
        s.to(16);
        assert!(regular_state(&s).room.is_none());
    }

    // [MTG-247]
    #[test]
    fn a_state_in_the_next_poll_confirms_the_join_or_leave_during_a_gap() {
        for join in [true, false] {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[]);
            s.write(REGULAR, &[]);
            modify_at(&s, REGULAR, -300);
            s.to(10);
            if !join {
                s.join(STORE, false);
            }
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            let (room, state) = if join {
                ("sh_room_join,", "huddleState STARTED,")
            } else {
                ("sh_room_leave,", "huddleState NOT_STARTED,")
            };
            s.write(REGULAR, &[(room, 61)]);
            s.to(64);
            assert_eq!(regular_state(&s).used, Some(false));
            s.write(REGULAR, &[(state, 65)]);
            s.to(68);
            assert_eq!(regular_state(&s).used, Some(true));
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(120);
            if join {
                s.leave(STORE);
                s.to(160);
                assert_eq!(s.events, [(70, true), (140, false)]);
            } else {
                assert_eq!(s.events, [(16, true), (84, false)]);
                assert_eq!(
                    regular_state(&s).room.as_ref().unwrap().kind,
                    SlackLineKind::Leave
                );
            }
        }
    }

    // [MTG-247][MTG-248]
    #[test]
    fn a_past_state_does_not_confirm_a_short_gap() {
        for gap in [10, 26] {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[]);
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.write(
                REGULAR,
                &[("huddleState NOT_STARTED,", 59), ("sh_room_join,", 61)],
            );
            modify_at(&s, REGULAR, 61);
            s.to(60 + gap);
            let confirmed = gap >= 20;
            assert_eq!(regular_state(&s).slack_running_before_join, confirmed);
            assert_eq!(regular_state(&s).used, Some(confirmed));
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(100);
            assert_eq!(s.slack.shared_periods.len(), if confirmed { 2 } else { 1 });
            assert_eq!(regular_state(&s).slack_running_before_join, confirmed);
        }
    }

    // [MTG-255]
    #[test]
    fn rediscovering_both_logs_uses_only_the_matching_launch_time() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        for store in [REGULAR, STORE] {
            fs::remove_file(s.path(store)).unwrap();
        }
        s.to(50);
        s.write(STORE, &[]);
        s.join(REGULAR, false);
        s.running[0].1 = Some(52);
        s.to(120);
        assert!(s.events.is_empty());
    }

    // [MTG-230]
    #[test]
    fn a_relaunch_after_a_clock_rollback_does_not_resume_a_join_in_the_gap() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(40);
        fs::remove_file(s.path(STORE)).unwrap();
        s.join(REGULAR, false);
        s.to(42);
        s.exit(STORE);
        s.to(44);
        s.now = 22;
        s.running.push((Some(STORE_EXE), Some(23)));
        s.to(62);
        assert!(s.events.is_empty());
    }

    // [MTG-243]
    #[test]
    fn an_unknown_path_does_not_replace_the_start_of_the_other_install() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.running[0].1 = Some(1);
        s.to(10);
        s.join(REGULAR, false);
        s.to(12);
        s.running[0] = (None, None);
        s.to(14);
        s.running[0].0 = Some(REGULAR_EXE);
        s.to(56);
        s.running[0].1 = Some(1);
        s.to(70);
        s.leave(REGULAR);
        s.to(110);
        assert_eq!(s.events, [(16, true), (90, false)]);
    }

    // [MTG-243]
    #[test]
    fn the_other_slack_exiting_does_not_interrupt_an_unreadable_process() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.running[0].1 = Some(2);
        s.to(10);
        s.join(REGULAR, false);
        s.to(18);
        s.running[0] = (None, None);
        s.to(22);
        s.exit(STORE);
        s.to(52);
        s.running[0] = (Some(REGULAR_EXE), Some(2));
        s.to(66);
        s.leave(REGULAR);
        s.to(110);
        assert_eq!(s.events, [(16, true), (86, false)]);
    }

    // [MTG-052][MTG-098]
    #[test]
    fn a_regular_row_read_before_the_gap_does_not_prevent_mic_fallback() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(12);
        s.exit(REGULAR);
        fs::remove_file(s.path(STORE)).unwrap();
        s.mic = true;
        s.to(60);
        assert_eq!(s.events, [(38, true)]);
    }

    // [MTG-052]
    #[test]
    fn a_new_empty_regular_file_does_not_confirm_the_gap() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(10);
        s.write(REGULAR, &[]);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(18);
        fs::remove_file(s.path(REGULAR)).unwrap();
        s.running.push((Some(REGULAR_EXE), Some(19)));
        s.to(28);
        s.mic = true;
        s.to(38);
        assert_eq!(s.events, [(36, true)]);
    }

    // [MTG-252][MTG-253]
    #[test]
    fn rotation_keeps_a_regular_state_out_of_the_store_log() {
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        let path = s.path(STORE);
        fs::rename(&path, path.with_file_name(ROTATED_FILE_NAME)).unwrap();
        s.join(REGULAR, false);
        s.to(24);
        s.write(STORE, &[]);
        s.to(48);
        assert!(s.events.is_empty());
        assert_eq!(s.slack.shared_periods.len(), 1);
    }

    // [MTG-251]
    #[test]
    fn a_returned_store_log_closes_the_gap_for_new_regular_rows() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.write(REGULAR, &[]);
        s.to(10);
        fs::remove_file(s.path(STORE)).unwrap();
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 11)]);
        s.to(20);
        s.write(STORE, &[]);
        s.to(24);
        s.join(REGULAR, false);
        s.to(50);
        assert!(s.events.is_empty());
        assert_eq!(s.slack.shared_periods[1].until_ms, s.base_ms + 22_000);
    }

    // [MTG-243]
    #[test]
    fn an_unknown_process_does_not_borrow_the_identified_process_start() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(20);
        s.running[0].1 = Some(19);
        s.to(24);
        s.running[1] = (None, None);
        s.to(50);
        assert_eq!(s.events, [(16, true), (40, false)]);
    }

    // [MTG-252][MTG-253]
    #[test]
    fn a_state_read_when_a_rotation_finishes_does_not_open_a_gap() {
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        let path = s.path(STORE);
        fs::rename(&path, path.with_file_name(ROTATED_FILE_NAME)).unwrap();
        s.to(20);
        s.join(REGULAR, false);
        s.write(STORE, &[]);
        s.to(50);
        assert!(s.events.is_empty());
        assert_eq!(s.slack.shared_periods.len(), 1);
    }

    // [MTG-243]
    #[test]
    fn a_recovered_path_limits_the_cached_start_to_that_install() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(24);
        s.exit(REGULAR);
        s.to(50);
        s.running[0].0 = None;
        s.to(52);
        s.running[0] = (Some(STORE_EXE), None);
        s.to(78);
        assert_eq!(s.events, [(16, true), (44, false)]);
    }

    // [MTG-243]
    #[test]
    fn a_restart_and_an_unknown_process_do_not_restore_the_old_start() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(20);
        s.running[0].1 = Some(21);
        s.running[1] = (None, None);
        s.to(62);
        assert_eq!(s.events, [(16, true), (40, false)]);
    }

    // [MTG-255][MTG-286]
    #[test]
    fn a_join_before_the_store_launched_does_not_make_its_next_state_local() {
        let mut s = Installs::running(&[STORE]);
        s.running[0].1 = Some(-50);
        s.write(
            REGULAR,
            &[
                ("huddleState STARTED,", -100),
                ("sh_room_join,", -99),
                ("huddleState NOT_STARTED,", -5),
            ],
        );
        modify_at(&s, REGULAR, -5);
        s.write(
            STORE,
            &[
                ("huddleState NOT_STARTED,", -48),
                ("huddleState STARTED,", -30),
                ("sh_room_join,", -29),
            ],
        );
        modify_at(&s, STORE, -1);
        s.to(60);
        assert!(s.events.is_empty());
    }

    // [MTG-254]
    #[test]
    fn a_store_rejoin_between_polls_ends_in_the_regular_log() {
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(60);
        let path = s.path(STORE);
        fs::remove_file(&path).unwrap();
        s.to(70);
        s.join(REGULAR, true);
        s.to(80);
        s.write(
            STORE,
            &[
                ("huddleState NOT_STARTED,", 80),
                ("huddleState STARTED,", 81),
                ("sh_room_join,", 81),
            ],
        );
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(96);
        s.leave(REGULAR);
        s.to(100);
        fs::rename(path.with_extension("kept"), &path).unwrap();
        s.to(180);
        assert_eq!(s.events, [(76, true), (116, false)]);
    }

    // [MTG-249]
    #[test]
    fn a_join_in_the_returned_dedicated_file_does_not_survive_a_store_restart() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(10);
        s.join(STORE, false);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.exit(STORE);
        s.to(40);
        s.running.push((Some(STORE_EXE), Some(39)));
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(100);
        assert!(s.events.is_empty());
    }

    // [MTG-256]
    #[test]
    fn an_end_at_the_shared_start_is_not_later_than_the_start() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(4);
        s.write(STORE, &[("huddleState NOT_STARTED,", 2)]);
        s.to(40);
        assert_eq!(s.events, [(8, true)]);
        assert_eq!(regular_state(&s).huddle_state.as_deref(), Some("STARTED"));
    }

    // [MTG-243]
    #[test]
    fn a_new_join_requires_a_readable_start_outside_the_grace_period() {
        let mut s = Installs::running(&[REGULAR]);
        s.write(REGULAR, &[]);
        s.to(10);
        s.running[0].1 = None;
        s.join(REGULAR, false);
        s.to(30);
        assert!(s.events.is_empty());
        s.running[0].1 = Some(-100);
        s.to(50);
        assert_eq!(s.events, [(36, true)]);
    }

    // [MTG-267]
    #[test]
    fn a_leave_after_the_split_counts_when_neither_start_is_known() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.running[0].1 = None;
        s.running[1].1 = None;
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, false);
        s.to(10);
        s.write(STORE, &[]);
        s.to(12);
        s.write(REGULAR, &[("sh_room_leave,", 13)]);
        s.to(20);
        assert_eq!(
            regular_state(&s).room.as_ref().unwrap().kind,
            SlackLineKind::Leave
        );
        s.running[0].1 = Some(-100);
        s.running[1].1 = Some(-100);
        s.to(60);
        assert!(s.events.is_empty());
    }

    // [MTG-243]
    #[test]
    fn two_unreadable_starts_do_not_depend_on_the_order_of_the_processes() {
        for store_first in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.write(STORE, &[]);
            s.to(10);
            s.join(STORE, false);
            s.running[1].0 = None;
            s.to(16);
            s.running = vec![(Some(REGULAR_EXE), None), (Some(STORE_EXE), None)];
            if store_first {
                s.running.reverse();
            }
            s.to(50);
            s.running = vec![
                (Some(REGULAR_EXE), Some(-100)),
                (Some(STORE_EXE), Some(-100)),
            ];
            s.to(60);
            s.leave(STORE);
            s.to(100);
            assert_eq!(s.events, [(16, true), (80, false)]);
        }
    }

    // [MTG-245]
    #[test]
    fn equal_state_times_in_the_same_shared_period_do_not_end_a_join() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(20);
        s.write(
            STORE,
            &[("info: ready", 21), ("huddleState NOT_STARTED,", 10)],
        );
        s.to(50);
        assert_eq!(s.slack.shared_periods[0].until_ms, s.base_ms + 21_000);
        assert_eq!(s.events, [(16, true)]);
    }

    fn both_logs(stores: &[bool]) -> Installs {
        let mut s = Installs::running(stores);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(20);
        s
    }

    fn regular_rows(s: &Installs, at: i64, rows: &[&str]) {
        for (i, row) in rows.iter().enumerate() {
            let line = row_at(s, at + i as i64, row);
            append(s, REGULAR, LOG_FILE_NAME, &(line + "\n"));
        }
    }

    // [MTG-256][MTG-094]
    #[test]
    fn a_regular_rejoin_moved_to_the_store_ends_in_the_regular_log() {
        for delay in [0, 6] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.to(20);
            s.join(REGULAR, true);
            s.to(100);
            regular_rows(&s, 100_500, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
            regular_rows(&s, 100_900, &["huddleState STARTED,", "sh_room_join,"]);
            s.rotate(REGULAR, STORE);
            s.write(REGULAR, &[]);
            s.to(100 + delay);
            s.write(STORE, &[]);
            s.to(200);
            s.leave(REGULAR);
            s.to(300);
            assert_eq!(s.events, [(26, true), (220, false)], "{delay}");
        }
    }

    // [MTG-249]
    #[test]
    fn a_join_written_in_the_hidden_store_file_is_not_shared() {
        for peer in [true, false] {
            let mut s = both_logs(&[REGULAR, STORE]);
            s.to(60);
            s.write(REGULAR, &[("huddleState NOT_STARTED,", 61)]);
            s.write(
                STORE,
                &[("huddleState STARTED,", 63), ("sh_room_join,", 63)],
            );
            s.lose(STORE, 6);
            s.to(100);
            if peer {
                s.write(REGULAR, &[("huddleState NOT_STARTED,", 100)]);
            }
            s.to(200);
            s.write(STORE, &[("sh_room_leave,", 200)]);
            s.to(300);
            assert_eq!(s.events, [(72, true), (220, false)], "{peer}");
        }
    }

    // [MTG-246]
    #[test]
    fn a_missing_or_future_last_read_starts_the_gap_at_detection() {
        for last in [0, i64::MAX] {
            let mut s = both_logs(&[REGULAR, STORE]);
            s.join(REGULAR, true);
            s.to(40);
            let log = s
                .slack
                .logs
                .iter_mut()
                .find(|l| l.package().is_some())
                .unwrap();
            log.last_seen_ms = last;
            fs::remove_file(s.path(STORE)).unwrap();
            s.to(100);
            s.exit(REGULAR);
            s.mic = false;
            s.to(150);
            assert_eq!(s.events, [(26, true), (120, false)]);
            assert_eq!(
                s.slack.shared_periods.last().unwrap().from_ms,
                s.base_ms + 42_000
            );
        }
    }

    fn check_active_mic_during_absence(delay: i64) {
        let mut s = both_logs(&[STORE]);
        s.join(STORE, true);
        s.to(60);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(60 + delay / 1000);
        regular_rows(&s, 60_000 + delay, &["sh_room_leave,"]);
        modify_at(&s, REGULAR, 64);
        s.to(150);
        fs::rename(path.with_extension("kept"), &path).unwrap();
        s.to(260);
        s.leave(STORE);
        s.to(320);
        assert_eq!(s.events, [(26, true), (280, false)]);
    }

    // [MTG-106]
    #[test]
    fn a_peer_leave_before_missing_detection_keeps_the_active_mic() {
        check_active_mic_during_absence(1500);
    }

    // [MTG-106]
    #[test]
    fn a_peer_leave_after_missing_detection_keeps_the_active_mic() {
        check_active_mic_during_absence(3000);
    }

    // [MTG-299][MTG-305]
    #[test]
    fn a_silent_regular_exit_just_before_a_gap_ends_when_the_store_exits() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.to(60);
        regular_rows(&s, 60_500, &["huddleState STARTED,", "sh_room_join,"]);
        s.lose(STORE, 6);
        s.to(140);
        s.exit(REGULAR);
        s.to(180);
        s.exit(STORE);
        s.to(240);
        assert_eq!(s.events, [(66, true), (200, false)]);
    }

    // [MTG-246][MTG-247]
    #[test]
    fn a_state_read_during_the_poll_counts_in_a_short_gap() {
        for join in [false, true] {
            let mut s = both_logs(&[STORE]);
            if !join {
                s.join(STORE, false);
            }
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(62);
            if join {
                regular_rows(&s, 64_080, &["huddleState STARTED,", "sh_room_join,"]);
            } else {
                regular_rows(&s, 64_080, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
            }
            s.to(74);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(120);
            if join {
                assert_eq!(s.events, [(68, true)]);
            } else {
                assert_eq!(s.events, [(26, true), (82, false)]);
            }
        }
    }

    // [MTG-265]
    #[test]
    fn a_second_end_after_a_restart_preserves_the_deferred_end() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(2);
        s.join(REGULAR, true);
        s.to(58);
        let end = row_at(&s, 59_500, "huddleState NOT_STARTED,");
        append(&s, STORE, LOG_FILE_NAME, &(end + "\n"));
        s.to(60);
        s.running[1].1 = Some(61);
        s.to(64);
        s.write(STORE, &[("huddleState NOT_STARTED,", 65)]);
        s.to(70);
        s.mic = false;
        s.to(140);
        assert_eq!(s.events, [(8, true), (90, false)]);
    }

    // [MTG-264]
    #[test]
    fn a_later_regular_launch_does_not_hide_a_shared_leave() {
        let mut s = both_logs(&[STORE]);
        s.join(STORE, true);
        s.to(40);
        s.running.push((Some(REGULAR_EXE), Some(40)));
        s.to(60);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(64);
        s.leave(REGULAR);
        s.to(66);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(150);
        assert_eq!(s.events, [(26, true), (84, false)]);
    }

    // [MTG-247]
    #[test]
    fn repeated_states_open_only_one_period_per_absence() {
        let mut s = both_logs(&[REGULAR, STORE]);
        fs::remove_file(s.path(STORE)).unwrap();
        for at in [21, 25] {
            s.write(REGULAR, &[("huddleState NOT_STARTED,", at)]);
            s.to(at + 1);
        }
        assert_eq!(s.slack.shared_periods.len(), 2);
    }

    // [MTG-246]
    #[test]
    fn removing_the_missing_log_keeps_the_existing_period() {
        let mut s = both_logs(&[REGULAR, STORE]);
        fs::remove_file(s.path(STORE)).unwrap();
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 21)]);
        s.to(50);
        assert_eq!(s.slack.shared_periods.len(), 2);
    }

    #[test]
    fn a_regular_join_after_an_end_does_not_make_a_store_state_local() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.write(STORE, &[("huddleState NOT_STARTED,", 21)]);
        s.to(30);
        fs::remove_file(s.path(STORE)).unwrap();
        s.join(REGULAR, false);
        s.to(40);
        s.write(STORE, &[("huddleState STARTED,", 40)]);
        s.to(44);
        assert!(
            !s.slack
                .logs
                .iter()
                .find(|l| l.package().is_some())
                .unwrap()
                .local_state
        );
    }

    // [MTG-250][MTG-094]
    #[test]
    fn moving_the_previous_regular_file_keeps_the_order_of_its_rows() {
        for before in [false, true] {
            for tail in [0, 1, 2] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                s.write(REGULAR, &[]);
                s.to(20);
                s.join(REGULAR, false);
                s.to(100);
                if tail == 1 {
                    s.write(REGULAR, &[("sh_room_leave,", 101)]);
                } else if tail == 2 {
                    regular_rows(&s, 100_500, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
                    regular_rows(&s, 100_900, &["huddleState STARTED,", "sh_room_join,"]);
                }
                let old = s.path(REGULAR).with_extension("old");
                fs::rename(s.path(REGULAR), &old).unwrap();
                s.write(REGULAR, &[]);
                if !before {
                    s.to(102);
                }
                let moved = s.path(STORE).with_file_name(ROTATED_FILE_NAME);
                fs::create_dir_all(moved.parent().unwrap()).unwrap();
                fs::rename(old, moved).unwrap();
                s.to(106);
                s.write(STORE, &[]);
                s.to(200);
                s.leave(REGULAR);
                s.to(300);
                let end = if tail == 1 { 126 } else { 220 };
                assert_eq!(s.events, [(26, true), (end, false)], "{before} {tail}");
            }
        }
    }

    // [MTG-094]
    #[test]
    fn the_store_can_append_a_join_to_the_moved_file() {
        for first in [false, true] {
            let mut s = Installs::running(&[STORE]);
            s.write(REGULAR, &[]);
            if !first {
                s.to(20);
            }
            s.rotate(REGULAR, STORE);
            s.write(REGULAR, &[]);
            let at = s.now.max(0);
            for row in ["huddleState STARTED,", "sh_room_join,"] {
                let text = row_at(&s, at * 1000 + 100, row);
                append(&s, STORE, ROTATED_FILE_NAME, &(text + "\n"));
            }
            s.write(STORE, &[]);
            s.to(120);
            s.leave(STORE);
            s.to(180);
            assert_eq!(
                s.events,
                [(if first { 4 } else { 26 }, true), (140, false)],
                "{first}"
            );
        }
    }

    // [MTG-223][MTG-106][MTG-110]
    #[test]
    fn capture_alone_keeps_only_an_existing_meeting_after_the_log_is_removed() {
        use crate::meetings::{CaptureSignal, CaptureSnap, Observation};
        for joined in [true, false] {
            let mut s = both_logs(&[STORE]);
            if joined {
                s.join(STORE, false);
            }
            s.to(60);
            fs::remove_file(s.path(STORE)).unwrap();
            s.write(REGULAR, &[("sh_room_leave,", 61)]);
            let process = SlackProcess::from_image_path(Some(STORE_EXE), Some(s.base_ms - 100_000));
            let mut events = Vec::new();
            for sec in (62..=160).step_by(2) {
                let now = s.base_ms + sec * 1_000;
                let active = sec < 120;
                let update =
                    s.slack
                        .poll_with_processes(now, false, std::slice::from_ref(&process), active);
                let capture = CaptureSignal {
                    opened: true,
                    complete: true,
                    sessions: active
                        .then(|| CaptureSnap {
                            name: "slack.exe".into(),
                            state: "active".into(),
                        })
                        .into_iter()
                        .collect(),
                };
                let obs = Observation {
                    slack: Some(update.view),
                    capture: Some(capture),
                    ..Observation::default()
                };
                if s.tracker.observe(&obs, None, now).is_some() {
                    events.push(sec);
                }
            }
            if joined {
                assert_eq!(events, [138]);
            } else {
                assert!(events.is_empty());
            }
        }
    }

    // [MTG-094]
    #[test]
    fn a_regular_rotation_finds_the_last_store_location_after_the_store_exits() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.join(STORE, true);
        s.to(32);
        s.leave(STORE);
        s.to(60);
        s.exit(STORE);
        s.lose(STORE, 30);
        s.to(94);
        s.join(REGULAR, false);
        s.rotate(REGULAR, STORE);
        s.write(REGULAR, &[]);
        s.to(160);
        s.leave(REGULAR);
        s.to(240);
        assert_eq!(
            s.events,
            [(26, true), (52, false), (100, true), (180, false)]
        );
    }

    // [MTG-246][MTG-254]
    #[test]
    fn a_new_regular_file_written_during_the_poll_confirms_the_gap() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(20);
        s.join(STORE, false);
        s.to(40);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(42);
        regular_rows(&s, 44_080, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
        s.to(44);
        assert_eq!(
            regular_state(&s).huddle_state.as_deref(),
            Some("NOT_STARTED")
        );
        s.write(STORE, &[]);
        s.to(100);
        assert_eq!(s.events, [(26, true), (62, false)]);
    }

    // [MTG-247]
    #[test]
    fn the_first_shared_state_marks_the_regular_file_as_used_in_the_same_poll() {
        let mut s = both_logs(&[STORE]);
        assert_eq!(regular_state(&s).used, Some(false));
        fs::remove_file(s.path(STORE)).unwrap();
        s.join(REGULAR, false);
        s.to(22);
        assert_eq!(regular_state(&s).used, Some(true));
    }

    // [MTG-254][MTG-264]
    #[test]
    fn an_older_period_does_not_hide_a_shared_leave_after_clock_rollback() {
        let mut s = both_logs(&[STORE]);
        s.base_ms -= 90_000;
        s.join(STORE, false);
        s.to(30);
        s.running.push((Some(REGULAR_EXE), Some(30)));
        s.to(40);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(44);
        s.leave(REGULAR);
        s.to(48);
        s.write(STORE, &[]);
        s.to(120);
        assert_eq!(s.events, [(26, true), (64, false)]);
    }

    // [MTG-256]
    #[test]
    fn a_peer_leave_in_the_new_file_does_not_replace_a_moved_join() {
        let mut s = Installs::shared_then_split(&[REGULAR, STORE], false, 60, STORE);
        s.write(REGULAR, &[]);
        s.write(STORE, &[]);
        s.to(100);
        s.write(STORE, &[("sh_room_leave,", 101)]);
        s.to(200);
        s.leave(REGULAR);
        s.to(260);
        assert_eq!(s.events, [(8, true), (220, false)]);
    }

    // [MTG-111]
    #[test]
    fn ending_the_mic_fallback_keeps_a_join_in_the_returned_store_log() {
        let mut s = both_logs(&[STORE]);
        s.join(STORE, true);
        s.to(60);
        fs::remove_file(s.path(STORE)).unwrap();
        s.write(REGULAR, &[("sh_room_leave,", 61)]);
        s.to(84);
        s.mic = false;
        s.write(
            STORE,
            &[("huddleState STARTED,", 85), ("sh_room_join,", 85)],
        );
        s.to(160);
        s.leave(STORE);
        s.to(220);
        assert_eq!(s.events, [(26, true), (180, false)]);
    }

    // [MTG-264][MTG-266]
    #[test]
    fn initial_read_uses_the_last_state_after_the_other_slack_restarted() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.join(REGULAR, true);
        s.to(40);
        s.write(STORE, &[("huddleState NOT_STARTED,", 41)]);
        s.to(60);
        s.running[1].1 = Some(61);
        s.write(STORE, &[("huddleState NOT_STARTED,", 79)]);
        s.to(80);
        s.restart_app();
        s.to(100);
        s.exit(STORE);
        s.mic = false;
        s.to(140);
        assert_eq!(s.events, [(86, true)]);
    }

    // [MTG-250]
    #[test]
    fn a_regular_file_moved_during_a_long_gap_uses_the_gap_period() {
        let mut s = both_logs(&[REGULAR, STORE]);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(46);
        s.join(REGULAR, false);
        s.rotate(REGULAR, STORE);
        s.write(STORE, &[]);
        s.to(54);
        let log = s.slack.logs.iter().find(|l| l.package().is_some()).unwrap();
        let row = s.slack.state_row(log).unwrap();
        let period = row.period(Some(&SlackInstall::Regular)).unwrap();
        assert_eq!(period.from_ms, s.base_ms + 20_000);
        s.to(80);
        s.leave(REGULAR);
        s.to(140);
        assert_eq!(s.events, [(52, true), (100, false)]);
    }

    // [MTG-109][MTG-133]
    #[test]
    fn capture_after_mic_without_any_log_ends_after_grace() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.mic = true;
        s.to(100);
        s.mic = false;
        s.capture_only = true;
        s.to(160);
        assert_eq!(s.events, [(4, true), (120, false)]);
    }

    // [MTG-109][MTG-133]
    #[test]
    fn capture_after_regular_log_removal_ends_after_grace() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, true);
        s.to(50);
        fs::remove_file(s.path(REGULAR)).unwrap();
        s.to(100);
        s.mic = false;
        s.capture_only = true;
        s.to(160);
        assert_eq!(s.events, [(16, true), (120, false)]);
    }

    // [MTG-109][MTG-133]
    #[test]
    fn capture_after_idle_mic_fallback_ends_after_grace() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.capture = true;
        s.mic = true;
        s.to(100);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
        s.mic = false;
        s.capture_only = true;
        s.to(160);
        assert_eq!(s.events, [(64, true), (120, false)]);
    }

    // [MTG-285]
    #[test]
    fn restart_after_store_log_returns_does_not_revive_a_departed_huddle() {
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, true);
        s.to(20);
        s.write(STORE, &[]);
        s.to(60);
        s.leave(STORE);
        s.join(STORE, true);
        s.to(100);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(102);
        s.mic = false;
        s.write(
            REGULAR,
            &[("sh_room_leave,", 103), ("huddleState NOT_STARTED,", 103)],
        );
        s.to(106);
        fs::rename(path.with_extension("kept"), path).unwrap();
        set_mtime_secs(&s.path(REGULAR), 103);
        set_mtime_secs(&s.path(STORE), 106);
        s.to(406);
        assert_eq!(s.events, [(16, true), (122, false)]);
        s.restart_app();
        s.to(526);
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    // [MTG-109][MTG-133]
    #[test]
    fn capture_does_not_bridge_a_mic_gap_after_the_regular_log_returns() {
        let mut s = Installs::running(&[REGULAR]);
        s.mic = true;
        s.capture = true;
        s.to(50);
        s.write(REGULAR, &[]);
        s.to(106);
        s.mic = false;
        s.capture_only = true;
        s.to(110);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.mic = true;
        s.to(118);
        s.mic = false;
        s.to(130);
        assert_eq!(s.events, [(4, true), (126, false)]);
    }

    // [MTG-106][MTG-133][MTG-158]
    #[test]
    fn capture_keeps_the_huddle_only_until_audio_stops_after_dedicated_log_loss() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(STORE, &[]);
        s.to(10);
        s.join(STORE, true);
        s.to(60);
        fs::remove_file(s.path(STORE)).unwrap();
        s.mic = false;
        s.capture_only = true;
        s.to(110);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
        assert_eq!(s.events, [(16, true)]);
        assert_eq!(s.replayed(), [true]);

        s.write(STORE, &[]);
        s.to(150);
        assert!(s.slack.view().removed_huddle);
        assert_eq!(s.events, [(16, true)]);
        s.capture_only = false;
        s.to(172);
        assert_eq!(s.events, [(16, true), (170, false)]);
        assert!(!s.slack.view().removed_huddle);
        assert_eq!(s.replayed(), [true, false]);
    }

    // [MTG-110][MTG-133]
    #[test]
    fn a_departed_huddle_does_not_survive_removal_of_the_dedicated_log() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(STORE, &[]);
        s.to(10);
        s.join(STORE, true);
        s.to(60);
        s.leave(STORE);
        s.to(62);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(82);
        s.capture_only = true;
        s.to(110);
        assert_eq!(s.events, [(16, true), (80, false)]);
        assert!(!s.slack.view().removed_huddle);
        assert!(s.slack.in_huddle_since_ms.is_none());
    }

    // [MTG-265]
    #[test]
    fn a_pending_end_for_the_dedicated_log_survives_a_regular_restart() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.join(STORE, true);
        s.to(60);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(62);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 63)]);
        s.to(64);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.running[0].1 = Some(65);
        s.to(68);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 69)]);
        s.to(70);
        assert_eq!(
            regular_state(&s).ended.as_ref().unwrap().at_ms,
            s.base_ms + 63_000
        );
        s.mic = false;
        s.to(120);
        assert_eq!(s.events, [(26, true), (90, false)]);
    }

    // [MTG-094]
    #[test]
    fn a_moved_leave_does_not_end_a_different_regular_join() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(20);
        s.join(REGULAR, false);
        s.to(60);
        s.write(REGULAR, &[("sh_room_join,", 61), ("sh_room_leave,", 62)]);
        s.rotate(REGULAR, STORE);
        s.write(REGULAR, &[]);
        s.to(64);
        s.write(STORE, &[]);
        s.to(100);
        assert_eq!(
            regular_state(&s).room.as_ref().unwrap().kind,
            SlackLineKind::Join
        );
        s.leave(REGULAR);
        s.to(130);
        assert_eq!(s.events, [(26, true), (120, false)]);
    }

    // [MTG-250]
    #[test]
    fn a_join_moved_during_a_gap_can_belong_to_the_regular_process() {
        let mut s = both_logs(&[REGULAR, STORE]);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(46);
        s.join(REGULAR, false);
        s.rotate(REGULAR, STORE);
        s.write(STORE, &[]);
        s.to(54);
        let log = s.slack.logs.iter().find(|l| l.package().is_some()).unwrap();
        let join = s.slack.row(log, log.join_at_ms.unwrap());
        assert!(join.can_write(&SlackProcess::from_image_path(
            Some(REGULAR_EXE),
            Some(s.base_ms)
        )));
        s.write(REGULAR, &[]);
        s.to(56);
        s.exit(STORE);
        s.to(100);
        assert_eq!(s.events, [(52, true)]);
    }

    // [MTG-281][MTG-283][MTG-295]
    #[test]
    fn startup_checks_the_regular_exit_even_without_a_previous_started_state() {
        for exit in [59, 103] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(
                REGULAR,
                &[("sh_room_join,", 10), ("huddleState NOT_STARTED,", exit)],
            );
            s.write(
                STORE,
                &[
                    ("huddleState NOT_STARTED,", 60),
                    ("huddleState STARTED,", 61),
                    ("sh_room_join,", 62),
                ],
            );
            modify_at(&s, REGULAR, exit);
            modify_at(&s, STORE, 106);
            s.now = 406;
            s.to(440);
            assert_eq!(
                s.events,
                if exit == 59 {
                    vec![(412, true)]
                } else {
                    vec![]
                }
            );
        }
    }

    // [MTG-110][MTG-133]
    #[test]
    fn an_idle_capture_does_not_confirm_participation_without_a_mic() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.capture_only = true;
        s.to(60);
        assert!(s.events.is_empty());
        assert!(s.slack.in_huddle_since_ms.is_none());
        s.write(REGULAR, &[]);
        s.to(120);
        assert_eq!(s.slack.mode, SlackMode::Log);
    }

    // [MTG-133]
    #[test]
    fn removal_during_mic_fallback_does_not_restore_an_old_logged_huddle() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(40);
        s.write_without_time(STORE, "sh_room_join");
        s.to(50);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(80);
        s.mic = false;
        s.capture_only = true;
        s.to(120);
        assert!(!s.slack.view().removed_huddle);
        assert_eq!(s.events, [(26, true), (100, false)]);
    }

    // [MTG-106][MTG-108][MTG-118]
    #[test]
    fn a_confirmed_return_to_the_dedicated_log_stops_the_mic_timer() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(STORE, &[]);
        s.to(10);
        s.join(STORE, true);
        s.to(60);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(100);
        assert!(s.slack.view().removed_huddle);
        s.join(STORE, true);
        s.to(150);
        assert_eq!(s.slack.mode, SlackMode::Log);
        assert!(s.slack.view().removed_huddle);
        s.leave(STORE);
        s.capture_only = true;
        s.to(152);
        assert!(s.slack.mic_since_ms.is_none());
        s.to(180);
        assert_eq!(s.events, [(16, true), (170, false)]);
    }

    // [MTG-270][MTG-272][MTG-108][MTG-133]
    #[test]
    fn store_exit_after_a_gap_ends_even_with_a_lingering_capture() {
        for mic in [false, true] {
            for lag in [Some(0), Some(12), Some(40), Some(120), None] {
                let mut s = both_logs(&[STORE]);
                s.capture = true;
                s.to(60);
                let path = s.path(STORE);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(62);
                regular_rows(&s, 63_000, &["huddleState STARTED,", "sh_room_join,"]);
                s.mic = mic;
                s.to(64);
                fs::rename(path.with_extension("kept"), path).unwrap();
                s.to(198);
                s.capture_only = true;
                s.to(200);
                s.leave(STORE);
                if let Some(seconds) = lag {
                    s.to(200 + seconds);
                } else {
                    s.unread_capture = Some(false);
                }
                s.capture_only = false;
                s.to(360);
                assert_eq!(s.events, [(68, true), (220, false)], "{lag:?} mic={mic}");
            }
        }
    }

    // [MTG-270][MTG-272]
    #[test]
    fn store_exit_during_a_gap_ends_even_with_a_lingering_capture() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.to(20);
        s.join(STORE, true);
        s.to(98);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(100);
        s.capture_only = true;
        s.leave(REGULAR);
        s.to(102);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(160);
        assert_eq!(s.events, [(26, true), (120, false)]);
    }

    // [MTG-263][MTG-275][MTG-133]
    #[test]
    fn another_install_cannot_end_the_captured_huddle_after_a_gap() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.capture = true;
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(22);
        s.join(REGULAR, true);
        s.to(26);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(100);
        s.leave(STORE);
        s.capture_only = true;
        s.to(140);
        assert_eq!(s.events, [(28, true)]);
        s.capture_only = false;
        s.to(180);
        assert_eq!(s.events, [(28, true), (160, false)]);
    }

    // [MTG-283][MTG-285][MTG-286]
    #[test]
    fn restart_checks_the_last_exit_before_and_after_the_store_log_returns() {
        for both in [false, true] {
            for (join, exit, restart, back) in [
                (14, 33, 38, 36),
                (140, 164, 165, 166),
                (238, 246, 246, 248),
                (254, 270, 270, 272),
                (60, 103, 104, 106),
                (60, 103, 406, 106),
            ] {
                let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
                s.write(REGULAR, &[]);
                s.to(2);
                s.join(REGULAR, true);
                s.to(10);
                s.write(STORE, &[]);
                s.to(join);
                s.leave(STORE);
                s.join(STORE, true);
                s.to(exit - 4);
                let path = s.path(STORE);
                let kept = path.with_extension("kept");
                fs::rename(&path, &kept).unwrap();
                s.to(exit - 2);
                s.mic = false;
                if exit != 246 && exit != 270 {
                    s.write(REGULAR, &[("sh_room_leave,", exit)]);
                }
                s.write(REGULAR, &[("huddleState NOT_STARTED,", exit)]);
                modify_at(&s, REGULAR, exit);
                if restart >= back {
                    fs::rename(&kept, &path).unwrap();
                    modify_at(&s, STORE, back);
                }
                s.to(restart);
                s.restart_app();
                s.now = restart - 2;
                s.to(restart);
                if restart < back {
                    s.to(back);
                    fs::rename(&kept, &path).unwrap();
                    modify_at(&s, STORE, back);
                }
                s.to(restart + 120);
                assert!(s.events.is_empty(), "{both} {restart} {:?}", s.events);
            }
        }
    }

    // [MTG-283][MTG-285]
    #[test]
    fn restart_checks_the_exit_after_multiple_store_joins() {
        for both in [false, true] {
            for before in [false, true] {
                let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
                s.write(
                    REGULAR,
                    &[
                        ("huddleState STARTED,", 10),
                        ("sh_room_join,", 11),
                        ("huddleState NOT_STARTED,", 14),
                        ("sh_room_leave,", 15),
                        ("huddleState NOT_STARTED,", 103),
                        ("sh_room_leave,", 104),
                    ],
                );
                modify_at(&s, REGULAR, 104);
                s.now = 104;
                if before {
                    s.to(106);
                }
                s.write(
                    STORE,
                    &[
                        ("huddleState STARTED,", 30),
                        ("sh_room_join,", 31),
                        ("huddleState NOT_STARTED,", 60),
                        ("sh_room_leave,", 61),
                        ("huddleState STARTED,", 80),
                        ("sh_room_join,", 81),
                    ],
                );
                modify_at(&s, STORE, 106);
                s.to(220);
                assert!(s.events.is_empty(), "{both} {before} {:?}", s.events);
            }
        }
    }

    fn restart_with_regular_end(end: &str, capture: bool) -> Installs {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(
            REGULAR,
            &[
                ("huddleState STARTED,", 10),
                ("sh_room_join,", 11),
                (end, 103),
            ],
        );
        s.write(
            STORE,
            &[
                ("huddleState NOT_STARTED,", 60),
                ("huddleState STARTED,", 61),
                ("sh_room_join,", 62),
            ],
        );
        modify_at(&s, REGULAR, 103);
        modify_at(&s, STORE, 106);
        s.capture = true;
        s.capture_only = capture;
        s.now = 110;
        s.to(124);
        s
    }

    // [MTG-277][MTG-278]
    #[test]
    fn restart_distinguishes_ending_from_an_invitation() {
        let ended = restart_with_regular_end("huddleState ENDING,", false);
        assert!(ended.events.is_empty());
        let invited = restart_with_regular_end("huddleState PENDING,", false);
        assert_eq!(invited.events, [(116, true)]);
    }

    // [MTG-281][MTG-133]
    #[test]
    fn restart_defers_the_exit_until_capture_stops() {
        let mut s = restart_with_regular_end("huddleState NOT_STARTED,", true);
        s.capture_only = false;
        s.to(200);
        assert_eq!(s.events, [(116, true), (144, false)]);
    }

    // [MTG-282]
    #[test]
    fn a_join_or_mic_use_does_not_cancel_the_deferred_startup_exit() {
        for mic in [false, true] {
            let mut s = restart_with_regular_end("huddleState NOT_STARTED,", true);
            s.mic = mic;
            if !mic {
                s.write(STORE, &[("sh_room_join,", 125)]);
            }
            s.to(130);
            s.capture_only = false;
            if mic {
                s.to(160);
                s.mic = false;
            }
            s.to(200);
            let stop = if mic { 180 } else { 150 };
            assert_eq!(s.events, [(116, true), (stop, false)]);
        }
    }

    // [MTG-284]
    #[test]
    fn a_later_store_started_supersedes_the_deferred_startup_exit() {
        for started in [102, 103, 125] {
            let mut s = restart_with_regular_end("huddleState NOT_STARTED,", true);
            s.write(STORE, &[("huddleState STARTED,", started)]);
            s.to(130);
            s.capture_only = false;
            s.to(200);
            if started < 103 {
                assert_eq!(s.events, [(116, true), (150, false)]);
            } else {
                assert_eq!(s.events, [(116, true)]);
            }
        }
    }

    fn restart_with_delayed_state(both: bool, end: &str, state: &str, restart: i64) -> Installs {
        let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
        s.write(
            REGULAR,
            &[
                ("huddleState STARTED,", 10),
                ("sh_room_join,", 11),
                ("huddleState NOT_STARTED,", 14),
                ("sh_room_leave,", 15),
                (end, 103),
            ],
        );
        modify_at(&s, REGULAR, 103);
        s.now = restart - 2;
        if restart < 108 {
            s.to(106);
        }
        s.write(REGULAR, &[(state, 108)]);
        modify_at(&s, REGULAR, 108);
        s.to(110);
        s.write(
            STORE,
            &[
                ("huddleState NOT_STARTED,", 60),
                ("huddleState STARTED,", 61),
                ("sh_room_join,", 62),
            ],
        );
        modify_at(&s, STORE, 112);
        s.to(200);
        s
    }

    // [MTG-278]
    #[test]
    fn startup_keeps_the_end_before_a_survey_or_invitation() {
        for both in [false, true] {
            for restart in [110, 114] {
                for end in ["huddleState NOT_STARTED,", "huddleState ENDING,"] {
                    for state in ["huddleState SURVEY,", "huddleState PENDING,"] {
                        let s = restart_with_delayed_state(both, end, state, restart);
                        assert!(s.events.is_empty(), "{both} {restart} {end} {state}");
                    }
                }
            }
        }
    }

    // [MTG-278][MTG-279]
    #[test]
    fn startup_updates_the_end_until_the_store_log_returns() {
        for both in [false, true] {
            for state in ["STARTED", "SURVEY", "PENDING", "NOT_STARTED", "ENDING"] {
                let row = format!("huddleState {state},");
                let s = restart_with_delayed_state(both, "huddleState NOT_STARTED,", &row, 104);
                let time = match state {
                    "NOT_STARTED" | "ENDING" => 108,
                    _ => 103,
                };
                assert_eq!(
                    regular_state(&s).startup_end,
                    Some(s.base_ms + time * 1_000)
                );
                assert!(s.events.is_empty(), "{both} {state}");
            }
        }
    }

    // [MTG-279]
    #[test]
    fn startup_uses_the_first_end_written_while_the_store_log_is_missing() {
        for both in [false, true] {
            let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
            s.write(REGULAR, &[("sh_room_join,", 11)]);
            modify_at(&s, REGULAR, 11);
            s.now = 102;
            s.to(104);
            assert!(regular_state(&s).startup_end.is_none());
            s.write(REGULAR, &[("huddleState ENDING,", 108)]);
            s.to(110);
            s.write(
                STORE,
                &[
                    ("huddleState NOT_STARTED,", 60),
                    ("huddleState STARTED,", 61),
                    ("sh_room_join,", 62),
                ],
            );
            modify_at(&s, STORE, 112);
            s.to(200);
            assert!(s.events.is_empty());
            assert_eq!(regular_state(&s).startup_end, Some(s.base_ms + 108_000));
        }
    }

    // [MTG-280]
    #[test]
    fn restart_ignores_an_exit_before_a_clock_rollback_detected_by_a_survey() {
        for (state, at, expected_end) in [
            ("huddleState SURVEY,", 89, None),
            ("huddleState ENDING,", 79, Some(79)),
        ] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(
                REGULAR,
                &[("sh_room_join,", 11), ("huddleState NOT_STARTED,", 103)],
            );
            s.write(
                STORE,
                &[
                    ("huddleState NOT_STARTED,", 60),
                    ("huddleState STARTED,", 80),
                    ("sh_room_join,", 81),
                ],
            );
            s.write(REGULAR, &[(state, at)]);
            modify_at(&s, REGULAR, at);
            modify_at(&s, STORE, 90);
            s.now = 92;
            s.to(150);
            assert_eq!(s.events, [(98, true)]);
            assert_eq!(
                regular_state(&s).startup_end,
                expected_end.map(|t: i64| s.base_ms + t * 1_000)
            );
        }
    }

    // [MTG-258]
    #[test]
    fn a_join_at_the_exact_time_of_the_exit_is_discarded_in_the_same_poll() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(94);
        s.lose(STORE, 4);
        s.mic = false;
        s.capture_only = true;
        regular_rows(&s, 98_100, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
        let join = row_at(&s, 98_100, "sh_room_join,");
        append(&s, STORE, LOG_FILE_NAME, &(join + "\n"));
        s.to(100);
        let store = s.slack.logs.iter().find(|l| l.package().is_some()).unwrap();
        assert_eq!(store.huddle_state.as_deref(), Some("NOT_STARTED"));
        assert!(store.room.is_none() && store.join_at_ms.is_none());
    }

    // [MTG-258]
    #[test]
    fn a_join_after_the_exit_survives_until_started_arrives() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(94);
        s.lose(STORE, 4);
        s.mic = false;
        s.capture_only = true;
        regular_rows(&s, 98_100, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
        s.write(STORE, &[("sh_room_join,", 99)]);
        s.to(100);
        s.write(STORE, &[("huddleState STARTED,", 101)]);
        s.to(148);
        s.capture_only = false;
        s.to(220);
        s.leave(STORE);
        s.to(280);
        assert_eq!(s.events, [(26, true), (240, false)]);
    }

    // [MTG-286]
    #[test]
    fn restart_preserves_an_active_store_rejoin() {
        for both in [false, true] {
            let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
            s.write(REGULAR, &[]);
            s.to(10);
            s.join(REGULAR, false);
            s.to(20);
            s.write(STORE, &[]);
            s.to(60);
            s.leave(STORE);
            s.join(STORE, false);
            modify_at(&s, REGULAR, 11);
            modify_at(&s, STORE, 61);
            s.to(100);
            s.restart_app();
            s.to(144);
            assert_eq!(s.events, [(106, true)]);
        }
    }

    // [MTG-260][MTG-230]
    #[test]
    fn a_known_shared_join_protects_the_next_store_join_after_clock_rollback() {
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(60);
        s.write(STORE, &[("huddleState NOT_STARTED,", 40)]);
        s.to(84);
        assert_eq!(s.events, [(16, true), (80, false)]);
        s.now = 30;
        s.join(STORE, false);
        s.to(50);
        s.leave(REGULAR);
        s.to(90);
        s.leave(STORE);
        s.to(120);
        assert_eq!(
            s.events,
            [(16, true), (80, false), (36, true), (110, false)]
        );
    }

    // [MTG-295][MTG-307][MTG-117]
    #[test]
    fn a_new_join_or_mic_use_after_a_silent_restart_starts_recording() {
        for mic in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.to(10);
            s.join(REGULAR, true);
            s.to(20);
            s.write(STORE, &[]);
            s.to(60);
            s.leave(STORE);
            s.join(STORE, false);
            s.to(100);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(102);
            s.write(REGULAR, &[("huddleState NOT_STARTED,", 103)]);
            s.to(104);
            fs::rename(path.with_extension("kept"), path).unwrap();
            modify_at(&s, REGULAR, 103);
            modify_at(&s, STORE, 106);
            s.to(116);
            s.restart_app();
            s.to(140);
            assert!(s.events.is_empty());
            if mic {
                s.mic = true;
            } else {
                s.join(STORE, false);
            }
            s.to(220);
            let start = if mic { 206 } else { 146 };
            assert_eq!(s.events, [(start, true)]);
        }
    }

    // [MTG-278]
    #[test]
    fn a_survey_in_the_regular_log_does_not_cancel_the_store_join_at_restart() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, true);
        s.to(20);
        s.write(STORE, &[]);
        s.to(60);
        s.leave(STORE);
        s.to(64);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.write(REGULAR, &[("huddleState SURVEY,", 69)]);
        s.to(70);
        s.restart_app();
        s.to(76);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.write(
            STORE,
            &[("huddleState STARTED,", 68), ("sh_room_join,", 68)],
        );
        s.to(90);
        assert_eq!(s.events, [(82, true)]);
    }

    // [MTG-272]
    #[test]
    fn a_store_end_in_the_regular_log_still_has_a_known_state() {
        for join in [99, 101] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(96);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(98);
            s.capture_only = true;
            s.mic = false;
            s.write(
                REGULAR,
                &[("sh_room_join,", join), ("huddleState NOT_STARTED,", 100)],
            );
            s.to(102);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(160);
            assert_eq!(s.events, [(26, true), (118, false)]);
        }
    }

    // [MTG-258]
    #[test]
    fn a_deferred_end_preserves_the_join_in_the_next_gap() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(18);
        s.join(REGULAR, true);
        s.to(24);
        s.write(STORE, &[]);
        s.to(32);
        s.mic = false;
        s.capture_only = true;
        s.write(STORE, &[("huddleState NOT_STARTED,", 33)]);
        s.to(38);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(44);
        s.write(REGULAR, &[("sh_room_join,", 45)]);
        s.capture_only = false;
        s.to(48);
        s.write(REGULAR, &[("huddleState STARTED,", 49)]);
        s.to(56);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(100);
        assert_eq!(s.events, [(24, true)]);
    }

    // [MTG-275]
    #[test]
    fn an_uncertain_writer_during_a_huddle_keeps_the_end_pending() {
        for (process, from, until) in [
            ((Some(REGULAR_EXE), Some(2)), 6, 10),
            ((Some(REGULAR_EXE), Some(20)), 38, 40),
            ((None, Some(20)), 98, 100),
            ((Some(STORE_EXE), None), 98, 100),
        ] {
            let mut s = Installs::running(&[STORE]);
            s.write(REGULAR, &[]);
            s.write(STORE, &[]);
            s.capture = true;
            for t in (0..=102).step_by(2) {
                s.to(t);
                if t == from {
                    s.running.push(process);
                }
                if t == until {
                    s.running.pop();
                }
                let path = s.path(STORE);
                match t {
                    20 => s.join(STORE, true),
                    96 => fs::rename(&path, path.with_extension("kept")).unwrap(),
                    98 => {
                        s.capture_only = true;
                        s.leave(REGULAR);
                    }
                    102 => fs::rename(path.with_extension("kept"), path).unwrap(),
                    _ => {}
                }
            }
            s.to(142);
            assert_eq!(s.events, [(26, true)]);
            s.capture_only = false;
            s.to(180);
            assert_eq!(s.events, [(26, true), (162, false)]);
        }
    }

    // [MTG-248]
    #[test]
    fn a_regular_join_before_restart_does_not_interrupt_the_store_huddle() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.join(REGULAR, false);
        s.to(40);
        s.exit(REGULAR);
        s.to(50);
        s.join(STORE, false);
        modify_at(&s, REGULAR, 21);
        modify_at(&s, STORE, 51);
        s.to(70);
        s.restart_app();
        s.to(110);
        s.lose(STORE, 10);
        s.to(160);
        assert_eq!(s.events, [(76, true)]);
    }

    // [MTG-272]
    #[test]
    fn only_the_exit_and_its_application_require_known_store_processes() {
        for process in [(None, Some(-100)), (Some(STORE_EXE), None)] {
            for unknown_at in [38, 98, 104] {
                let mut s = both_logs(&[STORE]);
                s.capture = true;
                let store = s.running[0];
                let path = s.path(STORE);
                for t in (20..=106).step_by(2) {
                    s.to(t);
                    s.running[0] = if unknown_at == t { process } else { store };
                    match t {
                        20 => s.join(STORE, true),
                        96 => fs::rename(&path, path.with_extension("kept")).unwrap(),
                        98 => s.write(REGULAR, &[("huddleState NOT_STARTED,", 99)]),
                        102 => fs::rename(path.with_extension("kept"), &path).unwrap(),
                        104 => {
                            s.capture_only = true;
                            s.mic = false;
                        }
                        _ => {}
                    }
                }
                s.to(140);
                if unknown_at == 98 {
                    assert_eq!(s.events, [(26, true)]);
                } else {
                    let stop = if unknown_at == 104 { 126 } else { 124 };
                    assert_eq!(s.events, [(26, true), (stop, false)]);
                }
            }
        }
    }

    // [MTG-260]
    #[test]
    fn a_rejoin_in_the_same_read_survives_an_older_end_after_clock_rollback() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.capture_only = true;
        s.to(100);
        s.leave(STORE);
        s.to(104);
        s.now = 50;
        s.join(STORE, false);
        s.to(80);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(82);
        regular_rows(
            &s,
            83_000,
            &[
                "huddleState NOT_STARTED,",
                "sh_room_leave,",
                "sh_room_join,",
                "huddleState STARTED,",
            ],
        );
        s.to(86);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(130);
        assert_eq!(s.events, [(56, true)]);
    }

    // [MTG-272]
    #[test]
    fn an_unknown_process_cannot_revive_a_join_after_a_store_end() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(96);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(98);
        s.capture_only = true;
        s.mic = false;
        regular_rows(&s, 99_000, &["huddleState NOT_STARTED,", "sh_room_join,"]);
        s.to(102);
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.to(140);
        s.join(STORE, false);
        s.to(170);
        s.leave(STORE);
        s.to(180);
        s.running[0].0 = None;
        s.to(220);
        assert_eq!(
            s.events,
            [(26, true), (118, false), (146, true), (190, false)]
        );
    }

    // [MTG-277][MTG-281]
    #[test]
    fn either_audio_signal_protects_the_store_rejoin_at_startup() {
        for mic in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 11),
                    ("huddleState NOT_STARTED,", 103),
                ],
            );
            s.write(
                STORE,
                &[
                    ("huddleState NOT_STARTED,", 60),
                    ("huddleState STARTED,", 61),
                    ("sh_room_join,", 62),
                ],
            );
            modify_at(&s, REGULAR, 103);
            modify_at(&s, STORE, 106);
            s.capture = true;
            s.mic = mic;
            s.capture_only = !mic;
            s.unread_capture = mic.then_some(false);
            s.now = 406;
            s.to(440);
            assert_eq!(s.events, [(412, true)]);
            if mic {
                assert!(s.slack.logs.iter().all(|l| l.startup_end.is_none()));
            } else {
                s.capture_only = false;
                s.to(468);
                assert_eq!(s.events, [(412, true), (460, false)]);
            }
        }
    }

    // [MTG-260]
    #[test]
    fn a_shared_join_ended_before_the_split_still_identifies_a_rejoin_after_clock_rollback() {
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, false);
        s.to(20);
        s.leave(REGULAR);
        s.to(60);
        s.write(STORE, &[("huddleState NOT_STARTED,", 40)]);
        s.to(84);
        assert_eq!(s.events, [(16, true), (40, false)]);
        s.now = 30;
        s.join(STORE, false);
        s.to(50);
        s.leave(REGULAR);
        s.to(90);
        s.leave(STORE);
        s.to(120);
        assert_eq!(
            s.events,
            [(16, true), (40, false), (36, true), (110, false)]
        );
    }

    // [MTG-263]
    #[test]
    fn the_initial_shared_join_waits_for_capture_to_end_after_the_first_split() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        s.to(10);
        s.join(REGULAR, true);
        s.to(60);
        s.mic = false;
        s.capture_only = true;
        s.write(STORE, &[("huddleState NOT_STARTED,", 60)]);
        s.to(100);
        assert_eq!(s.events, [(16, true)]);
        s.capture_only = false;
        s.to(140);
        assert_eq!(s.events, [(16, true), (120, false)]);
    }

    // [MTG-272]
    #[test]
    fn only_known_store_processes_can_identify_the_writer_of_an_end() {
        for (image, second, known) in [
            (STORE_EXE, STORE_EXE, true),
            (MSIX_EXE, MSIX_EXE, false),
            (REGULAR_EXE, REGULAR_EXE, false),
            (STORE_EXE, REGULAR_EXE, false),
        ] {
            let processes = [
                SlackProcess::from_image_path(Some(image), Some(1)),
                SlackProcess::from_image_path(Some(second), Some(2)),
            ];
            let poll = Poll {
                wall_ms: 10_000,
                read_ticks: 10_000,
                now_ms: 10_000,
                slack_mic: false,
                processes: &processes,
                slack_capture_active: true,
                starts: &processes,
                switched: None,
            };
            assert_eq!(poll.store_only().is_some(), known);
        }
    }

    // [MTG-277][MTG-278]
    #[test]
    fn only_the_regular_log_can_supply_a_previous_exit_at_startup() {
        for last in ["SURVEY", "STARTED"] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            let state = format!("huddleState {last},");
            for store in [REGULAR, STORE] {
                s.write(
                    store,
                    &[
                        ("huddleState STARTED,", 10),
                        ("sh_room_join,", 11),
                        ("sh_room_leave,", 30),
                        ("huddleState NOT_STARTED,", 31),
                        (&state, 32),
                    ],
                );
            }
            s.now = 40;
            s.to(42);
            assert_eq!(s.slack.logs.len(), 2);
            for log in &s.slack.logs {
                assert_eq!(
                    log.startup_end,
                    log.package().is_none().then_some(s.base_ms + 31_000)
                );
            }
            s.write(REGULAR, &[("huddleState NOT_STARTED,", 44)]);
            s.to(46);
            assert!(s.slack.logs.iter().all(|log| log.startup_end.is_none()));
        }
    }

    // [MTG-278]
    #[test]
    fn a_survey_after_an_earlier_leave_does_not_end_a_later_join() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(
            REGULAR,
            &[
                ("huddleState STARTED,", 10),
                ("sh_room_join,", 11),
                ("huddleState NOT_STARTED,", 25),
                ("sh_room_leave,", 25),
                ("huddleState SURVEY,", 103),
            ],
        );
        s.write(
            STORE,
            &[
                ("huddleState STARTED,", 34),
                ("sh_room_join,", 35),
                ("huddleState NOT_STARTED,", 60),
                ("huddleState STARTED,", 80),
                ("sh_room_join,", 81),
            ],
        );
        modify_at(&s, REGULAR, 103);
        modify_at(&s, STORE, 106);
        s.now = 130;
        s.to(200);
        assert_eq!(s.events, [(136, true)]);
    }

    // [MTG-277][MTG-281]
    #[test]
    fn startup_compares_the_join_with_both_exit_times() {
        for (rejoin, exit, started) in [
            (79, 103, false),
            (80, 103, false),
            (81, 103, false),
            (79, 79, true),
            (79, 78, true),
        ] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 11),
                    ("sh_room_leave,", exit),
                    ("huddleState SURVEY,", exit),
                ],
            );
            s.write(
                STORE,
                &[
                    ("huddleState STARTED,", 30),
                    ("sh_room_join,", 31),
                    ("huddleState NOT_STARTED,", 60),
                    ("huddleState STARTED,", rejoin),
                    ("sh_room_join,", rejoin + 1),
                ],
            );
            modify_at(&s, REGULAR, exit);
            modify_at(&s, STORE, 106);
            s.now = 110;
            s.to(150);
            assert_eq!(s.events, if started { vec![(116, true)] } else { vec![] });
        }
    }

    // [MTG-277][MTG-281]
    #[test]
    fn the_startup_exit_applies_only_to_the_first_read_of_each_log() {
        for startup in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(REGULAR, &[]);
            s.write(STORE, &[("huddleState NOT_STARTED,", 60)]);
            s.now = 110;
            if !startup {
                s.to(112);
            }
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 11),
                    ("huddleState NOT_STARTED,", 103),
                ],
            );
            s.to(114);
            let regular = s.slack.logs.iter().find(|l| l.package().is_none()).unwrap();
            assert_eq!(regular.startup_end.is_some(), startup);
            s.write(
                STORE,
                &[("huddleState STARTED,", 61), ("sh_room_join,", 62)],
            );
            s.to(130);
            assert_eq!(s.events, [(120, true)]);
        }
    }

    #[test]
    fn the_capture_must_outlast_the_microphone_to_be_pending() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(38);
        assert!(!s.slack.lingering_capture);
        s.mic = false;
        s.capture_only = true;
        s.to(40);
        assert!(s.slack.lingering_capture);
        s.capture_only = false;
        s.to(42);
        assert!(!s.slack.lingering_capture);
    }

    #[test]
    fn the_store_exit_is_retained_only_until_the_next_state() {
        for capture in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(96);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(98);
            s.capture_only = capture;
            s.leave(REGULAR);
            s.to(100);
            let regular = s.slack.logs.iter().find(|l| l.package().is_none()).unwrap();
            assert_eq!(regular.store_end, capture);
            s.write(REGULAR, &[("huddleState STARTED,", 101)]);
            s.to(102);
            assert!(s.slack.logs.iter().all(|l| !l.store_end));
        }
    }

    /// 参加の終わりを反映した後にマイクの使用が始まった回は、起動時刻を読めなくても、新しい参加を候補にする。
    // [MTG-243][MTG-133]
    #[test]
    fn only_resumed_mic_use_carries_the_start_across_a_store_end() {
        for mic in [true, false] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(96);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(98);
            s.capture_only = true;
            s.mic = false;
            regular_rows(&s, 99_000, &["sh_room_join,", "huddleState NOT_STARTED,"]);
            s.to(128);
            s.running[0].1 = None;
            s.join(REGULAR, mic);
            s.to(130);
            assert_eq!(s.slack.view().slack_running_before_join, mic);
        }
    }

    // [MTG-050][MTG-281]
    #[test]
    fn a_later_regular_end_prevents_restart_even_if_a_join_mentions_started() {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.write(
            REGULAR,
            &[
                ("sh_room_join, huddleState STARTED,", 10),
                ("huddleState NOT_STARTED,", 103),
            ],
        );
        s.write(
            STORE,
            &[
                ("huddleState NOT_STARTED,", 60),
                ("huddleState STARTED,", 61),
                ("sh_room_join,", 62),
            ],
        );
        modify_at(&s, REGULAR, 103);
        modify_at(&s, STORE, 106);
        s.now = 110;
        s.to(150);
        assert!(s.events.is_empty());
    }

    // [MTG-050]
    #[test]
    fn a_join_mentioning_started_does_not_set_the_huddle_state() {
        let mut s = Installs::running(&[REGULAR]);
        s.write(REGULAR, &[("sh_room_join, huddleState STARTED,", 10)]);
        s.to(20);
        let log = regular_state(&s);
        assert_eq!(log.join_at_ms, Some(s.base_ms + 10_000));
        assert!(log.huddle_state.is_none());
    }

    // [MTG-263]
    #[test]
    fn a_deferred_end_respects_current_mic_use_and_the_previous_capture() {
        for (both, lingering, mic) in [
            (false, true, false),
            (false, true, true),
            (false, false, false),
            (true, true, false),
        ] {
            let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(18);
            s.join(REGULAR, true);
            s.to(24);
            s.write(STORE, &[]);
            s.to(32);
            s.mic = !lingering;
            s.capture_only = lingering;
            s.write(STORE, &[("huddleState NOT_STARTED,", 33)]);
            s.to(38);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(44);
            s.write(REGULAR, &[("sh_room_join,", 45)]);
            let processes: Vec<_> = s
                .running
                .iter()
                .map(|(exe, _)| SlackProcess::from_image_path(*exe, Some(s.base_ms - 100_000)))
                .collect();
            s.slack
                .poll_with_processes(s.base_ms + 46_000, mic, &processes, false);
            let r = s.slack.logs.iter().find(|l| l.package().is_none()).unwrap();
            assert_eq!(r.join_at_ms.is_some(), mic || lingering && !both);
            assert_eq!(
                r.huddle_state.as_deref(),
                Some(if mic { "STARTED" } else { "NOT_STARTED" })
            );
        }
    }

    // [MTG-263][MTG-272]
    #[test]
    fn a_pending_store_exit_cannot_erase_a_join_while_capture_continues() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(96);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(98);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 99)]);
        s.to(100);
        s.mic = false;
        s.capture_only = true;
        let process = s.running[0];
        s.running[0].0 = None;
        s.to(102);
        s.running[0] = process;
        fs::rename(path.with_extension("kept"), path).unwrap();
        s.write(STORE, &[("huddleState STARTED,", 103)]);
        s.to(150);
        assert_eq!(s.events, [(26, true)]);
    }

    // [MTG-281]
    #[test]
    fn an_earlier_or_simultaneous_regular_exit_keeps_the_store_rejoin_local() {
        for exit in [78, 79] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 11),
                    ("huddleState NOT_STARTED,", exit),
                ],
            );
            s.write(
                STORE,
                &[
                    ("huddleState NOT_STARTED,", 60),
                    ("huddleState STARTED,", 79),
                    ("sh_room_join,", 80),
                ],
            );
            modify_at(&s, REGULAR, exit);
            modify_at(&s, STORE, 106);
            s.now = 110;
            s.to(130);
            let store = s.slack.logs.iter().find(|l| l.package().is_some()).unwrap();
            assert!(store.local_state);
            assert_eq!(s.events, [(116, true)]);
        }
    }

    #[test]
    fn a_dedicated_end_is_discarded_only_for_a_confirmed_store_rejoin() {
        for (both, rejoin) in [(false, false), (false, true), (true, true)] {
            let mut s = both_logs(if both { &[REGULAR, STORE] } else { &[STORE] });
            s.capture = true;
            s.capture_only = !both;
            s.leave(STORE);
            s.to(30);
            s.join(STORE, false);
            s.to(80);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(82);
            regular_rows(&s, 83_000, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
            if rejoin {
                regular_rows(&s, 83_500, &["sh_room_join,", "huddleState STARTED,"]);
            }
            s.to(86);
            let store = s.slack.logs.iter().find(|l| l.package().is_some()).unwrap();
            assert_eq!(store.ended.is_none(), rejoin && !both);
        }
    }

    // [MTG-259]
    #[test]
    fn the_confirmed_store_end_does_not_override_mic_use_or_a_later_store_launch() {
        for rejoin in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(96);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(98);
            s.capture_only = true;
            s.leave(REGULAR);
            if rejoin {
                regular_rows(&s, 99_100, &["sh_room_join,", "huddleState STARTED,"]);
            }
            s.to(102);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(110);
            if rejoin {
                s.running[0].1 = Some(111);
            } else {
                s.mic = true;
            }
            s.to(112);
            let r = s.slack.logs.iter().find(|l| l.package().is_none()).unwrap();
            assert!(!r.slack_running_before_huddle_state);
        }
    }

    // [MTG-243]
    #[test]
    fn mic_use_cannot_resume_an_ordinary_join_after_a_local_exit() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, false);
        s.to(60);
        s.write(STORE, &[("huddleState NOT_STARTED,", 61)]);
        s.to(90);
        s.running[0].1 = None;
        s.join(STORE, true);
        s.to(92);
        assert!(!s.slack.view().slack_running_before_join);
    }

    // [MTG-084][MTG-102]
    /// 古い通常版のログだけがある状態でパッケージ版が起動した直後に時計が戻っても、開始時刻が遅れない。
    #[test]
    fn rollback_keeps_slack_launch_grace_within_eight_seconds() {
        let run = |rollback: i64| {
            let mut s = Installs::running(&[]);
            s.write(REGULAR, &[("huddleState NOT_STARTED,", -500)]);
            modify_at(&s, REGULAR, -500);
            s.to(98);
            s.running.push((Some(STORE_EXE), Some(100)));
            s.to(118);
            s.clock_shift -= rollback;
            s.to(128);
            s.mic = true;
            s.to(260);
            s.events
                .iter()
                .find(|(_, started)| *started)
                .map(|(at, _)| *at)
                .expect("録音の開始")
        };
        let baseline = run(0);
        assert_eq!(baseline, 134);
        for rollback in [30, 600] {
            let actual = run(rollback);
            assert!(
                actual.abs_diff(baseline) <= 8,
                "rollback={rollback} baseline={baseline} actual={actual}"
            );
        }
    }

    // [MTG-052][MTG-084]
    /// 参加中にログが消えてから時計が戻っても、ログ消失の猶予と終了時刻が遅れない。
    #[test]
    fn rollback_keeps_missing_log_grace_within_eight_seconds() {
        let run = |rollback: i64| {
            let mut s = Installs::running(&[STORE]);
            s.capture = true;
            s.write(STORE, &[]);
            s.to(20);
            s.join(STORE, true);
            s.to(200);
            fs::remove_file(s.path(STORE)).unwrap();
            s.to(210);
            s.clock_shift -= rollback;
            s.to(258);
            s.mic = false;
            s.to(900);
            s.events
                .iter()
                .find(|(_, started)| !*started)
                .map(|(at, _)| *at)
                .expect("録音の終了")
        };
        let baseline = run(0);
        assert_eq!(baseline, 278);
        for rollback in [30, 600] {
            let actual = run(rollback);
            assert!(
                actual.abs_diff(baseline) <= 8,
                "rollback={rollback} baseline={baseline} actual={actual}"
            );
        }
    }

    // [MTG-084][MTG-089]
    /// ログが見つからない間に時計が戻っても、再検索の間隔と聞くだけの参加の開始時刻が遅れない。
    #[test]
    fn rollback_keeps_search_interval_within_eight_seconds() {
        let run = |rollback: i64| {
            let mut s = Installs::running(&[STORE]);
            s.running[0].1 = Some(-3_600);
            s.now = 38;
            s.to(40);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
            s.to(50);
            s.clock_shift -= rollback;
            s.to(60);
            s.join(STORE, false);
            s.to(750);
            s.events
                .iter()
                .find(|(_, started)| *started)
                .map(|(at, _)| *at)
                .expect("録音の開始")
        };
        let baseline = run(0);
        assert_eq!(baseline, 104);
        for rollback in [30, 600] {
            let actual = run(rollback);
            assert!(
                actual.abs_diff(baseline) <= 8,
                "rollback={rollback} baseline={baseline} actual={actual}"
            );
        }
    }

    // [MTG-084][MTG-117]
    /// 参加の行が無いログでマイクを使い続ける途中で時計が戻っても、60 秒の切り替えが遅れない。
    #[test]
    fn rollback_keeps_mic_fallback_within_eight_seconds() {
        let run = |rollback: i64| {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[("huddleState NOT_STARTED,", -10)]);
            s.to(98);
            s.mic = true;
            s.to(120);
            s.clock_shift -= rollback;
            s.to(820);
            s.events
                .iter()
                .find(|(_, started)| *started)
                .map(|(at, _)| *at)
                .expect("録音の開始")
        };
        let baseline = run(0);
        assert_eq!(baseline, 164);
        for rollback in [30, 600] {
            let actual = run(rollback);
            assert!(
                actual.abs_diff(baseline) <= 8,
                "rollback={rollback} baseline={baseline} actual={actual}"
            );
        }
    }

    // [MTG-224][MTG-084][MTG-007]
    /// 状態の行を読めず参加の直後に時計が戻っても、開始の確定後は他者の退出で録音が途切れない。
    #[test]
    fn rollback_before_start_confirmation_keeps_huddle_across_peer_leave() {
        for rollback in [30, 600] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[("sh_room_join,", 0)]);
            s.to(98);
            s.mic = true;
            s.to(102);
            s.clock_shift -= rollback;
            s.to(106);
            s.write(REGULAR, &[("sh_room_leave,", s.wall())]);
            s.to(140);
            s.mic = false;
            s.to(180);
            assert_eq!(s.events, [(104, true), (160, false)], "rollback={rollback}");
        }
    }

    // [MTG-230]
    /// 時計が戻った直後の短い消失中に通常版の場所で聞くだけで参加しても、戻る前の退出で途切れない。
    #[test]
    fn listening_join_after_clock_rollback_and_short_gap_survives_previous_exit() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.write(
            STORE,
            &[("huddleState STARTED,", 20), ("sh_room_join,", 20)],
        );
        s.mic = true;
        s.to(90);
        s.leave(STORE);
        s.to(92);
        s.clock_shift -= 41;
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.unread_capture = Some(false);
        let at = s.wall() * 1_000 + 600;
        regular_rows(&s, at, &["huddleState STARTED,", "sh_room_join,"]);
        s.to(94);
        fs::rename(path.with_extension("kept"), &path).unwrap();
        s.unread_capture = None;
        s.to(240);
        assert_eq!(s.events, [(26, true)]);
    }

    // [MTG-084][MTG-260][MTG-263]
    /// 時計が戻る前に保留した終了は、時計が戻った後も戻る前の参加に反映される。
    #[test]
    fn deferred_exit_before_rollback_still_ends_prior_join() {
        let mut s = both_logs(&[REGULAR, STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(88);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(90);
        s.mic = false;
        s.capture_only = true;
        s.leave(REGULAR);
        s.to(92);
        fs::rename(path.with_extension("kept"), &path).unwrap();
        s.to(94);
        s.clock_shift -= 41;
        s.to(110);
        assert_eq!(s.events, [(26, true)]);
        s.capture_only = false;
        s.to(160);
        assert_eq!(s.events, [(26, true), (130, false)]);
    }

    // [MTG-084][MTG-230]
    /// 時計が戻った後に退出を記録せずに Slack を再起動しても、未参加で開始せず録音も止まる。
    #[test]
    fn silent_slack_restart_after_clock_rollback_does_not_start_or_continue_recording() {
        // 開始確定前の再起動。
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(22);
        s.clock_shift -= 30;
        s.to(24);
        s.mic = false;
        s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
        s.to(80);
        assert!(s.events.is_empty(), "{:?}", s.events);

        // 録音開始後の再起動（30 秒戻り、3 秒×3 回戻り）。
        for steps in [vec![30], vec![3, 3, 3]] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(26);
            for back in &steps {
                s.clock_shift -= *back;
                s.to(s.now + 2);
            }
            let last_joined = s.now;
            s.mic = false;
            s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
            s.to(last_joined + 40);
            assert_eq!(
                s.events,
                [(26, true), (last_joined + 20, false)],
                "{steps:?}"
            );
        }
    }

    // [MTG-084][MTG-230]
    /// 時計が戻った後に別のログへ退出や再起動が書かれても、最後の参加確認から 20 秒で止まる。
    #[test]
    fn other_log_exit_and_restart_after_clock_rollback_stop_recording() {
        for restart_slack in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(26);
            let path = s.path(STORE);
            if restart_slack {
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(28);
                s.clock_shift -= 30;
                s.to(30);
                s.mic = false;
                s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
                s.write(REGULAR, &[("huddleState NOT_STARTED,", s.wall())]);
            } else {
                s.clock_shift -= 30;
                s.to(28);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(30);
                s.leave(REGULAR);
            }
            s.to(32);
            fs::rename(path.with_extension("kept"), &path).unwrap();
            s.to(80);
            assert_eq!(
                s.events,
                [(26, true), (50, false)],
                "restart_slack={restart_slack}"
            );
        }
    }

    // [MTG-271][MTG-285][MTG-292]
    /// ログ消失中の再起動後に通常版の場所で退出したら、復帰した専用ログの古い参加で録音しない。
    #[test]
    fn restart_in_gap_ends_old_store_join_after_regular_exit() {
        for wait_before_leave in [0, 4] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            let path = s.path(STORE);
            let kept = path.with_extension("kept");
            fs::rename(&path, &kept).unwrap();
            s.to(22);
            s.join(REGULAR, true);
            s.to(24);
            fs::rename(&kept, &path).unwrap();
            s.to(26);
            s.leave(STORE);
            s.to(28);
            s.join(STORE, true);
            s.to(30);
            fs::rename(&path, &kept).unwrap();
            s.to(32);
            s.restart_app();
            s.to(34 + wait_before_leave);
            s.leave(REGULAR);
            s.to(36 + wait_before_leave);
            fs::rename(&kept, &path).unwrap();
            s.to(100);
            if wait_before_leave == 0 {
                assert!(s.events.is_empty(), "{:?}", s.events);
            } else {
                assert_eq!(s.events, [(38, true), (58, false)]);
            }
        }

        // ログ消失中に再起動した後に復帰し、録音セッションを残して退出しても遅延しない。
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(22);
        s.join(REGULAR, true);
        s.to(24);
        s.restart_app();
        s.to(26);
        fs::rename(&kept, &path).unwrap();
        s.to(30);
        s.capture_only = true;
        s.leave(STORE);
        s.to(32);
        s.capture_only = false;
        s.to(70);
        assert_eq!(s.events, [(30, true), (50, false)]);
    }

    // [MTG-290]
    /// ログ消失中に参加したまま再起動したときは、録音が再開する。
    #[test]
    fn restart_in_gap_resumes_active_huddle() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(22);
        s.join(REGULAR, true);
        s.to(26);
        s.restart_app();
        s.to(40);
        s.leave(REGULAR);
        s.to(70);
        assert_eq!(s.events, [(32, true), (60, false)]);
    }

    // [MTG-246]
    /// 再検索中に専用ログへ行が書かれ再び消えても、復帰後に通常版の場所の参加が続く。
    #[test]
    fn second_gap_during_search_keeps_regular_join_after_restore() {
        for real_wait in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            let path = s.path(STORE);
            let kept = path.with_extension("kept");
            fs::rename(&path, &kept).unwrap();
            if real_wait {
                s.to(42);
            } else {
                s.clock_shift += 30;
                s.to(24);
            }
            fs::rename(&kept, &path).unwrap();
            s.to(s.now + 2);
            s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
            s.write(STORE, &[("huddleState NOT_STARTED,", s.wall())]);
            s.to(s.now + 2);
            fs::rename(&path, &kept).unwrap();
            s.to(s.now + 2);
            let joined_at = s.now + 2;
            s.join(REGULAR, true);
            s.to(joined_at + 4);
            fs::rename(&kept, &path).unwrap();
            s.to(joined_at + 40);
            assert_eq!(s.events, [(joined_at + 4, true)], "real_wait={real_wait}");
        }
    }

    // [MTG-248]
    /// 2 回目のログ消失中の他者の参加やマイク停止でも、参加中の録音が途切れない。
    #[test]
    fn peer_rejoin_and_second_gap_without_mic_keep_recording() {
        // 1 回目の消失で他者が退出し、2 回目の消失で状態行なしに他者が参加する。
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(22);
        s.join(REGULAR, true);
        s.to(24);
        s.write(REGULAR, &[("sh_room_leave,", s.wall())]);
        s.to(26);
        fs::rename(&kept, &path).unwrap();
        s.to(28);
        fs::rename(&path, &kept).unwrap();
        s.to(30);
        s.write(REGULAR, &[("sh_room_join,", s.wall())]);
        s.to(32);
        fs::rename(&kept, &path).unwrap();
        s.to(70);
        assert_eq!(s.events, [(28, true)]);

        // 2 回目の消失中にマイクを切り、時計を進める場合と 20 秒待つ場合の両方で録音を守る。
        for real_wait in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            let path = s.path(STORE);
            let kept = path.with_extension("kept");
            fs::rename(&path, &kept).unwrap();
            s.to(22);
            s.join(REGULAR, true);
            s.to(24);
            fs::rename(&kept, &path).unwrap();
            s.to(26);
            fs::rename(&path, &kept).unwrap();
            s.to(28);
            s.mic = false;
            s.capture_only = true;
            if real_wait {
                s.to(80);
            } else {
                s.clock_shift += 30;
                s.to(60);
            }
            assert_eq!(s.events, [(28, true)], "real_wait={real_wait}");
        }
    }

    // [MTG-230][MTG-234][MTG-084][MTG-102]
    /// 起動前の時計の戻りで未来に写った Slack の起動時刻は、時計が進んだ後の参加と起動猶予で回復する。
    #[test]
    fn future_launch_recovers_after_rollback_and_restart() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
        s.to(22);
        s.clock_shift -= 30;
        s.to(24);
        s.restart_app();
        s.to(26);
        s.clock_shift += 30;
        s.to(28);
        s.join(STORE, true);
        s.to(40);
        assert_eq!(s.events, [(34, true)]);

        // 起動直後の猶予も、時計が戻った分だけ延びず 20 秒で切り替わる。
        let mut s = Installs::running(&[STORE]);
        s.write(REGULAR, &[]);
        set_mtime_secs(&s.path(REGULAR), 10);
        s.running = vec![(Some(STORE_EXE), Some(20))];
        s.now = 20;
        s.to(22);
        s.clock_shift -= 600;
        s.to(24);
        s.restart_app();
        s.to(26);
        assert_eq!(s.slack.mode, SlackMode::Log);
        s.clock_shift += 600;
        s.to(46);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
    }

    // [MTG-251][MTG-271]
    /// 起動時に専用ログが無い状態が続いた後の参加は、復帰した専用ログの古い先頭行で分割されない。
    #[test]
    fn startup_gap_tracks_last_absent_before_restore() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.write(STORE, &[("huddleState NOT_STARTED,", 10)]);
        s.to(22);
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(24);
        s.restart_app();
        s.to(32);
        s.join(REGULAR, true);
        s.to(36);
        fs::rename(&kept, &path).unwrap();
        s.to(70);
        assert_eq!(s.events, [(38, true)]);
    }

    // [MTG-235]
    /// 消失した専用ログが時計の戻り後に復帰しても、既読の行が新しい区間に写らない。
    #[test]
    fn removed_file_returning_after_rollback_keeps_earlier_epoch() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(26);
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(30);
        s.mic = false;
        s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
        s.to(76);
        s.clock_shift -= 58;
        s.to(78);
        fs::rename(&kept, &path).unwrap();
        s.to(120);
        assert_eq!(s.events, [(26, true), (50, false)]);
    }

    // [MTG-254]
    /// 起動前の時計の戻りで未来に写った専用ログの参加は、起動後の通常版の終了で終わる。
    #[test]
    fn live_regular_exit_ends_pre_startup_future_store_huddle() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.write(
            STORE,
            &[("huddleState STARTED,", 20), ("sh_room_join,", 20)],
        );
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.clock_shift -= 40;
        s.now = 24;
        s.restart_app();
        s.to(26);
        s.join(REGULAR, true);
        s.to(32);
        s.leave(REGULAR);
        s.to(34);
        fs::rename(&kept, &path).unwrap();
        s.to(80);
        assert_eq!(s.events, [(32, true), (52, false)]);
    }

    // [MTG-256]
    /// 起動前の時計の戻りで未来に写った専用ログの終了は、起動後の通常版の参加を終了しない。
    #[test]
    fn pre_startup_future_ended_state_does_not_end_live_join() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.join(STORE, true);
        s.to(26);
        s.leave(STORE);
        s.to(28);
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(30);
        s.clock_shift -= 600;
        s.to(32);
        s.restart_app();
        s.to(34);
        s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
        s.to(36);
        s.join(REGULAR, true);
        s.to(38);
        s.mic = false;
        s.capture_only = true;
        s.to(40);
        fs::rename(&kept, &path).unwrap();
        s.to(70);
        assert_eq!(s.events, [(42, true)]);
    }

    // [MTG-290]
    /// 起動前の時計の戻りで未来に写った共有の参加は、音声使用で再開した後に復帰後の別版の再起動で途切れず、本人の再起動では止まる。
    #[test]
    fn pre_startup_future_regular_huddle_survives_restore_and_regular_restart() {
        // 通常版が再起動しても、音声使用で再開した Store 版の共有の参加は継続する。
        // マイクも録音セッションも未使用なら、専用ログ消失中の起動後に再開しない。
        for capture_only in [false, true] {
            let mut s = both_logs(&[REGULAR, STORE]);
            s.capture = true;
            let path = s.path(STORE);
            let kept = path.with_extension("kept");
            fs::rename(&path, &kept).unwrap();
            s.to(22);
            s.join(REGULAR, false);
            s.capture_only = capture_only;
            s.to(26);
            s.clock_shift -= 30;
            s.to(28);
            s.restart_app();
            s.to(34);
            fs::rename(&kept, &path).unwrap();
            s.to(38);
            s.running[0].1 = Some(s.wall());
            s.to(70);
            if capture_only {
                assert_eq!(s.events, [(34, true)]);
            } else {
                assert!(s.events.is_empty(), "{:?}", s.events);
            }
        }

        // 一方で、Store 版が起動後に再起動すれば、起動前の共有の参加は終了する。
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.to(22);
        s.join(REGULAR, true);
        s.to(24);
        s.clock_shift -= 600;
        s.to(26);
        s.restart_app();
        s.to(28);
        fs::rename(&kept, &path).unwrap();
        s.to(30);
        s.mic = false;
        s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
        s.to(60);
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    // [MTG-234]
    /// 前世代を含む初回読み取りでは、前の行が時計の戻り後の区間へ飛び越えない。
    #[test]
    fn rotated_first_read_caps_earlier_line_epoch_after_rollback() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.write(
            STORE,
            &[("huddleState STARTED,", 35), ("sh_room_join,", 35)],
        );
        let path = s.path(STORE);
        let rotated = path.with_file_name(ROTATED_FILE_NAME);
        fs::rename(&path, &rotated).unwrap();
        s.write(STORE, &[("sh_room_join,", 47)]);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.write(
            REGULAR,
            &[("sh_room_leave,", 53), ("huddleState NOT_STARTED,", 53)],
        );
        s.now = 54;
        s.restart_app();
        s.to(64);
        s.clock_shift -= 30;
        fs::rename(&kept, &path).unwrap();
        s.to(100);
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    // [MTG-214][MTG-231]
    /// 時計が変わらない単一の区間では、Slack の起動と同じ時刻の参加は無効で、1 ミリ秒後なら録音が始まる。
    #[test]
    fn join_at_exact_slack_launch_boundary_without_rollback() {
        for (offset_ms, started) in [(0i64, false), (1, true)] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            let launch_ms = s.base_ms + 20_000;
            s.running = vec![(Some(STORE_EXE), Some(20))];
            s.to(22);
            let at = launch_ms + offset_ms;
            let text = format!(
                "{}\n{}\n",
                row_at(&s, at - s.base_ms, "huddleState STARTED,"),
                row_at(&s, at - s.base_ms, "sh_room_join,"),
            );
            let mut file = OpenOptions::new().append(true).open(s.path(STORE)).unwrap();
            io::Write::write_all(&mut file, text.as_bytes()).unwrap();
            s.mic = true;
            s.to(34);
            assert_eq!(
                s.events.iter().any(|(_, on)| *on),
                started,
                "offset_ms={offset_ms} events={:?}",
                s.events
            );
        }
    }

    // [MTG-230]
    /// Slack の起動後に時計が 30 秒戻っても、その後の参加と他者の参加で録音が途切れない。
    #[test]
    fn peer_join_after_slack_restart_and_clock_rollback_keeps_recording() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.running = vec![(Some(STORE_EXE), Some(20))];
        s.to(22);
        s.join(STORE, true);
        s.to(30);
        s.clock_shift -= 30;
        s.to(32);
        s.write(
            STORE,
            &[
                ("huddleState STARTED,", s.wall()),
                ("sh_room_join,", s.wall()),
            ],
        );
        s.to(70);
        assert_eq!(s.events, [(28, true)]);
    }

    // [MTG-234]
    /// 消失していた専用ログが時計の戻り後に復帰しても、ファイルが無かった区間へ古い参加が写らない。
    #[test]
    fn returning_dedicated_log_skips_absent_window_after_rollback() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.write(
            STORE,
            &[("huddleState STARTED,", 14), ("sh_room_join,", 14)],
        );
        let path = s.path(STORE);
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 26)]);
        s.now = 36;
        s.restart_app();
        s.to(42);
        s.running = vec![(Some(STORE_EXE), Some(43))];
        s.to(44);
        s.clock_shift -= 30;
        s.to(50);
        fs::rename(&kept, &path).unwrap();
        s.to(80);
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    // [MTG-238]
    #[test]
    fn process_recovery_after_rollback() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.running = vec![(Some(STORE_EXE), Some(21))];
        s.to(24);
        s.join(STORE, true);
        s.to(40);
        s.clock_shift -= 30;
        s.to(48);
        s.running.clear();
        s.to(50);
        s.running.push((Some(STORE_EXE), Some(21)));
        s.to(100);

        assert_eq!(s.events, [(30, true)]);
    }

    // [MTG-232]
    #[test]
    fn join_written_during_poll() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        s.running = vec![(Some(STORE_EXE), Some(21))];
        s.to(28);
        s.mic = true;
        s.write(
            STORE,
            &[("huddleState STARTED,", 31), ("sh_room_join,", 31)],
        );
        s.to(110);

        assert_eq!(s.events, [(34, true)]);
    }

    // [MTG-214][MTG-231]
    #[test]
    fn launch_boundary_with_clock_skew() {
        for skew in [-1, 0, 1] {
            for diff in [0, 1] {
                let mut s = both_logs(&[STORE]);
                let m = s.base_ms;
                let ps = [SlackProcess::from_image_path(
                    Some(STORE_EXE),
                    Some(m + 21_000),
                )];
                s.slack.poll_with_processes_live(
                    crate::time::Moment::simulated(m + 22_000, m + 22_000),
                    false,
                    &ps,
                    false,
                );
                for row in ["huddleState STARTED,", "sh_room_join,"] {
                    let line = row_at(&s, 21_000 + diff, row);
                    append(&s, STORE, LOG_FILE_NAME, &(line + "\n"));
                }
                let v = s
                    .slack
                    .poll_with_processes_live(
                        crate::time::Moment::simulated(m + 24_000, m + 24_000 + skew),
                        true,
                        &ps,
                        true,
                    )
                    .view;
                assert_eq!(
                    v.in_huddle_with_capture(true),
                    diff > 0,
                    "skew={skew} diff={diff}"
                );
            }
        }
    }

    // [MTG-084][MTG-246][MTG-247]
    #[test]
    fn shared_state_written_during_poll() {
        for change in [0, 30] {
            for offset in [0, 1, 80, 500, 501, 1000] {
                for join in [true, false] {
                    let mut s = both_logs(&[STORE]);
                    s.capture = true;
                    s.running = vec![(Some(STORE_EXE), Some(21))];
                    s.to(24);
                    if !join {
                        s.join(STORE, false);
                    }
                    s.to(54);
                    s.clock_shift -= change;
                    s.to(60);
                    let path = s.path(STORE);
                    fs::rename(&path, path.with_extension("kept")).unwrap();
                    s.to(62);
                    let at = (64 - change) * 1000 + offset;
                    if join {
                        regular_rows(&s, at, &["huddleState STARTED,", "sh_room_join,"]);
                    } else {
                        regular_rows(&s, at, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
                    }
                    s.to(74);
                    fs::rename(path.with_extension("kept"), &path).unwrap();
                    s.to(120);
                    let expected: &[(i64, bool)] = if join {
                        &[(68, true)]
                    } else {
                        &[(30, true), (82, false)]
                    };
                    assert_eq!(
                        s.events, expected,
                        "change={change} offset={offset} join={join}"
                    );
                }
            }
        }
    }

    // [MTG-232]
    #[test]
    fn wall_clock_caps_the_read_without_moving_the_launch() {
        let mut w = SlackWatcher::system();
        w.record_clock(Moment::simulated(30_000, 0));
        w.record_clock(Moment::simulated(4_000, 4_000));
        for ticks in [4_079, 4_080, 4_081] {
            let limit = w.read_limit(Moment::simulated(4_080, ticks));
            assert_eq!(limit, 4_080);
            assert_eq!(
                w.to_ticks_with_cap(4_080, None, None, None, Some(limit)).0,
                4_080
            );
            assert_eq!(
                w.to_ticks_with_cap(4_081, None, None, None, Some(limit)).0,
                -25_919
            );
        }
    }

    // [MTG-232]
    #[test]
    fn new_shared_file_at_read_completion() {
        check_read_completion(true, 0);
        check_read_completion(true, 1);
    }

    // [MTG-232]
    #[test]
    fn shared_row_at_read_completion_after_rollback() {
        check_read_completion(false, 0);
        check_read_completion(false, 1);
    }

    fn check_read_completion(create: bool, skew: i64) {
        for join in [true, false] {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[]);
            if !create {
                s.write(REGULAR, &[]);
            }
            s.to(20);
            s.capture = true;
            s.running = vec![(Some(STORE_EXE), Some(21))];
            s.to(24);
            if !join {
                s.join(STORE, false);
            }
            s.to(54);
            s.clock_shift -= 30;
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(62);
            let rows = if join {
                ["huddleState STARTED,", "sh_room_join,"]
            } else {
                ["huddleState NOT_STARTED,", "sh_room_leave,"]
            };
            for row in rows {
                regular_rows(&s, 34_080, &[row]);
            }
            s.read_delay = Some((80, 80 - skew));
            s.to(74);
            fs::rename(path.with_extension("kept"), &path).unwrap();
            s.to(120);
            let expected: &[(i64, bool)] = if join {
                &[(68, true)]
            } else {
                &[(30, true), (82, false)]
            };
            assert_eq!(
                s.events, expected,
                "create={create} skew={skew} join={join}"
            );
        }
    }

    /// Slack がログを開いたままでも読む。前回の続きから最後の改行までを読み、途中の行は次の回に読む。
    // [MTG-051]
    #[test]
    fn a_log_kept_open_by_slack_is_read_up_to_the_last_newline() {
        use std::io::Write;

        let folder = dir();
        let path = folder.path().join(LOG_FILE_NAME);
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_APPEND_DATA};
            // 書き込みと削除の権限で開いたハンドルがある間は、同じ共有を許さないと開けない。
            options.access_mode(FILE_APPEND_DATA | DELETE);
        }
        let mut writer = options.open(&path).unwrap();
        writer.write_all(started_join_lines().as_bytes()).unwrap();
        writer.flush().unwrap();
        let mut slack = watcher(folder.path());
        let first = slack.poll(0, false, Some(0));
        assert_eq!(first.view.mode, SlackMode::Log);
        assert_eq!(first.view.room.unwrap().kind, SlackLineKind::Join);

        let leave = leave_line();
        let (head, tail) = leave.split_at(leave.len() - 5);
        writer.write_all(head.as_bytes()).unwrap();
        writer.flush().unwrap();
        let partial = slack.poll(2_000, false, Some(0));
        assert_eq!(partial.view.mode, SlackMode::Log);
        assert_eq!(
            partial.view.room.unwrap().kind,
            SlackLineKind::Join,
            "改行の無い行を読んでいる"
        );
        writer.write_all(tail.as_bytes()).unwrap();
        writer.flush().unwrap();
        let complete = slack.poll(4_000, false, Some(0));
        assert_eq!(complete.view.room.unwrap().kind, SlackLineKind::Leave);
    }

    /// マイクを切った回に専用ログが戻ったら、その回のうちにログを読み、参加中なら会議を続ける。
    // [MTG-090]
    #[test]
    fn the_poll_that_ends_the_mic_reads_the_returned_dedicated_log_first() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(20);
        s.capture = true;
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("kept")).unwrap();
        s.to(50);
        s.mic = true;
        s.to(80);
        assert_eq!(s.events, [(56, true)]);
        fs::rename(path.with_extension("kept"), &path).unwrap();
        s.join(STORE, false);
        s.to(82);
        assert_eq!(s.slack.mode, SlackMode::Log);
        assert_eq!(
            s.slack.view().room.unwrap().kind,
            SlackLineKind::Join,
            "マイクを切った回に、戻ったログを読んでいない"
        );
        s.to(200);
        assert_eq!(s.events, [(56, true)]);
        s.leave(STORE);
        s.to(260);
        assert_eq!(s.events, [(56, true), (220, false)]);
    }

    /// 専用のログが無い Store 版の起動の直後にマイクを使うと、使っていない通常版のログが残る PC だけ、
    /// 開始が最大 20 秒遅れる。
    // [MTG-099]
    #[test]
    fn an_unused_regular_log_delays_only_the_first_store_huddle() {
        for (unused_log, started) in [(false, 16), (true, 34)] {
            let mut s = Installs::running(&[]);
            if unused_log {
                s.write(REGULAR, &[]);
                set_mtime_secs(&s.path(REGULAR), 10);
            }
            s.to(10);
            s.running.push((Some(STORE_EXE), Some(10)));
            s.mic = true;
            s.to(60);
            assert_eq!(s.events, [(started, true)], "{unused_log}");
        }
    }

    /// ログが見つからない間に始まった会議を続けている間に、時刻の無い行で切り替えても、
    /// 次の参加の行では終わらせず、マイクの使用が終わるまで続ける。
    // [MTG-128]
    #[test]
    fn a_row_without_time_does_not_shorten_a_mic_meeting_started_without_a_log() {
        let mut s = Installs::running(&[REGULAR]);
        s.to(40);
        s.mic = true;
        s.to(50);
        assert_eq!(s.events, [(46, true)]);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 1)]);
        s.to(64);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::MicWhileIdle));
        s.write_without_time(REGULAR, "sh_room_leave");
        s.to(68);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::BadTimestamp));
        s.write(REGULAR, &[("sh_room_join,", 69)]);
        s.to(100);
        assert_eq!(s.slack.mode, SlackMode::Microphone);
        assert_eq!(s.events, [(46, true)]);
        s.mic = false;
        s.to(140);
        assert_eq!(s.slack.mode, SlackMode::Log);
        assert_eq!(s.events, [(46, true), (120, false)]);
    }

    /// 専用ログの消失中に Kiroscribe を起動し直し、マイクで始まった会議も、
    /// マイクと録音セッションの使用が両方終わるまで続ける。
    // [MTG-106]
    #[test]
    fn a_mic_meeting_started_after_a_restart_without_the_dedicated_log_continues_with_capture() {
        let mut s = Installs::running(&[STORE]);
        s.capture = true;
        s.write(STORE, &[]);
        s.to(20);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(40);
        s.restart_app();
        s.mic = true;
        s.to(60);
        assert_eq!(s.events, [(46, true)]);
        s.mic = false;
        s.capture_only = true;
        s.to(120);
        assert_eq!(s.events, [(46, true)]);
        s.capture_only = false;
        s.to(160);
        assert_eq!(s.events, [(46, true), (140, false)]);
    }

    /// 戻った専用ログで本人の退出が分かれば、状態の無い共有の参加の行と、残った録音セッションでは、
    /// 会議を続けず、始めもしない。
    // [MTG-273][MTG-108]
    #[test]
    fn an_own_leave_in_the_returned_log_beats_a_shared_join_and_a_lingering_capture() {
        for shared_join in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(62);
            if shared_join {
                s.write(REGULAR, &[("sh_room_join,", 63)]);
            }
            s.to(90);
            assert_eq!(s.events, [(26, true)], "{shared_join}");
            fs::rename(path.with_extension("kept"), &path).unwrap();
            s.leave(STORE);
            s.capture_only = true;
            s.to(200);
            assert_eq!(s.events, [(26, true), (110, false)], "{shared_join}");
        }
    }

    /// Store 版だけが動き、録音セッションが続く間は、共有のログの退出の行だけでは、
    /// マイクでの判定をやめない。
    // [MTG-107][MTG-133]
    #[test]
    fn a_leave_row_alone_does_not_cancel_the_mic_judgement_while_capture_continues() {
        let mut s = both_logs(&[STORE]);
        s.capture = true;
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(60);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
        s.mic = true;
        s.to(62);
        s.write(REGULAR, &[("sh_room_leave,", 63)]);
        s.to(64);
        assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
        s.to(100);
        assert_eq!(s.events, [(66, true)]);
    }

    // [MTG-090]
    #[test]
    fn confirmed_mic_searches_for_removed_log() {
        for shared in [true, false] {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[]);
            if shared {
                s.write(REGULAR, &[]);
            }
            s.to(20);
            s.capture = true;
            s.lose(STORE, 22);
            s.join(STORE, true);
            s.to(48);
            assert_eq!(s.events, [(48, true)]);
            s.to(50);
            assert!(s.slack.logs.iter().any(|l| l.package().is_some()));
            s.mic = false;
            s.capture_only = true;
            s.to(120);
            assert_eq!(s.events, [(48, true)]);
        }
    }

    // [MTG-286]
    #[test]
    fn historical_exit_orders_future_rows_at_startup() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[("huddleState STARTED,", 1), ("sh_room_join,", 2)]);
        s.write(REGULAR, &[("huddleState NOT_STARTED,", 5)]);
        s.clock_shift = -30;
        s.now = 8;
        s.to(40);
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    // [MTG-233]
    #[test]
    fn initial_shared_state_survives_read_delay() {
        let mut s = Installs::running(&[STORE]);
        s.write(
            STORE,
            &[("huddleState NOT_STARTED,", 5), ("sh_room_join,", 13)],
        );
        s.write(
            REGULAR,
            &[("huddleState STARTED,", 9), ("sh_room_join,", 10)],
        );
        s.now = 14;
        s.capture = true;
        s.mic = true;
        s.read_delay = Some((1, 1));
        s.to(20);
        assert_eq!(s.events, [(20, true)]);
    }

    // [MTG-230][MTG-232]
    #[test]
    fn relaunch_during_poll_after_rollback() {
        for offset in [-1, 0, 1, 80, 501] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.to(24);
            s.join(STORE, false);
            s.to(32);
            s.clock_shift -= 30;
            s.to(36);
            let m = s.base_ms;
            let start = m + 8_000 + offset;
            let ps = [SlackProcess::from_image_path(Some(STORE_EXE), Some(start))];
            for tick in [38_000, 40_000, 42_000, 80_000] {
                let moment = crate::time::Moment::simulated(m + tick - 30_000, m + tick);
                let v = s
                    .slack
                    .poll_with_processes_live(moment, false, &ps, false)
                    .view;
                assert!(
                    !v.in_huddle_with_capture(false),
                    "offset={offset} tick={tick}"
                );
            }
        }
    }

    // [MTG-234]
    #[test]
    fn future_join_at_startup_before_relaunch() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[("huddleState STARTED,", 2), ("sh_room_join,", 2)]);
        s.to(0);
        s.running = vec![(Some(STORE_EXE), Some(1))];
        s.to(30);
        assert!(s.events.is_empty());
    }

    // [MTG-230][MTG-232]
    #[test]
    fn timestamps_at_the_clock_change_and_read_boundaries() {
        let mut w = SlackWatcher::system();
        w.record_clock(Moment::simulated(30_000, 0));
        w.record_clock(Moment::simulated(32_500, 2_000));
        assert_eq!(w.clock_epochs.len(), 1);
        assert_eq!(w.to_ticks(30_001), 1);
        w.record_clock(Moment::simulated(4_000, 4_000));
        let mapped =
            |at, bound, next, absent, read| w.to_ticks_with_cap(at, bound, next, absent, read).0;
        assert_eq!(mapped(4_080, None, None, None, Some(4_080)), 4_080);
        assert_eq!(mapped(4_081, None, None, None, Some(4_080)), -25_919);
        assert_eq!(mapped(2_000, None, None, None, None), 2_000);
        assert_eq!(mapped(1_999, None, None, None, None), -28_001);
        assert_eq!(mapped(3_000, Some(3_000), Some(3_001), None, None), 3_000);
        assert_eq!(mapped(3_000, Some(3_000), Some(2_999), None, None), -27_000);
        assert_eq!(mapped(3_000, Some(2_999), Some(3_000), None, None), -27_000);
        assert_eq!(mapped(32_001, Some(2_000), None, None, None), 2_000);
        let absent = Some((2_500, 3_500));
        for (wall, expected) in [
            (2_500, 2_500),
            (2_501, -27_499),
            (3_500, -26_500),
            (3_501, 3_501),
        ] {
            assert_eq!(mapped(wall, None, None, absent, None), expected);
        }
    }

    // [MTG-238]
    #[test]
    fn process_snapshot_failure_expires_but_confirmed_exit_is_immediate() {
        let mut w = SlackWatcher::system();
        let app = SlackProcess::from_image_path(Some(STORE_EXE), Some(100)).with_pid(48);
        let now = Moment::simulated(1_000, 1_000);
        for (snapshot, elapsed, retained) in [
            (None, 19_999, true),
            (None, 20_000, false),
            (Some(&[][..]), 1, false),
        ] {
            w.poll_snapshot(now, false, Some(std::slice::from_ref(&app)), false, || now);
            w.poll_snapshot(now.offset(elapsed), false, snapshot, false, || {
                now.offset(elapsed)
            });
            assert_eq!(!w.process_ticks.is_empty(), retained);
        }
    }

    #[test]
    fn retained_clock_epochs_and_file_positions_are_bounded() {
        let mut w = SlackWatcher::system();
        for i in 0..65 {
            w.record_clock(Moment::simulated(0, i * 1_000));
        }
        assert_eq!(w.clock_epochs.len(), 64);
        assert_eq!(w.startup_ticks(), 1_000);
        let id = |index| FileId { volume: 1, index };
        for i in 0..33 {
            w.record_file_bound(id(i), 10, 4);
        }
        w.record_file_bound(id(2), 9, 6);
        w.record_file_bound(id(2), 11, 5);
        assert_eq!(w.file_bounds.len(), 32);
        assert_eq!(w.file_bound(id(0)), None);
        assert_eq!(w.file_bound(id(1)), Some((10, 4)));
        assert_eq!(w.file_bound(id(2)), Some((11, 6)));
    }

    // [MTG-233][MTG-096]
    #[test]
    fn previous_and_current_generations_have_independent_offsets() {
        let s = Installs::running(&[STORE]);
        s.write(STORE, &[("sh_room_join,", 2)]);
        let (identity, pos, at) = first_row_with_id(&s.path(STORE)).unwrap();
        assert_eq!(pos, "info: ready\n".len() as u64);
        assert_eq!(at, s.base_ms + 2_000);
        let previous = "前\r\n次\n";
        let mut rows = Rows {
            previous_id: None,
            audio_active: false,
            read_ticks: 0,
            current_offset: 0,
            modified_ms: None,
            moved: true,
            prev_offset: 0,
            prev_bound: Some((5, 1_000)),
            curr_bound: Some((2, 2_000)),
            identity,
            previous: previous.as_bytes().to_vec(),
            current: b"a\nb\nc\n".to_vec(),
        };
        fn parsed(rows: &Rows) -> Vec<(String, bool, Option<i64>, bool)> {
            rows.entries(&[])
                .into_iter()
                .map(|e| (e.line.into_owned(), e.moved, e.bound, e.appended))
                .collect()
        }
        assert_eq!(
            parsed(&rows),
            vec![
                ("前".into(), true, Some(1_000), false),
                ("次".into(), true, None, true),
                ("a".into(), false, Some(2_000), false),
                ("b".into(), false, None, true),
                ("c".into(), false, None, true)
            ]
        );
        let entries = rows.entries(&[(identity, 5)]);
        assert_eq!(
            entries.iter().map(|e| e.initial).collect::<Vec<_>>(),
            [true, false, true, true, false]
        );
        rows.moved = false;
        rows.prev_bound = None;
        assert_eq!(parsed(&rows)[0], ("前".into(), false, None, false));
    }

    #[test]
    fn absence_ends_only_for_the_observed_package() {
        let store = SlackInstall::from_image_path(STORE_EXE);
        let msix = SlackInstall::from_image_path(MSIX_EXE);
        let mut periods = [
            SharedPeriod::open(&store, 100, 100, true),
            SharedPeriod::open(&msix, 50, 150, true),
            SharedPeriod::open(&store, 10, 20, true),
        ];
        periods[2].until_ms = 50;
        let mut gaps = [(store.clone(), 100), (msix, 50)];
        SlackWatcher::update_absent_times(&mut periods, &mut gaps, 200, |p| *p == store);
        assert_eq!(periods[0].absent_window(100), Some((100, 200)));
        assert_eq!(periods[0].absent_window(200), None);
        assert_eq!(periods[1].absent_window(100), Some((100, 150)));
        assert_eq!(periods[2].last_absent_ms, 20);
        assert_eq!(gaps[0].1, 200);
        assert_eq!(gaps[1].1, 50);
        periods[0].gap = false;
        assert_eq!(periods[0].absent_window(100), None);
    }

    // [MTG-234]
    #[test]
    fn pre_startup_and_live_rows_use_their_own_order() {
        assert!(!is_future_tick(1_500, 1_000));
        assert!(is_future_tick(1_501, 1_000));
        for (before, read, after, next_read, expected) in [
            (1_501, 1_000, 1_500, 1_000, false),
            (1_501, 1_000, 1_500, 1_600, true),
            (999, 1_000, 3_000, 1_000, true),
            (1_000, 1_200, 3_000, 1_500, true),
            (1_001, 1_200, 3_000, 1_500, false),
            (1_001, 1_000, 3_000, 1_000, true),
            (3_000, 1_000, 1_000, 1_200, false),
            (3_000, 1_000, 1_001, 1_200, true),
            (3_000, 1_000, 3_000, 1_200, false),
            (3_000, 1_000, 3_001, 1_200, true),
        ] {
            assert_eq!(
                is_later_row(before, Some(read), after, next_read, 1_000),
                expected
            );
        }
    }

    // [MTG-230][MTG-232]
    #[test]
    fn the_clock_can_change_during_process_or_log_reading() {
        for process_read in [false, true] {
            let mut s = both_logs(&[STORE]);
            let base = s.base_ms;
            let at = Moment::simulated(base + 32_000, base + 32_000);
            let changed = Moment::simulated(base + 3_000, base + 33_000);
            let processes = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(base + if process_read { 2_010 } else { 21_000 }),
            )
            .with_pid(5)];
            s.write(STORE, &[("huddleState STARTED,", 3), ("sh_room_join,", 3)]);
            let seen = std::cell::Cell::new(process_read);
            let update = s
                .slack
                .poll_snapshot(at, false, Some(&processes), false, || {
                    if seen.replace(true) {
                        changed
                    } else {
                        at
                    }
                });
            assert!(update.view.in_huddle_with_capture(false));
            assert_eq!(s.slack.shown_log().unwrap().join_ticks, Some(base + 33_000));
            if process_read {
                assert_eq!(
                    s.slack.process_launch_ticks(&processes[0]),
                    Some(base + 32_010)
                );
            }
        }
    }

    // [MTG-267]
    #[test]
    fn shared_state_and_join_must_both_follow_the_launch() {
        let mut w = SlackWatcher::system();
        let package = SlackInstall::from_image_path(STORE_EXE);
        let mut period = SharedPeriod::open(&package, 0, 10, true);
        period.until_ms = 20;
        w.shared_periods.push(period);
        w.shared_periods
            .push(SharedPeriod::open(&package, 30, 40, true));
        let mut log = SlackLog {
            install: Some(SlackInstall::Regular),
            huddle_state: Some("STARTED".into()),
            state_at_ms: Some(10),
            state_ticks: Some(10),
            join_at_ms: Some(11),
            join_ticks: Some(11),
            room: Some(SlackKept {
                kind: SlackLineKind::Join,
                at_text: None,
            }),
            updated_ms: Some(15),
            ..Default::default()
        };
        let package_process = |at| SlackProcess::from_image_path(Some(STORE_EXE), Some(at));
        assert!(w.writes(&package_process(9), &log));
        assert!(!w.writes(&package_process(10), &log));
        for (launch, capture, after) in [(9, true, true), (9, false, false), (10, true, false)] {
            let processes = [
                SlackProcess::from_image_path(Some(REGULAR_EXE), Some(1)),
                package_process(launch),
            ];
            let poll = Poll {
                wall_ms: 40,
                now_ms: 40,
                read_ticks: 40,
                slack_mic: false,
                processes: &processes,
                slack_capture_active: capture,
                starts: &processes,
                switched: None,
            };
            log.room.as_mut().unwrap().kind = SlackLineKind::Leave;
            assert_eq!(w.is_after_split(&log, 20, &poll), after);
            assert!(!w.is_after_split(&log, 19, &poll));
        }
    }

    // [MTG-271]
    #[test]
    fn each_missing_package_has_its_own_search_interval() {
        let s = Installs::running(&[STORE]);
        fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
        let mut w = s.slack;
        let store = SlackProcess::from_image_path(Some(STORE_EXE), Some(1));
        let package = store.install.clone().unwrap();
        w.record_startup_gaps(std::slice::from_ref(&store), 10);
        w.record_startup_gaps(std::slice::from_ref(&store), 12);
        assert_eq!(w.gap_packages.len(), 1);
        assert_eq!(w.gap_packages[0].1, 10);
        w.gap_packages.clear();
        w.shared_periods
            .push(SharedPeriod::open(&package, 10, 12, true));
        w.record_startup_gaps(std::slice::from_ref(&store), 14);
        assert!(w.gap_packages.is_empty());
        w.shared_periods.clear();
        w.logs.push(SlackLog {
            install: Some(package),
            ..Default::default()
        });
        w.record_startup_gaps(&[store], 16);
        assert!(w.gap_packages.is_empty());
    }

    // [MTG-261]
    #[test]
    fn reused_file_identity_does_not_move_a_new_exit_to_the_past() {
        let mut s = split_with_state_rows(false, false, None);
        s.to(100);
        fs::remove_file(s.path(STORE)).unwrap();
        s.to(130);
        s.exit(REGULAR);
        s.join(REGULAR, false);
        modify_at(&s, REGULAR, 130);
        s.to(160);
        s.leave(STORE);
        let (id, _, _) = first_row_with_id(&s.path(STORE)).unwrap();
        s.slack.record_file_bound(id, 64, s.base_ms + 100_000);
        s.to(200);
        assert_eq!(
            s.events,
            [(8, true), (80, false), (136, true), (180, false)]
        );
    }
    // [MTG-216]
    /// 先頭に時刻の無い `huddleState` の行は、未取得とせず、その状態を参加の判定に使う。
    #[test]
    fn a_state_row_without_a_time_is_used_as_the_huddle_state() {
        for (state, capture, events) in [
            ("STARTED", false, vec![(16, true)]),
            ("NOT_STARTED", true, vec![]),
        ] {
            let mut s = Installs::running(&[REGULAR]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(4);
            s.write_without_time(REGULAR, &format!("huddleState {state}"));
            s.to(10);
            s.capture_only = capture;
            s.write(REGULAR, &[("sh_room_join,", 10)]);
            s.to(60);
            assert_eq!(s.events, events, "{state}");
        }
    }

    // [MTG-229]
    /// 状態の行が無く、最後の行がほかの人の参加のときは、ハドルの外の録音で会議が始まり、録音が終わると止まる。
    #[test]
    fn a_recording_after_a_peer_join_without_a_state_starts_and_stops_a_meeting() {
        let mut s = Installs::running(&[REGULAR]);
        s.capture = true;
        s.write(REGULAR, &[("sh_room_join,", 0)]);
        s.to(100);
        assert!(s.events.is_empty());
        s.capture_only = true;
        s.to(150);
        s.capture_only = false;
        s.to(200);
        assert_eq!(s.events, [(106, true), (170, false)]);
    }

    // [MTG-238]
    /// プロセス ID と起動時刻のどちらかが違うプロセスは、別のプロセスとして換算し直す。
    #[test]
    fn a_process_is_identified_by_its_id_and_start_time() {
        let process = |pid, started| {
            SlackProcess::from_image_path(Some(STORE_EXE), Some(started)).with_pid(pid)
        };
        let known = process(48, 1_000);
        for (next, info) in [
            (known.clone(), (1_000, Some(10_000))),
            (process(49, 1_000), (1_000, Some(12_000))),
            (process(48, 11_000), (11_000, Some(12_000))),
        ] {
            let mut w = SlackWatcher::system();
            for (at, app) in [(10_000, &known), (12_000, &next)] {
                let now = Moment::simulated(at, at);
                w.poll_snapshot(now, false, Some(std::slice::from_ref(app)), false, || now);
            }
            assert_eq!(w.process_launch_info(&next), Some(info));
        }
    }

    // [MTG-253]
    /// 専用のログの切り替えの間に通常版の場所に書かれた退出は、次の状態の行まで反映しない。
    /// 切り替えの間の再参加も使わないため、録音が途切れる。
    #[test]
    fn a_leave_or_rejoin_during_a_store_rotation_is_not_used() {
        for rejoin in [false, true] {
            let mut s = both_logs(&[STORE]);
            s.join(STORE, true);
            s.to(60);
            if rejoin {
                s.leave(STORE);
            }
            s.rotate(STORE, STORE);
            s.to(62);
            if rejoin {
                s.join(REGULAR, false);
            } else {
                s.leave(REGULAR);
            }
            s.to(66);
            s.write(STORE, &[]);
            s.to(200);
            s.write(STORE, &[("huddleState NOT_STARTED,", 200)]);
            s.to(240);
            let end = if rejoin { 86 } else { 220 };
            assert_eq!(s.events, [(26, true), (end, false)], "rejoin={rejoin}");
        }
    }

    // [MTG-276]
    /// 共有ログで参加し、専用ログの作成後か復帰後に退出の行だけが書かれても、録音が続く。
    #[test]
    fn a_leave_without_a_state_row_in_the_store_log_does_not_end_a_shared_huddle() {
        for restored in [false, true] {
            let mut s = Installs::running(&[STORE]);
            s.write(REGULAR, &[]);
            if restored {
                s.write(STORE, &[]);
                s.to(10);
                fs::remove_file(s.path(STORE)).unwrap();
            }
            s.to(40);
            s.join(REGULAR, false);
            s.to(60);
            s.write(STORE, &[]);
            s.to(100);
            s.write(STORE, &[("sh_room_leave,", 100)]);
            s.to(300);
            assert_eq!(s.events, [(46, true)], "restored={restored}");
        }
    }

    // [MTG-269]
    /// 専用のログを初めて読んだ回の参加と退出の行は、参加の判定に使う。次の回からの行は使わない。
    #[test]
    fn join_and_leave_rows_in_the_first_read_of_the_store_log_are_used() {
        for (at, first) in [(61, true), (63, false)] {
            let mut s = Installs::shared_then_split(&[REGULAR, STORE], false, 60, STORE);
            s.write(REGULAR, &[]);
            s.write(STORE, &[]);
            if !first {
                s.to(62);
            }
            s.write(STORE, &[("sh_room_leave,", at)]);
            s.to(64);
            let store = s.slack.logs.iter().find(|l| l.package().is_some());
            let in_huddle = store.unwrap().view().in_huddle_with_capture(false);
            assert_eq!(in_huddle, !first, "first={first}");
        }
    }

    // [MTG-274]
    /// 状態の行が無い専用のログの参加にも、消失中に通常版の場所で確認した本人の終了を反映する。
    #[test]
    fn a_store_join_without_a_state_ends_with_the_exit_read_during_the_gap() {
        for exit in [true, false] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.mic = true;
            s.write(STORE, &[("sh_room_join,", 20)]);
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(62);
            s.mic = false;
            s.capture_only = true;
            if exit {
                regular_rows(&s, 63_000, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
            }
            s.to(64);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(120);
            let expected: &[(i64, bool)] = if exit {
                &[(26, true), (82, false)]
            } else {
                &[(26, true)]
            };
            assert_eq!(s.events, expected, "exit={exit}");
        }
    }

    // [MTG-272][MTG-281][MTG-133]
    /// 消失中に起動し直した後の退出の反映は、Store 版だけならマイクの使用だけで決め、
    /// 通常版も動いていれば録音セッションの使用も待つ。
    #[test]
    fn a_restart_in_the_gap_waits_for_capture_only_when_both_versions_run() {
        for (stores, audio, resumes) in [
            (&[STORE][..], "none", false),
            (&[STORE], "capture", false),
            (&[STORE], "mic", true),
            (&[REGULAR, STORE], "none", false),
            (&[REGULAR, STORE], "capture", true),
            (&[REGULAR, STORE], "mic", true),
        ] {
            let mut s = both_logs(stores);
            s.capture = true;
            s.join(STORE, false);
            s.to(26);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(30);
            s.leave(REGULAR);
            s.to(32);
            s.restart_app();
            s.to(36);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.capture_only = audio == "capture";
            s.mic = audio == "mic";
            s.to(56);
            s.capture_only = false;
            s.mic = false;
            s.to(120);
            let expected: &[(i64, bool)] = if resumes {
                &[(42, true), (76, false)]
            } else {
                &[]
            };
            assert_eq!(s.events, expected, "{stores:?} {audio}");
        }
    }

    // [MTG-256][MTG-266][MTG-278]
    /// 起動時に残る `SURVEY` と `PENDING` は、共有の行による参加だけを終わらせる。
    /// 専用のログで再参加した参加は、終わらせない。
    #[test]
    fn an_invitation_or_survey_at_startup_ends_only_a_shared_join() {
        for state in ["SURVEY", "PENDING"] {
            for rejoined in [false, true] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                let state = format!("huddleState {state},");
                s.write(
                    REGULAR,
                    &[
                        ("huddleState STARTED,", 10),
                        ("sh_room_join,", 11),
                        (&state, 103),
                    ],
                );
                if rejoined {
                    s.write(STORE, &[("huddleState NOT_STARTED,", 60)]);
                }
                s.write(
                    STORE,
                    &[("huddleState STARTED,", 61), ("sh_room_join,", 62)],
                );
                modify_at(&s, REGULAR, 103);
                modify_at(&s, STORE, 106);
                s.now = 110;
                s.to(160);
                let expected: &[(i64, bool)] = if rejoined { &[(116, true)] } else { &[] };
                assert_eq!(s.events, expected, "{state} rejoined={rejoined}");
            }
        }
    }

    // [MTG-219][MTG-287][MTG-291][MTG-133]
    /// 起動し直した後に、専用のログへ状態の行の無い参加が書かれた場合。以前の終了が起動時の共有の参加より
    /// 古ければ、録音セッションの使用中だけ候補にする。共有の参加が無ければ、以前の終了のまま候補にしない。
    #[test]
    fn a_store_join_after_an_old_exit_needs_a_shared_join_and_capture() {
        for (shared, capture, starts) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
        ] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, false);
            s.to(24);
            s.leave(STORE);
            s.to(26);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(30);
            if shared {
                s.join(REGULAR, false);
            }
            s.to(34);
            s.restart_app();
            s.to(38);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.write(STORE, &[("sh_room_join,", 37)]);
            s.capture_only = capture;
            s.to(40);
            // 共有のログの参加とは別に、専用のログの参加だけを見る。
            let store = s.slack.logs.iter().find(|log| log.package().is_some());
            let in_huddle = store.unwrap().view().in_huddle_with_capture(capture);
            assert_eq!(in_huddle, starts, "shared={shared} capture={capture}");
            s.to(60);
            let expected: &[(i64, bool)] = if starts { &[(44, true)] } else { &[] };
            assert_eq!(s.events, expected, "shared={shared} capture={capture}");
        }
    }

    // [MTG-291]
    /// 起動し直した後の新しい参加は、状態の行が `STARTED` なら録音セッションを問わず、
    /// 状態の行が無ければ録音セッションの使用中だけ、4 秒で開始を確定する。
    #[test]
    fn a_new_join_after_a_restart_in_the_gap_is_judged_by_its_state() {
        for (started, capture, starts) in [
            (true, false, true),
            (true, true, true),
            (false, false, false),
            (false, true, true),
        ] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.to(22);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(26);
            s.restart_app();
            s.to(30);
            if started {
                s.write(REGULAR, &[("huddleState STARTED,", 31)]);
            }
            s.write(REGULAR, &[("sh_room_join,", 31)]);
            s.capture_only = capture;
            s.to(50);
            let expected: &[(i64, bool)] = if starts { &[(36, true)] } else { &[] };
            assert_eq!(s.events, expected, "started={started} capture={capture}");
        }
    }

    // [MTG-252][MTG-253][MTG-254]
    /// 不在の間に通常版の場所へ書かれた退出は、20 秒未満のログの切り替えの間だけ使わない。
    #[test]
    fn a_leave_during_the_absence_is_ignored_only_in_a_short_rotation() {
        for (rotated, absent, ended) in [
            (true, 18, None),
            (true, 24, Some(100)),
            (false, 18, Some(82)),
            (false, 24, Some(82)),
        ] {
            let mut s = both_logs(&[STORE]);
            s.join(STORE, false);
            s.to(60);
            let path = s.path(STORE);
            if rotated {
                s.rotate(STORE, STORE);
            } else {
                fs::rename(&path, path.with_extension("kept")).unwrap();
            }
            s.to(62);
            s.leave(REGULAR);
            s.to(60 + absent);
            if rotated {
                s.write(STORE, &[]);
            } else {
                fs::rename(path.with_extension("kept"), path).unwrap();
            }
            s.to(160);
            let mut expected = vec![(26, true)];
            expected.extend(ended.map(|at| (at, false)));
            assert_eq!(s.events, expected, "rotated={rotated} absent={absent}");
        }
    }

    // [MTG-243][MTG-133]
    /// 通常版の場所の行で参加の終わりを反映した後は、参加の行が残り、マイクと録音セッションの両方を
    /// 使っている間だけ、最後に読めた起動時刻を補う。
    #[test]
    fn the_start_is_carried_after_a_shared_end_only_while_mic_and_capture_are_in_use() {
        for (mic, capture, leave, carried) in [
            (true, true, false, true),
            (true, false, false, false),
            (false, true, false, false),
            (true, true, true, false),
        ] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(96);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(98);
            s.mic = false;
            s.capture_only = true;
            regular_rows(&s, 99_000, &["sh_room_join,", "huddleState NOT_STARTED,"]);
            if leave {
                regular_rows(&s, 99_002, &["sh_room_leave,"]);
            }
            s.to(128);
            s.join(REGULAR, false);
            let started = Some(s.base_ms - 100_000);
            let unknown = SlackProcess::from_image_path(Some(STORE_EXE), None);
            let known = SlackProcess::from_image_path(Some(STORE_EXE), started);
            assert!(s.slack.starts.contains(&known));
            let now = s.base_ms + 130_000;
            let update = s.slack.poll_with_processes(now, mic, &[unknown], capture);
            assert_eq!(
                update.view.slack_running_before_join, carried,
                "mic={mic} capture={capture} leave={leave}"
            );
        }
    }

    // [MTG-243][MTG-133]
    /// 直前の回まで参加中でなくても、直前の回のログと今回の録音セッションの使用で参加中となる回は、
    /// 最後に読めた起動時刻を補う。
    #[test]
    fn the_start_is_carried_when_capture_makes_the_last_log_a_huddle() {
        let join: &[(&str, i64)] = &[("sh_room_join,", 10)];
        let leave: &[(&str, i64)] = &[
            ("huddleState STARTED,", 10),
            ("sh_room_join,", 11),
            ("sh_room_leave,", 12),
        ];
        for (rows, capture) in [(join, true), (join, false), (leave, true), (leave, false)] {
            let mut s = Installs::running(&[REGULAR]);
            s.write(REGULAR, rows);
            s.to(60);
            assert_eq!(s.slack.last_in_huddle_ms, None);
            let unknown = SlackProcess::from_image_path(Some(exe_of(REGULAR)), None);
            let now = s.base_ms + 62_000;
            let update = s.slack.poll_with_processes(now, false, &[unknown], capture);
            assert_eq!(
                update.view.slack_running_before_join, capture,
                "{rows:?} capture={capture}"
            );
        }
    }

    // [MTG-243][MTG-133]
    /// 通常版の場所で参加の終わりを反映した後は、参加の行が残り、マイクと録音セッションの両方を使っていれば、
    /// 起動時刻を補う。反映のときに録音セッションを使っていなければ、状態が未取得の参加の行として補う。
    /// その場所の次の `huddleState` の行を読んだ後は補わない。
    #[test]
    fn the_start_is_carried_after_a_shared_end_until_the_next_state_row() {
        for (held, next_state, carried) in [
            (true, false, true),
            (false, false, true),
            (true, true, false),
        ] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, true);
            s.to(96);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(98);
            s.mic = false;
            s.capture_only = held;
            regular_rows(&s, 99_000, &["sh_room_join,", "huddleState NOT_STARTED,"]);
            s.to(128);
            if next_state {
                regular_rows(&s, 128_500, &["huddleState SURVEY,"]);
            }
            s.to(130);
            s.join(REGULAR, false);
            let unknown = SlackProcess::from_image_path(Some(STORE_EXE), None);
            let now = s.base_ms + 132_000;
            let update = s.slack.poll_with_processes(now, true, &[unknown], true);
            assert_eq!(
                update.view.slack_running_before_join, carried,
                "held={held} next_state={next_state}"
            );
        }
    }

    // [MTG-272][MTG-281][MTG-285]
    /// 共有の行による参加が専用のログの終了で終わった後に参加し直していると、消失中の起動し直しの
    /// 前に書かれた終了は、Store 版だけでも録音セッションの使用が終わるまで反映しない。
    #[test]
    fn a_store_rejoin_after_a_shared_join_waits_for_capture_after_a_restart() {
        for (shared, exit_before_restart, waits) in [
            (true, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            let mut s = Installs::running(&[STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            if shared {
                s.join(REGULAR, true);
                s.to(10);
                s.write(STORE, &[]);
            } else {
                s.write(STORE, &[]);
                s.to(10);
                s.join(STORE, true);
            }
            s.to(30);
            s.leave(STORE);
            s.join(STORE, true);
            s.to(60);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            s.to(62);
            s.mic = false;
            s.capture_only = true;
            if exit_before_restart {
                s.leave(REGULAR);
                s.to(64);
                s.restart_app();
            } else {
                s.restart_app();
                s.to(64);
                s.leave(REGULAR);
            }
            s.to(68);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(100);
            let held: &[(i64, bool)] = if waits { &[(74, true)] } else { &[] };
            assert_eq!(s.events, held, "shared={shared} {exit_before_restart}");
            s.capture_only = false;
            s.to(200);
            let all: &[(i64, bool)] = if waits {
                &[(74, true), (120, false)]
            } else {
                &[]
            };
            assert_eq!(s.events, all, "shared={shared} {exit_before_restart}");
        }
    }

    // [MTG-288][MTG-292][MTG-133]
    /// 消失中に通常版の場所のログが切り替わって状態の行が残らないとき、専用ログの古い参加だけでは再開しない。
    #[test]
    fn a_store_join_older_than_the_rotated_shared_log_needs_audio_to_resume() {
        for (audio, rotated, starts) in [
            (false, true, false),
            (true, true, true),
            (false, false, true),
        ] {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.join(STORE, false);
            modify_at(&s, STORE, 20);
            s.to(30);
            let path = s.path(STORE);
            fs::rename(&path, path.with_extension("kept")).unwrap();
            if rotated {
                s.rotate(REGULAR, REGULAR);
                s.write(REGULAR, &[]);
                modify_at(&s, REGULAR, 32);
            }
            s.to(34);
            s.restart_app();
            s.capture_only = audio;
            s.to(38);
            fs::rename(path.with_extension("kept"), path).unwrap();
            s.to(120);
            let expected: &[(i64, bool)] = if starts { &[(44, true)] } else { &[] };
            assert_eq!(s.events, expected, "audio={audio} rotated={rotated}");
        }
    }

    // [MTG-294]
    /// 時計が戻って行の時刻と Slack の起動時刻の順が逆転した後に Kiroscribe を起動し直すと、
    /// 退出済みの参加と、Slack の再起動前の参加を、続いている参加と区別できない。
    #[test]
    fn a_restart_after_a_rollback_cannot_tell_a_finished_huddle_from_an_active_one() {
        let cases = ["joined", "left", "relaunched"];
        for (case, back) in cases.iter().flat_map(|case| [(*case, 0), (*case, 50)]) {
            let mut s = both_logs(&[STORE]);
            s.join(STORE, false);
            s.to(60);
            s.clock_shift -= back;
            s.to(62);
            if case == "left" {
                let path = s.path(STORE);
                fs::rename(&path, path.with_extension("kept")).unwrap();
                s.to(64);
                let at = s.wall() * 1_000;
                regular_rows(&s, at, &["huddleState NOT_STARTED,", "sh_room_leave,"]);
                s.to(66);
                fs::rename(path.with_extension("kept"), path).unwrap();
            } else if case == "relaunched" {
                s.running = vec![(Some(STORE_EXE), Some(s.wall()))];
            }
            s.to(100);
            s.restart_app();
            s.to(160);
            let resumed = case == "joined" || back > 0;
            let expected: &[(i64, bool)] = if resumed { &[(106, true)] } else { &[] };
            assert_eq!(s.events, expected, "{case} back={back}");
        }
    }

    // [MTG-298]
    /// 両方の Slack が共有ログに書く間は、参加していない側の `NOT_STARTED` で、マイクの使用中でも録音が途切れる。
    #[test]
    fn a_state_of_the_other_slack_in_the_shared_log_interrupts_the_recording() {
        for mic in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, mic);
            s.to(60);
            s.write(REGULAR, &[("huddleState NOT_STARTED,", 60)]);
            s.to(100);
            assert_eq!(s.events, [(8, true), (80, false)], "mic={mic}");
        }
    }

    // [MTG-299][MTG-300]
    /// 共有ログで参加した側が何も書かずに終了すると、もう一方の Slack が終了するまで録音が続く。
    /// 参加してすぐに終了したときは、終了の後に録音が始まる。
    #[test]
    fn a_silent_exit_after_a_shared_join_records_until_the_other_slack_exits() {
        for exit in [4, 60] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            s.to(2);
            s.join(REGULAR, false);
            s.to(exit);
            s.exit(REGULAR);
            s.to(200);
            s.exit(STORE);
            s.to(240);
            assert_eq!(s.events, [(8, true), (220, false)], "exit={exit}");
        }
    }

    // [MTG-301]
    /// 別々のログで、片方に Slack の起動の後の状態の行が無いときは、ほかの人の参加の後の短い録音でも候補になる。
    #[test]
    fn a_short_recording_is_a_candidate_after_a_peer_join_in_a_log_without_a_state() {
        for state in [false, true] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(STORE, &[("huddleState NOT_STARTED,", 0)]);
            let at = if state { 0 } else { -500 };
            s.write(REGULAR, &[("huddleState NOT_STARTED,", at)]);
            s.to(50);
            s.write(REGULAR, &[("sh_room_join,", 50)]);
            s.to(100);
            s.capture_only = true;
            s.to(110);
            s.capture_only = false;
            s.to(200);
            let expected: &[(i64, bool)] = if state {
                &[]
            } else {
                &[(106, true), (130, false)]
            };
            assert_eq!(s.events, expected, "state={state}");
        }
    }

    // [MTG-302][MTG-303]
    /// もう一方のログに `STARTED` 以外の状態が出ると、マイクを使わない参加の録音が終わるか、始まらない。
    /// 共有の行による参加、専用ログの一時的な消失、Kiroscribe の起動前からの参加が当てはまる。
    #[test]
    fn a_state_in_the_other_log_ends_or_prevents_a_recording_without_the_mic() {
        for case in [
            "shared",
            "gap",
            "before_restart",
            "after_restart",
            "separate",
        ] {
            for mic in [false, true] {
                let mut s = Installs::running(&[REGULAR, STORE]);
                s.capture = true;
                s.write(REGULAR, &[]);
                if case != "shared" {
                    s.write(STORE, &[]);
                }
                s.to(20);
                let joined = if case == "gap" { STORE } else { REGULAR };
                s.join(joined, mic);
                s.to(60);
                let path = s.path(STORE);
                match case {
                    "shared" => s.write(STORE, &[]),
                    "gap" => fs::rename(&path, path.with_extension("kept")).unwrap(),
                    "before_restart" => {
                        s.write(!joined, &[("huddleState NOT_STARTED,", 60)]);
                        s.to(62);
                        s.restart_app();
                    }
                    "after_restart" => s.restart_app(),
                    _ => {}
                }
                s.to(68);
                s.write(!joined, &[("huddleState NOT_STARTED,", 68)]);
                s.to(70);
                if case == "gap" {
                    fs::rename(path.with_extension("kept"), path).unwrap();
                }
                // マイクを使っていれば、使用をやめた後に録音が終わる。
                s.to(100);
                s.mic = false;
                s.to(200);
                let start = match case {
                    "before_restart" => 68,
                    "after_restart" => 66,
                    _ => 26,
                };
                let expected = match (case, mic) {
                    ("separate", _) => vec![(start, true)],
                    ("before_restart", false) => vec![],
                    (_, mic) => vec![(start, true), (if mic { 120 } else { 88 }, false)],
                };
                assert_eq!(s.events, expected, "{case} mic={mic}");
            }
        }
    }

    /// 専用ログの消失か作成の前後 2 秒間（`case`）に、通常版で 61 秒に参加する。
    fn regular_join_near_a_store_log_change(case: &str, mic: bool) -> Installs {
        let mut s = Installs::running(&[REGULAR, STORE]);
        s.capture = true;
        s.write(REGULAR, &[]);
        if case != "created" {
            s.write(STORE, &[]);
        }
        s.to(60);
        match case {
            "after_removal" => fs::remove_file(s.path(STORE)).unwrap(),
            "created" => append(&s, STORE, LOG_FILE_NAME, "info: ready\n"),
            _ => {}
        }
        regular_rows(&s, 61_000, &["huddleState STARTED,", "sh_room_join,"]);
        s.mic = mic;
        if case == "before_removal" {
            fs::remove_file(s.path(STORE)).unwrap();
        }
        s
    }

    // [MTG-304][MTG-305]
    /// 専用ログの消失か作成の前後 2 秒間に通常版で参加し、何も書かずに終了するか再起動すると、
    /// パッケージ版を終了するまで録音が続く。
    #[test]
    fn a_silent_regular_exit_near_a_store_log_change_records_until_the_store_exits() {
        for case in ["before_removal", "after_removal", "created"] {
            for relaunches in [false, true] {
                let mut s = regular_join_near_a_store_log_change(case, false);
                s.to(100);
                s.write(STORE, &[]);
                s.to(120);
                if relaunches {
                    s.running[0].1 = Some(120);
                } else {
                    s.exit(REGULAR);
                }
                s.to(200);
                s.exit(STORE);
                s.to(260);
                let expected = [(66, true), (220, false)];
                assert_eq!(s.events, expected, "{case} relaunches={relaunches}");
            }
        }
    }

    // [MTG-304][MTG-306]
    /// 専用ログの消失か作成の前後 2 秒間に通常版で参加すると、マイクを使っていない間は、
    /// パッケージ版の状態の行で録音が途切れるか始まらない。
    #[test]
    fn a_store_state_interrupts_a_regular_join_near_a_store_log_change() {
        for case in ["before_removal", "after_removal", "created"] {
            for mic in [false, true] {
                let mut s = regular_join_near_a_store_log_change(case, mic);
                s.to(100);
                s.write(STORE, &[]);
                s.to(120);
                s.write(STORE, &[("huddleState NOT_STARTED,", 120)]);
                s.to(200);
                s.mic = false;
                s.to(260);
                let end = if mic { 220 } else { 140 };
                assert_eq!(s.events, [(66, true), (end, false)], "{case} mic={mic}");
            }
        }
        let mut s = regular_join_near_a_store_log_change("created", false);
        s.to(62);
        s.write(STORE, &[("huddleState NOT_STARTED,", 63)]);
        s.to(120);
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    // [MTG-235]
    /// 読み直した終了の行には、時計が変わった後も、最初に読んだときの単調時刻を使う。
    #[test]
    fn a_restored_file_keeps_the_observation_of_the_end_row() {
        let mut s = Installs::running(&[STORE]);
        s.write(STORE, &[]);
        s.to(4);
        let rows = [("huddleState NOT_STARTED,", 5), ("huddleState STARTED,", 5)];
        s.write(STORE, &rows);
        s.to(6);
        let observed = |s: &Installs| {
            let end = s.slack.logs[0].ended.as_ref().unwrap();
            (end.at_ticks - s.base_ms, end.read_ticks - s.base_ms)
        };
        let first = observed(&s);
        s.clock_shift -= 3;
        s.to(14);
        let path = s.path(STORE);
        fs::rename(&path, path.with_extension("hidden")).unwrap();
        s.to(40);
        assert!(s.slack.logs.is_empty());
        fs::rename(path.with_extension("hidden"), &path).unwrap();
        s.to(100);
        assert_eq!(observed(&s), first);
    }

    // [MTG-255]
    /// 起動時に両方のログが見つかった後は、通常版が動いていなければ、通常版の場所に過去の参加が残っていても、
    /// 専用のログの状態をパッケージ版だけのものとしない。
    #[test]
    fn a_past_regular_join_needs_the_regular_slack_to_make_a_store_state_local() {
        for both in [false, true] {
            let mut s = Installs::running(if both { &[REGULAR, STORE] } else { &[STORE] });
            let past = [("sh_room_join,", 11), ("huddleState NOT_STARTED,", 15)];
            s.write(REGULAR, &past);
            s.write(STORE, &[("huddleState NOT_STARTED,", 20)]);
            s.now = 40;
            s.to(44);
            s.join(STORE, false);
            s.to(60);
            let store = s.slack.logs.iter().find(|l| l.package().is_some());
            assert_eq!(store.unwrap().local_state, both);
            assert_eq!(s.events, [(50, true)], "both={both}");
        }
    }

    // [MTG-309][MTG-310]
    /// 専用のログの最初の行の時刻を見つけた回に確かめられないと、共有の参加が無くても、
    /// パッケージ版を再起動した後の次のハドルの開始が約 60 秒遅れる。
    #[test]
    fn an_unreadable_first_row_delays_the_next_huddle_after_a_package_relaunch() {
        for (case, start) in [
            (FirstRow::Readable, 106),
            (FirstRow::Unfinished, 166),
            (FirstRow::Empty, 166),
            (FirstRow::Rotated, 166),
            (FirstRow::BeforeSearch, 166),
        ] {
            let mut s = Installs::running(&[REGULAR, STORE]);
            s.capture = true;
            s.write(REGULAR, &[]);
            let before = case == FirstRow::BeforeSearch;
            s.to(if before { 60 } else { 10 });
            let row = row_at(
                &s,
                if before { 59_500 } else { 11_000 },
                "huddleState NOT_STARTED,",
            ) + "\n";
            match case {
                FirstRow::Readable | FirstRow::BeforeSearch => {
                    append(&s, STORE, LOG_FILE_NAME, &row);
                }
                FirstRow::Unfinished | FirstRow::Empty => {
                    let half = if case == FirstRow::Empty {
                        0
                    } else {
                        row.len() / 2
                    };
                    append(&s, STORE, LOG_FILE_NAME, &row[..half]);
                    s.to(12);
                    append(&s, STORE, LOG_FILE_NAME, &row[half..]);
                }
                FirstRow::Rotated => {
                    append(&s, STORE, ROTATED_FILE_NAME, &row);
                    let next = row_at(&s, 11_500, "ready") + "\n";
                    append(&s, STORE, LOG_FILE_NAME, &next);
                }
            }
            s.to(80);
            s.running[1].1 = Some(80);
            s.to(100);
            s.mic = true;
            s.write(STORE, &[("sh_room_join,", 100)]);
            s.to(220);
            assert_eq!(s.events, [(start, true)], "{case:?}");
        }
    }
    mod observation_boundaries {
        use super::*;

        fn poll(processes: &[SlackProcess]) -> Poll<'_> {
            Poll {
                wall_ms: 100,
                now_ms: 100,
                read_ticks: 100,
                processes,
                starts: processes,
                switched: None,
                slack_mic: false,
                slack_capture_active: true,
            }
        }

        fn pair() -> (SlackWatcher, SlackProcess) {
            let mut w = SlackWatcher::system();
            let process = SlackProcess::from_image_path(Some(STORE_EXE), Some(0));
            let package = process.install.as_ref().unwrap();
            w.record_clock(Moment::simulated(10, 10));
            let mut period = SharedPeriod::open(package, i64::MIN, 80, true);
            period.until_ms = 100;
            w.shared_periods.push(period);
            w.logs.push(SlackLog {
                install: Some(SlackInstall::Regular),
                room: Some(SlackKept {
                    kind: SlackLineKind::Join,
                    at_text: None,
                }),
                join_at_ms: Some(40),
                join_ticks: Some(40),
                join_read_ticks: Some(50),
                ..Default::default()
            });
            w.logs.push(SlackLog {
                install: Some(package.clone()),
                room: Some(SlackKept {
                    kind: SlackLineKind::Join,
                    at_text: None,
                }),
                join_at_ms: Some(70),
                join_ticks: Some(70),
                ended: Some(EndedState {
                    at_ms: 60,
                    at_ticks: 60,
                    read_ticks: 80,
                    launched_ticks: Some(0),
                    store: Some(package.clone()),
                    live: true,
                }),
                ..Default::default()
            });
            (w, process)
        }

        // [MTG-273]
        #[test]
        fn only_an_older_state_allows_a_stateless_join_to_end() {
            let (mut w, p) = pair();
            let ps = [p];
            for (at, ended) in [(39, true), (40, false), (41, false)] {
                w.logs[0].state_ticks = Some(at);
                let row = w.row(&w.logs[0], 40);
                assert_eq!(row.ended_by(&w.logs[1], &poll(&ps)).is_some(), ended);
            }
        }

        #[test]
        fn a_pre_startup_join_can_end_only_from_the_original_process() {
            let (mut w, p) = pair();
            let ps = [p];
            w.logs[0].join_ticks = Some(900);
            w.logs[0].huddle_state = Some("STARTED".into());
            for (at, ended) in [(10, true), (11, false)] {
                w.logs[1].ended.as_mut().unwrap().launched_ticks = Some(at);
                assert_eq!(
                    w.row(&w.logs[0], 40)
                        .ended_by(&w.logs[1], &poll(&ps))
                        .is_some(),
                    ended
                );
            }
        }

        // [MTG-288]
        #[test]
        fn only_a_closed_initial_period_for_the_same_package_invalidates_a_join() {
            for (same, from, until, drop_join) in [
                (true, i64::MIN, 100, true),
                (false, i64::MIN, 100, false),
                (true, 20, 100, false),
                (true, i64::MIN, 99, false),
            ] {
                let (mut w, p) = pair();
                if !same {
                    w.shared_periods[0].package = SlackInstall::from_image_path(MSIX_EXE);
                }
                w.shared_periods[0].from_ms = from;
                w.shared_periods[0].until_ms = until;
                w.logs[0].previous = Some(FileId {
                    volume: 1,
                    index: 1,
                });
                w.logs[0].updated_ms = Some(71);
                let ps = [p];
                let mut input = poll(&ps);
                input.slack_capture_active = false;
                w.reconcile_store_startup(&input);
                assert_eq!(w.logs[1].room.is_none(), drop_join);
            }
        }

        // [MTG-288]
        #[test]
        fn the_shared_log_must_have_rotated_and_changed_after_the_join() {
            for (previous, updated, drop_join) in
                [(false, 71, false), (true, 70, false), (true, 71, true)]
            {
                let (mut w, p) = pair();
                w.logs[0].previous = previous.then_some(FileId {
                    volume: 1,
                    index: 1,
                });
                w.logs[0].updated_ms = Some(updated);
                let ps = [p];
                let mut input = poll(&ps);
                input.slack_capture_active = false;
                w.reconcile_store_startup(&input);
                assert_eq!(w.logs[1].room.is_none(), drop_join);
            }
        }

        // [MTG-287]
        #[test]
        fn the_shared_start_must_fall_between_the_store_exit_and_join() {
            for (at, clear) in [
                (49, false),
                (50, false),
                (51, true),
                (69, true),
                (70, false),
                (71, false),
            ] {
                let (mut w, p) = pair();
                w.logs[0].state_read_ticks = Some(10);
                w.logs[0].initial_state = true;
                w.logs[0].state_ticks = Some(at);
                w.logs[0].huddle_state = Some("STARTED".into());
                w.logs[1].state_ticks = Some(50);
                w.logs[1].huddle_state = Some("NOT_STARTED".into());
                w.reconcile_store_startup(&poll(&[p]));
                assert_eq!(w.logs[1].huddle_state.is_none(), clear);
            }
        }

        // [MTG-287][MTG-219][MTG-133]
        #[test]
        fn a_store_exit_before_a_shared_join_is_kept_without_capture() {
            for capture in [false, true] {
                let (mut w, p) = pair();
                w.logs[0].state_read_ticks = Some(10);
                w.logs[0].initial_state = true;
                w.logs[0].state_ticks = Some(60);
                w.logs[0].huddle_state = Some("STARTED".into());
                w.logs[1].state_ticks = Some(50);
                w.logs[1].huddle_state = Some("NOT_STARTED".into());
                let ps = [p];
                let mut input = poll(&ps);
                input.slack_capture_active = capture;
                w.reconcile_store_startup(&input);
                assert_eq!(w.logs[1].huddle_state.is_none(), capture);
            }
        }

        #[test]
        fn a_new_local_state_requires_the_same_end_or_an_earlier_launch() {
            for (local, state, start, expected) in [
                (true, 59, 41, false),
                (false, 60, 41, false),
                (false, 59, 40, false),
                (false, 59, 39, true),
                (true, 60, 41, true),
            ] {
                let (mut w, p) = pair();
                w.logs[0].local_state = local;
                w.logs[0].state_ticks = Some(state);
                w.logs[1].ended.as_mut().unwrap().launched_ticks = Some(start);
                w.ingest_line(
                    1,
                    "[11/28/26, 13:00:00:000] info: [HUDDLES] huddleState STARTED,",
                    LineOrigin::default(),
                    Some((90, 100)),
                    &mut poll(&[p]),
                );
                assert_eq!(w.logs[1].local_state, expected);
            }
        }

        #[test]
        fn a_repeated_sample_does_not_erase_the_last_positive_interval() {
            let mut s = Installs::running(&[]);
            for ms in [100, 180, 180, 10] {
                s.slack.poll_with_processes(ms, false, &[], false);
            }
            assert_eq!(s.slack.clock_epochs.last().unwrap().end.ticks, 260);
        }

        // [MTG-234]
        #[test]
        fn only_historical_rows_use_the_startup_mapping_after_a_second_jump() {
            let (mut w, _) = pair();
            w.record_clock(Moment::simulated(-990, 20));
            assert_eq!(w.to_ticks_with_cap(800, None, None, None, None).0, 800);
            assert_eq!(w.to_ticks_with_cap(800, None, None, None, Some(21)).0, 1810);
        }

        // [MTG-233]
        #[test]
        fn initial_and_appended_rows_with_the_same_stamp_use_different_observations() {
            use std::io::Write;

            for appended in [false, true] {
                let mut s = Installs::running(&[STORE]);
                s.write(STORE, &[]);
                let path = s.path(STORE);
                let stamp = Local
                    .timestamp_millis_opt(s.base_ms + 10)
                    .unwrap()
                    .format("%m/%d/%y, %H:%M:%S:%3f")
                    .to_string();
                let append = || {
                    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
                    for row in ["huddleState STARTED,", "sh_room_join,"] {
                        writeln!(file, "[{stamp}] info: [HUDDLES] {row}").unwrap();
                    }
                };
                if !appended {
                    append();
                }
                let now = Moment::simulated(s.base_ms, 0);
                let ps = [SlackProcess::from_image_path(
                    Some(STORE_EXE),
                    Some(s.base_ms + 2_000),
                )];
                let pending = std::cell::Cell::new(appended);
                let update = s.slack.poll_snapshot(now, false, Some(&ps), false, || {
                    if pending.replace(false) {
                        append();
                    }
                    now.offset(80)
                });
                assert_eq!(update.view.slack_running_before_join, appended);
                assert_eq!(update.view.in_huddle_with_capture(false), appended);
                assert_eq!(
                    s.slack.logs[0].state_read_ticks,
                    Some(if appended { 80 } else { 0 })
                );
            }
        }

        // [MTG-235]
        #[test]
        fn restored_file_keeps_the_observation_of_each_row() {
            let mut s = Installs::running(&[STORE]);
            s.write(STORE, &[("huddleState STARTED,", 1), ("sh_room_join,", 1)]);
            let path = s.path(STORE);
            let ps = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(s.base_ms - 10_000),
            )];
            let read = |ticks: i64, slack: &mut SlackWatcher| {
                let correction = if ticks >= 6_000 { 3_000 } else { 0 };
                let now = Moment::simulated(s.base_ms + ticks - correction, ticks);
                slack.poll_snapshot(now, false, Some(&ps), false, || now.offset(80));
            };
            for ticks in [2_000, 4_000, 6_000] {
                read(ticks, &mut s.slack);
            }
            fs::rename(&path, path.with_extension("hidden")).unwrap();
            for ticks in (8_000..=28_000).step_by(2_000) {
                read(ticks, &mut s.slack);
            }
            assert!(s.slack.logs.is_empty());
            fs::rename(path.with_extension("hidden"), &path).unwrap();
            read(88_000, &mut s.slack);
            let log = &s.slack.logs[0];
            assert_eq!(
                (log.state_ticks, log.join_ticks),
                (Some(1_000), Some(1_000))
            );
            assert_eq!(
                (log.state_read_ticks, log.join_read_ticks),
                (Some(2_000), Some(2_000))
            );
        }

        #[test]
        fn the_first_poll_accepts_rows_appended_while_reading() {
            let mut s = Installs::running(&[STORE]);
            let now = Moment::simulated(s.base_ms, 0);
            s.write(STORE, &[("sh_room_join,", 1)]);
            let ps = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(s.base_ms),
            )];
            s.slack
                .poll_snapshot(now, false, Some(&ps), true, || now.offset(1000));
            assert_eq!(s.slack.logs[0].join_read_ticks, Some(1000));
        }

        #[test]
        fn a_rotation_records_only_the_file_that_was_replaced() {
            let mut s = both_logs(&[STORE]);
            let id = s
                .slack
                .logs
                .iter()
                .find(|l| l.package().is_some())
                .unwrap()
                .identity
                .unwrap();
            assert!(s.slack.file_bound(id).is_none());
            s.rotate(STORE, STORE);
            s.write(STORE, &[]);
            let next = file_identity(&open_shared(&s.path(STORE)).unwrap()).unwrap();
            s.slack.record_file_bound(next, u64::MAX, s.base_ms);
            s.to(22);
            assert!(s.slack.file_bound(next).is_none());
            assert_eq!(s.slack.file_bound(id), Some((u64::MAX, s.base_ms + 20_000)));
        }

        #[test]
        fn a_shared_join_with_capture_replaces_microphone_detection() {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            s.running = vec![(Some(STORE_EXE), Some(21))];
            s.to(22);
            fs::rename(s.path(STORE), s.path(STORE).with_extension("kept")).unwrap();
            modify_at(&s, REGULAR, 10);
            s.restart_app();
            s.to(24);
            assert_eq!(s.slack.reason, Some(SlackFallbackReason::NotFound));
            s.capture_only = true;
            s.write(REGULAR, &[("sh_room_join,", 25)]);
            s.to(26);
            assert_eq!(s.slack.mode, SlackMode::Log);
        }

        // [MTG-251]
        #[test]
        fn a_returning_package_uses_the_last_absent_time() {
            let mut s = both_logs(&[STORE]);
            s.to(22);
            fs::rename(s.path(STORE), s.path(STORE).with_extension("kept")).unwrap();
            s.restart_app();
            s.to(26);
            s.write(STORE, &[("huddleState STARTED,", 27)]);
            s.to(28);
            let period = s.slack.shared_periods.last().unwrap();
            assert_eq!(period.last_absent_ms, s.base_ms + 26_000);
            assert_eq!(period.until_ms, s.base_ms + 27_000);
        }

        #[cfg(not(windows))]
        #[test]
        fn non_windows_hosts_report_no_slack_process() {
            assert!(running_slack_processes().unwrap().is_empty());
        }

        #[test]
        fn a_store_exit_can_release_only_the_confirmed_huddle() {
            for (regular_seen, mic, name, at, keep) in [
                (false, false, "NOT_STARTED", 27, false),
                (true, false, "NOT_STARTED", 27, true),
                (false, true, "NOT_STARTED", 27, true),
                (false, false, "NOT_STARTED", -1, false),
                (false, false, "ENDING", 27, true),
            ] {
                let mut s = both_logs(&[STORE]);
                s.capture = true;
                s.join(STORE, true);
                s.to(26);
                s.slack.regular_seen = regular_seen;
                s.slack.removed_huddle = true;
                s.capture_only = true;
                s.mic = mic;
                s.write(REGULAR, &[(&format!("huddleState {name},"), at)]);
                s.to(28);
                assert_eq!(
                    s.slack.removed_huddle, keep,
                    "{regular_seen} {mic} {name} {at}"
                );
            }
        }

        #[test]
        fn an_old_exit_or_an_unrelated_new_state_does_not_release_the_huddle() {
            for state in [None, Some("huddleState STARTED,")] {
                let mut s = both_logs(&[STORE]);
                s.capture = true;
                s.join(STORE, true);
                s.write(REGULAR, &[("huddleState NOT_STARTED,", 21)]);
                s.to(26);
                s.slack.removed_huddle = true;
                s.capture_only = true;
                s.mic = false;
                if let Some(row) = state {
                    s.write(REGULAR, &[(row, 27)]);
                }
                s.to(28);
                assert!(s.slack.removed_huddle);
            }
        }

        #[test]
        fn an_early_search_requires_both_a_missing_package_and_a_confirmed_huddle() {
            for (gap, confirmed, found) in [
                (true, false, false),
                (false, true, false),
                (true, true, true),
            ] {
                let mut s = Installs::running(&[STORE]);
                s.write(STORE, &[]);
                let ps = [SlackProcess::from_image_path(Some(STORE_EXE), Some(1))];
                let w = &mut s.slack;
                w.mode = SlackMode::Microphone;
                w.reason = Some(SlackFallbackReason::NotFound);
                w.last_search_ms = Some(0);
                w.removed_huddle = confirmed;
                if gap {
                    w.gap_packages.push((ps[0].install.clone().unwrap(), 0));
                }
                w.find_logs(&poll(&ps), &|| Moment::simulated(100, 100));
                assert_eq!(!w.logs.is_empty(), found);
            }
        }

        #[test]
        fn startup_rules_do_not_apply_if_the_regular_install_has_run() {
            let mut s = both_logs(&[STORE]);
            s.join(STORE, false);
            s.to(26);
            s.slack.shared_periods[0].gap = true;
            s.slack.shared_periods[0].until_ms = s.base_ms + 28_000;
            s.slack.regular_seen = true;
            let regular = s
                .slack
                .logs
                .iter_mut()
                .find(|l| l.package().is_none())
                .unwrap();
            regular.previous = Some(FileId {
                volume: 1,
                index: 1,
            });
            regular.updated_ms = Some(s.base_ms + 25_000);
            s.to(28);
            assert!(s
                .slack
                .logs
                .iter()
                .find(|l| l.package().is_some())
                .unwrap()
                .room
                .is_some());
        }

        fn clock_rollback(s: &mut Installs) {
            s.slack
                .record_clock(Moment::simulated(s.base_ms + 30_000, 0));
            s.slack
                .record_clock(Moment::simulated(s.base_ms + 2_000, 2_000));
            s.slack.last_poll_ms = 18_000;
            s.slack.last_search_ms = Some(0);
        }

        #[test]
        fn another_packages_gap_cannot_move_the_first_store_state() {
            let mut s = Installs::running(&[STORE]);
            clock_rollback(&mut s);
            s.write(STORE, &[("huddleState STARTED,", 5)]);
            let package = SlackInstall::from_image_path(STORE_EXE);
            let log = SlackLog::at(s.path(STORE), Some(package.clone())).unwrap();
            s.slack.logs.push(log);
            let mut period = SharedPeriod::open(&package, 0, 2_000, true);
            period.until_ms = 20_000;
            s.slack.shared_periods.push(period);
            s.slack.shared_periods.push(SharedPeriod::open(
                &SlackInstall::from_image_path(MSIX_EXE),
                2_000,
                10_000,
                true,
            ));
            let ps = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(s.base_ms - 60_000),
            )];
            s.slack.poll_with_processes_live(
                Moment::simulated(s.base_ms + 20_000, 20_000),
                false,
                &ps,
                false,
            );
            assert_eq!(s.slack.logs[0].state_ticks, Some(5_000));
        }

        // [MTG-251]
        #[test]
        fn a_returning_file_cannot_close_the_gap_with_a_previously_read_row() {
            let mut s = Installs::running(&[STORE]);
            clock_rollback(&mut s);
            s.write(STORE, &[("huddleState STARTED,", 19)]);
            let package = SlackInstall::from_image_path(STORE_EXE);
            let path = s.path(STORE);
            let mut log = SlackLog::at(path.clone(), Some(package.clone())).unwrap();
            log.identity = Some(first_row_with_id(&path).unwrap().0);
            log.offset = fs::metadata(path).unwrap().len();
            log.last_seen_ms = 10_000;
            log.missing_since_ms = Some(12_000);
            s.slack.logs.push(log);
            s.slack
                .shared_periods
                .push(SharedPeriod::open(&package, 10_000, 18_000, true));
            s.slack
                .record_clock(Moment::simulated(s.base_ms + 20_000, 20_000));
            let rows = s.slack.read(0, 20_000).unwrap();
            s.slack.update_gaps(&[(0, rows)], 20_000, 20_000);
            assert_eq!(s.slack.shared_periods[0].until_ms, 20_000);
        }

        #[test]
        fn the_initial_exit_must_be_no_older_than_startup() {
            for (at, keep) in [(-1, true), (0, false), (26, false)] {
                let mut s = both_logs(&[STORE]);
                s.capture = true;
                s.join(STORE, true);
                s.to(26);
                s.mic = false;
                s.capture_only = true;
                s.slack.removed_huddle = true;
                s.slack.logs.retain(|l| l.package().is_some());
                s.slack.last_search_ms = None;
                s.write(REGULAR, &[("huddleState NOT_STARTED,", at)]);
                s.to(28);
                assert_eq!(s.slack.removed_huddle, keep, "{at}");
            }
        }

        // [MTG-236][MTG-237]
        #[test]
        fn written_on_return_requires_both_row_and_modified_times_in_window() {
            let mut w = SlackWatcher::system();
            let package = SlackInstall::from_image_path(STORE_EXE);
            w.record_clock(Moment::simulated(8_000, 8_000));
            w.record_clock(Moment::simulated(-2_000, 10_000));
            let period = SharedPeriod::open(&package, i64::MIN, 10_000, true);
            let id = FileId {
                volume: 1,
                index: 1,
            };
            let make_rows = |audio_active, modified_ms| Rows {
                audio_active,
                read_ticks: 12_000,
                previous_id: None,
                current_offset: 0,
                modified_ms,
                moved: false,
                prev_offset: 0,
                prev_bound: None,
                curr_bound: None,
                previous: Vec::new(),
                current: Vec::new(),
                identity: id,
            };
            // current.map(wall) = 10_000 + (wall - (-2_000)) = wall + 12_000
            // 境界: wall = -2_000 -> 10_000 (last_absent_ms), wall = 0 -> 12_000 (read_ticks)
            for (audio, row_at, mtime, expected) in [
                (true, -1_999, Some(-1_999), true),
                (true, 0, Some(0), true),
                (false, -1_000, Some(-1_000), false),
                // 行の時刻だけが不在確認より後（更新時刻は境界または範囲外・無し）
                (true, -1_000, Some(-2_000), false),
                (true, -1_000, Some(1), false),
                (true, -1_000, None, false),
                // 更新時刻だけが不在確認より後（行の時刻は境界または範囲外）
                (true, -2_000, Some(-1_000), false),
                (true, 1, Some(-1_000), false),
                // 両方とも境界外
                (true, -2_000, Some(-2_000), false),
                (true, 1, Some(1), false),
            ] {
                let rows = make_rows(audio, mtime);
                assert_eq!(
                    w.written_on_return(&period, &rows, row_at),
                    expected,
                    "audio={audio} row_at={row_at} mtime={mtime:?}"
                );
            }
            // restored_bound の更新時刻と行時刻の個別照合
            for (row_at, mtime, bounded) in [
                (8_000, Some(8_000), true),
                (8_001, Some(8_000), false),
                (8_000, Some(8_001), false),
                (8_000, None, false),
            ] {
                let rows = make_rows(false, mtime);
                assert_eq!(
                    w.restored_bound(&period, &rows, row_at).is_some(),
                    bounded,
                    "row_at={row_at} mtime={mtime:?}"
                );
            }

            // 音声使用中でも片方だけが不在確認後の範囲に入る場合と境界では追記扱いにしない。
            // 起動 8_000ms、不在確認 10_000ms、復帰 12_000ms（読み取り完了 12_080ms）、10_500ms 戻し。
            // current.map(w) = w + 10_500。範囲 (10_000, 12_080] は wall (-500, 1_580]。
            for (row_offset, mtime_offset, expected_in_huddle) in [
                (1_000, 1_000, true),
                (1_580, 1_580, true),
                (1_000, -500, false),
                (1_000, 1_581, false),
                (-500, 1_000, false),
                (1_581, 1_000, false),
                (-500, -500, false),
                (1_581, 1_581, false),
            ] {
                let mut s = Installs::running(&[STORE]);
                let base = s.base_ms;
                let store_path = s.path(STORE);
                let regular_path = s.path(REGULAR);
                fs::create_dir_all(store_path.parent().unwrap()).unwrap();
                fs::create_dir_all(regular_path.parent().unwrap()).unwrap();
                let write_rows = |path: &Path, rows: &[(&str, i64)], mtime: i64| {
                    use std::io::Write;
                    let mut file = fs::File::create(path).unwrap();
                    writeln!(file, "info: ready").unwrap();
                    for (body, ms) in rows {
                        let stamp = Local
                            .timestamp_millis_opt(base + ms)
                            .unwrap()
                            .format("%m/%d/%y, %H:%M:%S:%3f");
                        writeln!(file, "[{stamp}] info: [HUDDLES] {body}").unwrap();
                    }
                    file.set_modified(
                        SystemTime::UNIX_EPOCH + Duration::from_millis((base + mtime) as u64),
                    )
                    .unwrap();
                };
                write_rows(
                    &regular_path,
                    &[
                        ("sh_room_leave,", 5_000),
                        ("huddleState NOT_STARTED,", 5_001),
                    ],
                    5_000,
                );
                let ps = [SlackProcess::from_image_path(
                    Some(STORE_EXE),
                    Some(base - 60_000),
                )];
                let t8 = Moment::simulated(base + 8_000, 8_000);
                s.slack
                    .poll_snapshot(t8, false, Some(&ps), false, || t8.offset(80));
                let t10 = Moment::simulated(base - 500, 10_000);
                s.slack
                    .poll_snapshot(t10, false, Some(&ps), false, || t10.offset(80));
                write_rows(
                    &store_path,
                    &[
                        ("huddleState STARTED,", row_offset),
                        ("sh_room_join,", row_offset),
                    ],
                    mtime_offset,
                );
                for ticks in [12_000, 14_000, 16_000] {
                    let now = Moment::simulated(base + ticks - 10_500, ticks);
                    s.slack
                        .poll_snapshot(now, true, Some(&ps), true, || now.offset(80));
                }
                let final_now = Moment::simulated(base + 18_000 - 10_500, 18_000);
                let update = s
                    .slack
                    .poll_snapshot(final_now, false, Some(&ps), false, || final_now.offset(80));
                assert_eq!(
                    update.view.in_huddle_with_capture(false),
                    expected_in_huddle,
                    "row={row_offset} mtime={mtime_offset}"
                );
            }
        }

        // [MTG-236][MTG-237][MTG-292][MTG-133]
        #[test]
        fn single_poll_audio_on_restore_reverts_provisional_join_and_keeps_confirmed_audio() {
            use std::io::Write;

            let setup = || {
                let s = Installs::running(&[STORE]);
                let base = s.base_ms;
                let store_path = s.path(STORE);
                let regular_path = s.path(REGULAR);
                fs::create_dir_all(store_path.parent().unwrap()).unwrap();
                fs::create_dir_all(regular_path.parent().unwrap()).unwrap();
                let write_rows = |path: &Path, rows: &[(&str, i64)], mtime: i64| {
                    let mut file = fs::File::create(path).unwrap();
                    writeln!(file, "info: ready").unwrap();
                    for (body, ms) in rows {
                        let stamp = Local
                            .timestamp_millis_opt(base + ms)
                            .unwrap()
                            .format("%m/%d/%y, %H:%M:%S:%3f");
                        writeln!(file, "[{stamp}] info: [HUDDLES] {body}").unwrap();
                    }
                    file.set_modified(
                        SystemTime::UNIX_EPOCH + Duration::from_millis((base + mtime) as u64),
                    )
                    .unwrap();
                };
                write_rows(
                    &regular_path,
                    &[
                        ("sh_room_leave,", 5_000),
                        ("huddleState NOT_STARTED,", 5_001),
                    ],
                    5_000,
                );
                let ps = [SlackProcess::from_image_path(
                    Some(STORE_EXE),
                    Some(base - 60_000),
                )];
                let mut watcher = s.slack;
                let t8 = Moment::simulated(base + 8_000, 8_000);
                watcher.poll_snapshot(t8, false, Some(&ps), false, || t8.offset(80));
                let t10 = Moment::simulated(base - 500, 10_000);
                watcher.poll_snapshot(t10, false, Some(&ps), false, || t10.offset(80));
                write_rows(
                    &store_path,
                    &[("huddleState STARTED,", 1_000), ("sh_room_join,", 1_001)],
                    1_000,
                );
                (s.root, base, store_path, ps, watcher)
            };

            // マイク単独・録音セッション単独の単発使用や確定前の停止では、元の時刻へ戻って終了する。
            for (mic, capture, active_polls) in [
                (true, false, 1usize),
                (false, true, 1),
                (true, false, 2),
                (false, true, 2),
            ] {
                let (_dir, base, store_path, ps, mut watcher) = setup();
                for (step, ticks) in [12_000, 14_000, 16_000].into_iter().enumerate() {
                    let now = Moment::simulated(base + ticks - 10_500, ticks);
                    let on = step < active_polls;
                    // 仮の換算を戻す前の、状態と参加の行の位置。
                    let restored: Vec<_> = watcher
                        .logs
                        .iter()
                        .flat_map(|log| [log.return_state, log.return_join])
                        .flatten()
                        .map(|(file, stamp)| (file, stamp.position, stamp.wall_ms))
                        .collect();
                    let update =
                        watcher.poll_snapshot(now, on && mic, Some(&ps), on && capture, || {
                            now.offset(80)
                        });
                    if !on {
                        assert!(
                            !update.view.in_huddle_with_capture(false),
                            "mic={mic} cap={capture} active_polls={active_polls} ticks={ticks}"
                        );
                    }
                    // [MTG-237] 音声が終わった回に、読み直し用の履歴も起動時の時計の換算に戻る。
                    // 状態の行は 1,000ms、参加の行は 1,001ms で、存在を確かめた時刻は起動時の 8,000ms。
                    if step == active_polls {
                        let history: Vec<_> = restored
                            .iter()
                            .map(|&(file, position, wall_ms)| {
                                (wall_ms - base, watcher.remembered(file, position, wall_ms))
                            })
                            .collect();
                        assert_eq!(
                            history,
                            [(1_000, Some((1_000, 8_000))), (1_001, Some((1_001, 8_000)))],
                            "mic={mic} cap={capture} active_polls={active_polls}"
                        );
                    }
                }
                // 再消失後の復帰でも、仮換算ではなく元の履歴の換算結果を使う。
                let hidden = store_path.with_extension("hidden");
                fs::rename(&store_path, &hidden).unwrap();
                for ticks in (18_000..=38_000).step_by(2_000) {
                    let now = Moment::simulated(base + ticks - 10_500, ticks);
                    watcher.poll_snapshot(now, false, Some(&ps), false, || now.offset(80));
                }
                fs::rename(&hidden, &store_path).unwrap();
                let now = Moment::simulated(base + 40_000 - 10_500, 40_000);
                let update = watcher.poll_snapshot(now, true, Some(&ps), true, || now.offset(80));
                assert!(!update.view.in_huddle_with_capture(true));
            }

            // マイク単独または録音セッション単独が 4 秒続けて確定した参加は、その後の無音でも維持する。
            for (mic, capture) in [(true, false), (false, true)] {
                let (_dir, base, _store_path, ps, mut watcher) = setup();
                for ticks in [12_000, 14_000, 16_000] {
                    let now = Moment::simulated(base + ticks - 10_500, ticks);
                    let update =
                        watcher.poll_snapshot(now, mic, Some(&ps), capture, || now.offset(80));
                    assert!(
                        update.view.in_huddle_with_capture(capture),
                        "mic={mic} cap={capture} ticks={ticks}"
                    );
                }
                let t18 = Moment::simulated(base + 18_000 - 10_500, 18_000);
                let update = watcher.poll_snapshot(t18, false, Some(&ps), false, || t18.offset(80));
                assert!(
                    update.view.in_huddle_with_capture(false),
                    "mic={mic} cap={capture}"
                );
            }
        }

        // [MTG-233]
        #[test]
        fn invalid_utf8_bytes_preserve_raw_file_positions() {
            use std::io::Write;

            let mut s = Installs::running(&[STORE]);
            let base = s.base_ms;
            let path = s.path(STORE);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let stamp = |ms: i64| {
                Local
                    .timestamp_millis_opt(base + ms)
                    .unwrap()
                    .format("%m/%d/%y, %H:%M:%S:%3f")
                    .to_string()
            };
            let state_row = format!(
                "[{}] info: [HUDDLES] \u{00}huddleState STARTED,\n",
                stamp(1_000)
            );
            let mut raw = vec![0xFFu8; 40];
            raw.push(b'\n');
            let state_pos = raw.len() as u64;
            raw.extend_from_slice(state_row.as_bytes());
            let join_pos = raw.len() as u64;
            let mut join_row = format!("[{}] info: [HUDDLES] ", stamp(1_001)).into_bytes();
            join_row.extend_from_slice(&[0xFF, 0xFE]);
            join_row.extend_from_slice(b" sh_room_join,\n");
            raw.extend_from_slice(&join_row);
            let total_len = raw.len() as u64;
            fs::File::create(&path).unwrap().write_all(&raw).unwrap();

            let (id, first_pos, first_at) = first_row_with_id(&path).unwrap();
            assert_eq!(first_pos, state_pos);
            assert_eq!(first_at, base + 1_000);

            let rows = Rows {
                previous_id: None,
                audio_active: false,
                read_ticks: 0,
                current_offset: 0,
                modified_ms: None,
                moved: false,
                prev_offset: 0,
                prev_bound: None,
                curr_bound: Some((join_pos, 5_000)),
                previous: Vec::new(),
                current: raw,
                identity: id,
            };
            let exact = rows.entries(&[(id, total_len)]);
            assert_eq!(exact[1].position, state_pos);
            assert_eq!(exact[2].position, join_pos);
            assert_eq!(exact[1].bound, Some(5_000));
            assert_eq!(exact[2].bound, None);
            assert!(exact.iter().all(|e| e.initial));
            let short = rows.entries(&[(id, total_len - 1)]);
            assert!(short[1].initial);
            assert!(!short[2].initial);

            // FileHistory::timing は位置と壁時計の両方の一致を要求する。
            let history = FileHistory {
                id,
                bound: None,
                join: Some(ReadStamp {
                    position: join_pos,
                    wall_ms: base + 1_001,
                    ticks: 1_001,
                    observed: 2_000,
                }),
                state: None,
                exit: None,
            };
            assert_eq!(history.timing(join_pos, base + 1_001), Some((1_001, 2_000)));
            assert_eq!(history.timing(join_pos + 1, base + 1_001), None);
            assert_eq!(history.timing(join_pos, base + 1_002), None);

            // 初回読み取りで 80ms かかっても、不正バイト後の既存行を追記と判定しない。
            let ps = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(base + 3_000),
            )];
            let now = Moment::simulated(base + 990, 8_000);
            let update = s
                .slack
                .poll_snapshot(now, false, Some(&ps), false, || now.offset(80));
            assert!(!update.view.in_huddle_with_capture(false));
            assert_eq!(s.slack.logs[0].state_read_ticks, Some(8_000));
            assert_eq!(
                s.slack.remembered(id, join_pos, base + 1_001),
                Some((8_011, 8_000))
            );
        }

        fn restart_in_gap_with_stale_shared_join(exited: bool) -> (Installs, PathBuf, PathBuf) {
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            let path = s.path(STORE);
            let kept = path.with_extension("kept");
            fs::rename(&path, &kept).unwrap();
            s.to(22);
            s.join(REGULAR, true);
            s.to(24);
            if exited {
                fs::rename(&kept, &path).unwrap();
                s.to(26);
                s.leave(STORE);
                s.to(28);
                fs::rename(&path, &kept).unwrap();
                s.to(30);
            } else {
                s.mic = false;
                s.to(30);
            }
            s.restart_app();
            (s, path, kept)
        }

        // [MTG-289][MTG-290][MTG-133]
        /// 専用ログ消失中の起動で共有ログの以前の参加しか無いとき、マイク単独または録音セッション単独の使用で 4 秒後に開始する。
        #[test]
        fn startup_gap_shared_join_starts_with_mic_or_capture_and_continues_after_confirm() {
            for (mic, capture_only) in [(true, false), (false, true)] {
                let (mut s, _, _) = restart_in_gap_with_stale_shared_join(false);
                // マイク単独では録音セッションの一覧が空でも開始する。
                s.unread_capture = mic.then_some(false);
                s.mic = mic;
                s.capture_only = capture_only;
                // 起動直後は 4 秒未満で開始せず、4 秒で確定する。
                s.to(34);
                assert!(s.events.is_empty(), "mic={mic} cap={capture_only}");
                s.to(36);
                assert_eq!(s.events, [(36, true)], "mic={mic} cap={capture_only}");
                // 開始確定後に音声使用が終わっても、そのまま録音を継続する。
                s.unread_capture = None;
                s.mic = false;
                s.capture_only = false;
                s.to(70);
                assert_eq!(s.events, [(36, true)], "mic={mic} cap={capture_only}");
                // 退出行で終了した後、音声未使用で他者の参加行だけが書かれても再開しない。
                s.write(REGULAR, &[("sh_room_leave,", s.wall())]);
                s.to(100);
                assert_eq!(
                    s.events,
                    [(36, true), (90, false)],
                    "mic={mic} cap={capture_only}"
                );
                s.write(REGULAR, &[("sh_room_join,", s.wall())]);
                s.to(130);
                assert_eq!(
                    s.events,
                    [(36, true), (90, false)],
                    "mic={mic} cap={capture_only}"
                );
            }

            // 開始確定前（2 秒）に音声使用が終われば録音を始めない。
            for (mic, capture_only) in [(true, false), (false, true)] {
                let (mut s, _, _) = restart_in_gap_with_stale_shared_join(true);
                s.unread_capture = mic.then_some(false);
                s.mic = mic;
                s.capture_only = capture_only;
                s.to(34);
                s.unread_capture = None;
                s.mic = false;
                s.capture_only = false;
                s.to(70);
                assert!(s.events.is_empty(), "mic={mic} cap={capture_only}");
            }
        }

        // [MTG-289][MTG-290][MTG-291]
        /// 専用ログ消失中の起動でマイクも録音セッションも未使用なら録音を始めず、他者の参加行だけでも始めない。
        #[test]
        fn startup_gap_shared_join_does_not_start_without_audio() {
            for peer_join_only in [false, true] {
                let (mut s, _, _) = restart_in_gap_with_stale_shared_join(true);
                s.to(36);
                if peer_join_only {
                    s.write(REGULAR, &[("sh_room_join,", s.wall())]);
                }
                s.to(80);
                assert!(
                    s.events.is_empty(),
                    "peer_join_only={peer_join_only} {:?}",
                    s.events
                );
            }
        }

        // [MTG-289][MTG-290][MTG-293][MTG-133]
        /// 未使用の状態からマイクか録音セッションの使用が始まったら、その時点から 4 秒で開始を判定する。
        #[test]
        fn startup_gap_shared_join_starts_when_audio_begins_later() {
            for (mic, capture_only) in [(true, false), (false, true)] {
                let (mut s, _, _) = restart_in_gap_with_stale_shared_join(false);
                s.to(40);
                assert!(s.events.is_empty());
                // 単発（2 秒）の音声使用では確定しない。
                s.unread_capture = mic.then_some(false);
                s.mic = mic;
                s.capture_only = capture_only;
                s.to(42);
                s.unread_capture = None;
                s.mic = false;
                s.capture_only = false;
                s.to(46);
                assert!(s.events.is_empty());
                // 48 秒から使用が始まり、50 秒では未確定、52 秒で確定する。
                s.unread_capture = mic.then_some(false);
                s.mic = mic;
                s.capture_only = capture_only;
                s.to(50);
                assert!(s.events.is_empty(), "mic={mic} cap={capture_only}");
                s.to(52);
                assert_eq!(s.events, [(52, true)], "mic={mic} cap={capture_only}");
            }
        }

        // [MTG-291]
        /// 起動し直した後に新しい参加の行が書かれたら、音声未使用でも新しい参加から 4 秒で確定する。
        #[test]
        fn startup_gap_new_join_after_restart_confirms_in_four_seconds() {
            let (mut s, _, _) = restart_in_gap_with_stale_shared_join(true);
            s.to(36);
            assert!(s.events.is_empty());
            s.join(REGULAR, false);
            s.to(40);
            assert!(s.events.is_empty());
            s.to(42);
            assert_eq!(s.events, [(42, true)]);

            // 新しい状態行が先、新しい参加行が次の回に書かれた場合は、参加行から 4 秒で確定する。
            let (mut s, _, _) = restart_in_gap_with_stale_shared_join(true);
            s.to(36);
            s.write(REGULAR, &[("huddleState STARTED,", s.wall())]);
            s.to(38);
            s.write(REGULAR, &[("sh_room_join,", s.wall())]);
            s.to(42);
            assert!(s.events.is_empty());
            s.to(44);
            assert_eq!(s.events, [(44, true)]);

            // 初回の確認中に追記された新しい参加は、音声未使用でも初回から候補になる。
            let mut s = Installs::running(&[STORE]);
            let base = s.base_ms;
            let store_path = s.path(STORE);
            let regular_path = s.path(REGULAR);
            fs::create_dir_all(store_path.parent().unwrap()).unwrap();
            fs::create_dir_all(regular_path.parent().unwrap()).unwrap();
            fs::write(&regular_path, "info: ready\n").unwrap();
            let ps = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(base - 60_000),
            )];
            let t0 = Moment::simulated(base + 10_000, 10_000);
            let appended = std::cell::Cell::new(false);
            let stamp = Local
                .timestamp_millis_opt(base + 10_000)
                .unwrap()
                .format("%m/%d/%y, %H:%M:%S:%3f")
                .to_string();
            let first = s.slack.poll_snapshot(t0, false, Some(&ps), false, || {
                if !appended.replace(true) {
                    use std::io::Write;
                    let mut file = OpenOptions::new().append(true).open(&regular_path).unwrap();
                    writeln!(file, "[{stamp}] info: [HUDDLES] huddleState STARTED,").unwrap();
                    writeln!(file, "[{stamp}] info: [HUDDLES] sh_room_join,").unwrap();
                }
                t0.offset(80)
            });
            assert!(first.view.in_huddle_with_capture(false));
        }

        // [MTG-292]
        /// 起動し直した後に専用のログが戻って参加中と分かった場合は、復帰の判定（MTG-217・MTG-218・MTG-220・MTG-236・MTG-237・
        /// MTG-254・MTG-272・MTG-274・MTG-281〜MTG-288）で開始し、空の復帰では開始しない。
        #[test]
        fn startup_gap_restored_dedicated_log_follows_mt050_rules() {
            // 専用ログに参加が残っていて復帰した場合は、音声未使用でも 4 秒で開始する。
            let mut s = both_logs(&[STORE]);
            s.capture = true;
            let path = s.path(STORE);
            let kept = path.with_extension("kept");
            s.to(22);
            s.join(STORE, false);
            s.to(26);
            fs::rename(&path, &kept).unwrap();
            s.to(28);
            s.restart_app();
            s.to(34);
            assert!(s.events.is_empty());
            fs::rename(&kept, &path).unwrap();
            s.to(38);
            assert!(s.events.is_empty());
            s.to(40);
            assert_eq!(s.events, [(40, true)]);

            // 専用ログが終了の行を含んで復帰した場合は開始しない。
            let (mut s, path, kept) = restart_in_gap_with_stale_shared_join(true);
            s.to(34);
            fs::rename(&kept, &path).unwrap();
            s.to(60);
            assert!(s.events.is_empty());

            // 終了が切り替わって消えた空の専用ログが復帰した場合も、音声未使用なら開始しない。
            let (mut s, path, _) = restart_in_gap_with_stale_shared_join(false);
            s.to(34);
            fs::write(&path, "info: ready\n").unwrap();
            s.to(60);
            assert!(s.events.is_empty());
        }

        // [MTG-217]
        /// 専用ログが存在する起動、専用ログのフォルダが無い起動、通常版だけの起動は音声未使用でも開始する。
        #[test]
        fn non_gap_restarts_continue_to_start_without_audio() {
            // 専用ログが存在する起動。
            let mut s = both_logs(&[STORE]);
            s.to(22);
            s.join(STORE, false);
            s.to(26);
            s.restart_app();
            s.to(32);
            assert_eq!(s.events, [(32, true)]);

            // 専用ログのフォルダ自体が無い Store 版の起動。
            let mut s = Installs::running(&[STORE]);
            s.write(REGULAR, &[]);
            s.to(22);
            s.join(REGULAR, false);
            s.to(26);
            s.restart_app();
            s.to(32);
            assert_eq!(s.events, [(32, true)]);

            // 通常版だけが動く起動。
            let mut s = Installs::running(&[REGULAR]);
            s.write(REGULAR, &[]);
            s.to(22);
            s.join(REGULAR, false);
            s.to(26);
            s.restart_app();
            s.to(32);
            assert_eq!(s.events, [(32, true)]);

            // 別のパッケージ版の専用ログが欠けていても、存在する専用ログの参加は音声未使用で開始する。
            let mut s = both_logs(&[STORE]);
            let msix_log = package_log(
                &s.root
                    .path()
                    .join("local/Packages/com.tinyspeck.slackdesktop_fedc765432109"),
            );
            fs::create_dir_all(msix_log.parent().unwrap()).unwrap();
            s.running.push((Some(MSIX_EXE), Some(-100)));
            s.to(22);
            s.join(STORE, false);
            s.to(26);
            s.restart_app();
            s.to(32);
            assert_eq!(s.events, [(32, true)]);
        }

        // [MTG-290][MTG-167]
        /// 専用ログ消失中の起動で音声使用が始まる前後の記録を再生しても、実測と同じ結果になる。
        #[test]
        fn startup_gap_audio_start_matches_record_replay() {
            let (mut s, _, _) = restart_in_gap_with_stale_shared_join(false);
            s.recorder = Default::default();
            s.to(40);
            assert!(s.replayed().is_empty());
            s.mic = true;
            s.to(50);
            assert_eq!(s.events, [(46, true)]);
            assert_eq!(s.replayed(), [true]);
        }

        // [MTG-291]
        /// 起動時に参加の行が無く状態の行だけがあった場合は、起動後の最初の参加の行から 4 秒で開始する。
        /// 起動前に古い参加が残っていた場合は、他者の参加の行だけでは開始しない。
        #[test]
        fn startup_gap_initial_state_only_starts_on_first_join() {
            // 起動前に状態の行だけがあり、起動後に最初の参加の行が書かれる場合。
            let mut s = Installs::running(&[STORE]);
            fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            s.write(REGULAR, &[("huddleState STARTED,", 31)]);
            s.now = 30;
            s.to(32);
            assert!(s.events.is_empty());
            s.write(REGULAR, &[("sh_room_join,", 33)]);
            s.to(36);
            assert!(s.events.is_empty());
            s.to(38);
            assert_eq!(s.events, [(38, true)]);

            // 起動前の古い参加が終了状態の後に新しい状態の行へ進み、起動後に最初の参加の行が書かれる場合。
            let mut s = Installs::running(&[STORE]);
            fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 11),
                    ("sh_room_leave,", 20),
                    ("huddleState NOT_STARTED,", 20),
                    ("huddleState STARTED,", 31),
                ],
            );
            s.now = 30;
            s.to(32);
            assert!(s.events.is_empty());
            s.write(REGULAR, &[("sh_room_join,", 33)]);
            s.to(36);
            assert!(s.events.is_empty());
            s.to(38);
            assert_eq!(s.events, [(38, true)]);

            // Slack の再起動前の古い参加と起動前の新しい状態の行があり、起動後に最初の参加の行が書かれる場合。
            let mut s = Installs::running(&[STORE]);
            fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            s.running = vec![(Some(STORE_EXE), Some(15))];
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 11),
                    ("huddleState STARTED,", 31),
                ],
            );
            s.now = 30;
            s.to(32);
            assert!(s.events.is_empty());
            s.write(REGULAR, &[("sh_room_join,", 33)]);
            s.to(36);
            assert!(s.events.is_empty());
            s.to(38);
            assert_eq!(s.events, [(38, true)]);

            // 対照: 起動前の古い参加に状態の行や他者の退出が続いていても、起動後の参加の行だけでは開始しない。
            for extra in [
                &[("huddleState STARTED,", 12)][..],
                &[("sh_room_leave,", 12)][..],
                &[("sh_room_leave,", 12), ("huddleState STARTED,", 13)][..],
            ] {
                let mut s = Installs::running(&[STORE]);
                fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
                let mut rows = vec![("huddleState STARTED,", 10), ("sh_room_join,", 11)];
                rows.extend_from_slice(extra);
                s.write(REGULAR, &rows);
                s.now = 30;
                s.to(32);
                s.write(REGULAR, &[("sh_room_join,", 33)]);
                s.to(70);
                assert!(s.events.is_empty(), "extra={extra:?} {:?}", s.events);
            }
        }

        // [MTG-291][MTG-167]
        /// 未参加状態や状態未取得の間に他者の参加と退出があった後、状態と本人の参加の間で起動し直しても開始する。
        #[test]
        fn startup_gap_idle_peer_join_before_split_start_still_starts() {
            // NOT_STARTED 中の他者の参加・退出の後、STARTED と本人の参加の間で起動し直す場合。
            // poll_with_processes・poll_with_processes_live・poll_snapshot・replay のすべてで一致する。
            for (clock_shifted, read_delay) in [
                (false, None),
                (true, None),
                (false, Some((0, 0))),
                (false, Some((80, 80))),
            ] {
                let mut s = Installs::running(&[STORE]);
                s.clock_shifted = clock_shifted;
                s.read_delay = read_delay;
                s.recorder = Default::default();
                fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
                s.write(
                    REGULAR,
                    &[
                        ("huddleState NOT_STARTED,", 10),
                        ("sh_room_join,", 11),
                        ("sh_room_leave,", 20),
                        ("huddleState STARTED,", 31),
                    ],
                );
                s.now = 30;
                s.to(32);
                assert!(
                    s.events.is_empty(),
                    "shifted={clock_shifted} delay={read_delay:?}"
                );
                s.write(REGULAR, &[("sh_room_join,", 33)]);
                s.to(36);
                assert!(
                    s.events.is_empty(),
                    "shifted={clock_shifted} delay={read_delay:?}"
                );
                s.to(38);
                assert_eq!(
                    s.events,
                    [(38, true)],
                    "shifted={clock_shifted} delay={read_delay:?}"
                );
                assert_eq!(
                    s.replayed(),
                    [true],
                    "shifted={clock_shifted} delay={read_delay:?}"
                );
            }

            // 未参加の各種状態で他者が参加したまま退出せず、その後 STARTED と本人の参加の間で起動した場合。
            for state in ["NOT_STARTED", "PENDING", "SURVEY", "ENDING"] {
                let mut s = Installs::running(&[STORE]);
                fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
                let state_row = format!("huddleState {state},");
                s.write(
                    REGULAR,
                    &[
                        (state_row.as_str(), 10),
                        ("sh_room_join,", 11),
                        ("huddleState STARTED,", 31),
                    ],
                );
                s.now = 30;
                // 本人の参加の行が書かれる前は、他者の参加の行だけでは開始しない。
                s.to(36);
                assert!(s.events.is_empty(), "state={state} {:?}", s.events);
                s.write(REGULAR, &[("sh_room_join,", 37)]);
                s.to(40);
                assert!(s.events.is_empty(), "state={state} {:?}", s.events);
                s.to(42);
                assert_eq!(s.events, [(42, true)], "state={state}");
            }

            // 状態未取得のまま他者の参加があった後に STARTED と本人の参加の間で起動した場合。
            let mut s = Installs::running(&[STORE]);
            fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            s.write(
                REGULAR,
                &[("sh_room_join,", 11), ("huddleState STARTED,", 31)],
            );
            s.now = 30;
            s.to(32);
            assert!(s.events.is_empty());
            s.write(REGULAR, &[("sh_room_join,", 33)]);
            s.to(36);
            assert!(s.events.is_empty());
            s.to(38);
            assert_eq!(s.events, [(38, true)]);

            // Slack 再起動前の古い STARTED の後に再起動後の他者の参加があり、続けて STARTED と本人の参加の間で起動した場合。
            let mut s = Installs::running(&[STORE]);
            fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            s.running = vec![(Some(STORE_EXE), Some(15))];
            s.write(
                REGULAR,
                &[
                    ("huddleState STARTED,", 10),
                    ("sh_room_join,", 16),
                    ("huddleState STARTED,", 31),
                ],
            );
            s.now = 30;
            s.to(32);
            assert!(s.events.is_empty());
            s.write(REGULAR, &[("sh_room_join,", 33)]);
            s.to(36);
            assert!(s.events.is_empty());
            s.to(38);
            assert_eq!(s.events, [(38, true)]);
        }

        // [MTG-233][MTG-291]
        /// 初回の確認中に追記された状態と参加は、所要時間が 0・1・80 ミリ秒のいずれでも 4 秒後に開始する。
        #[test]
        fn startup_gap_append_during_initial_poll_starts_regardless_of_delay() {
            use crate::meetings::{MeetingEvent, Observation};
            use std::io::Write;

            for delay_ms in [0i64, 1, 80] {
                let mut s = Installs::running(&[STORE]);
                let base = s.base_ms;
                let store_path = s.path(STORE);
                let regular_path = s.path(REGULAR);
                fs::create_dir_all(store_path.parent().unwrap()).unwrap();
                fs::create_dir_all(regular_path.parent().unwrap()).unwrap();
                fs::write(&regular_path, "info: ready\n").unwrap();
                let ps = [SlackProcess::from_image_path(
                    Some(STORE_EXE),
                    Some(base - 60_000),
                )];
                let t0 = Moment::simulated(base + 10_000, 10_000);
                let appended = std::cell::Cell::new(false);
                let stamp = Local
                    .timestamp_millis_opt(base + 10_000)
                    .unwrap()
                    .format("%m/%d/%y, %H:%M:%S:%3f")
                    .to_string();
                let mut events = Vec::new();
                for step in [0i64, 2_000, 4_000, 6_000, 8_000] {
                    let now = t0.offset(step);
                    let update = s.slack.poll_snapshot(now, false, Some(&ps), false, || {
                        if step == 0 && !appended.replace(true) {
                            let mut file =
                                OpenOptions::new().append(true).open(&regular_path).unwrap();
                            writeln!(file, "[{stamp}] info: [HUDDLES] huddleState STARTED,")
                                .unwrap();
                            writeln!(file, "[{stamp}] info: [HUDDLES] sh_room_join,").unwrap();
                        }
                        now.offset(delay_ms)
                    });
                    let obs = Observation {
                        slack: Some(update.view),
                        ..Observation::default()
                    };
                    if let Some(event) = s.tracker.observe_live(&obs, None, now) {
                        events.push((step, matches!(event, MeetingEvent::Started { .. })));
                    }
                }
                assert_eq!(events, [(4_000, true)], "delay_ms={delay_ms}");
            }

            // 対照: 初回の所要時間が 0 ミリ秒でも、確認前からあった行では開始しない。
            let mut s = Installs::running(&[STORE]);
            let base = s.base_ms;
            let store_path = s.path(STORE);
            fs::create_dir_all(store_path.parent().unwrap()).unwrap();
            s.write(
                REGULAR,
                &[("huddleState STARTED,", 10), ("sh_room_join,", 10)],
            );
            let ps = [SlackProcess::from_image_path(
                Some(STORE_EXE),
                Some(base - 60_000),
            )];
            let t0 = Moment::simulated(base + 10_000, 10_000);
            let mut events = Vec::new();
            for step in [0i64, 2_000, 4_000, 6_000, 8_000] {
                let now = t0.offset(step);
                let update = s.slack.poll_snapshot(now, false, Some(&ps), false, || now);
                let obs = Observation {
                    slack: Some(update.view),
                    ..Observation::default()
                };
                if let Some(event) = s.tracker.observe_live(&obs, None, now) {
                    events.push((step, matches!(event, MeetingEvent::Started { .. })));
                }
            }
            assert!(events.is_empty(), "{events:?}");
        }

        // [MTG-217]
        /// 起動時に専用フォルダが無かった場合は、起動後に専用フォルダと空の専用ログができても開始判定を保つ。
        #[test]
        fn startup_without_dedicated_folder_keeps_starting_after_folder_appears() {
            let mut s = Installs::running(&[STORE]);
            s.write(REGULAR, &[]);
            s.to(22);
            s.join(REGULAR, false);
            s.to(26);
            s.restart_app();
            s.to(28);
            assert!(s.events.is_empty());
            fs::create_dir_all(s.path(STORE).parent().unwrap()).unwrap();
            s.to(30);
            s.write(STORE, &[]);
            s.to(32);
            assert_eq!(s.events, [(32, true)]);
            s.to(80);
            assert_eq!(s.events, [(32, true)]);
        }

        // [MTG-292]
        /// 復帰した専用ログの新しい参加だけで開始を確定しても、共有ログの古い参加には確定済みの印を付けない。
        #[test]
        fn startup_gap_restored_package_confirm_does_not_confirm_shared_log() {
            let (mut s, path, _) = restart_in_gap_with_stale_shared_join(false);
            s.to(34);
            assert!(s.events.is_empty());
            s.join(STORE, false);
            s.to(40);
            assert_eq!(s.events, [(40, true)]);
            let regular = s
                .slack
                .logs
                .iter()
                .find(|log| log.install == Some(SlackInstall::Regular))
                .unwrap();
            assert!(!regular.startup_gap_confirmed);
            // 専用ログが再び消失して外れても、共有ログの古い参加を引き継がずに終了する。
            fs::remove_file(&path).unwrap();
            s.to(100);
            assert_eq!(s.events, [(40, true), (80, false)]);
        }
    }
}
