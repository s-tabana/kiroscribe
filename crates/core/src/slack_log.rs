//! Slack のデスクトップ版のログを読み、ハドルへの参加を判定する。
//!
//! ログは 2 秒ごとに開き、前回の続きから最後の改行まで読んで、すぐ閉じる。
//! 開いているあいだは、読み取り・書き込み・削除を共有し、Slack がファイルを回すのを妨げない。
//! 行から残すのは、参加と退出の別、`huddleState` の状態の名前、行の時刻だけ。
//! チームやチャンネルの ID、参加者の数、ほかの行は、読んだらすぐ捨てる。
//! `huddleState` の状態の名前は、参加中の判定に使う（退出の行のあとと、マイクへの切り替えを含む）。

use crate::meetings::DEFAULT_END_GRACE_MS;
use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// ログが見つからない間に探し直す間隔（ミリ秒）。
/// 監視中に別の場所の新しいログを確認する間隔にも使う。
pub const SEARCH_INTERVAL_MS: i64 = 60_000;
/// 参加中でないのに Slack がマイクを使い続けたら、マイクの使用で判定するまでの時間（ミリ秒）。
pub const MIC_FALLBACK_MS: i64 = 60_000;
/// 監視中のログのファイルが一時的に見つからなくなってから、マイクの使用での判定へ切り替えるまでの猶予（ミリ秒）。
pub const MISSING_GRACE_MS: i64 = 20_000;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackMode {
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackView {
    pub mode: SlackMode,
    pub reason: Option<SlackFallbackReason>,
    /// 最後の参加または退出。`huddleState` では置き換えない。
    pub room: Option<SlackKept>,
    /// 直近に残した行（参加、退出、`huddleState` のどれか）。
    pub last_line: Option<SlackKept>,
    /// 直近の `huddleState` の状態の名前。
    pub huddle_state: Option<String>,
    /// 参加の行の時刻より前から、`slack.exe` が動いている。
    pub slack_running_before_join: bool,
}

impl SlackView {
    /// ログの参加または退出。`running_before_join` は、参加の行の時刻より前から slack.exe が動いているか。
    pub fn log_room(kind: SlackLineKind, at_text: &str, running_before_join: bool) -> Self {
        let kept = SlackKept {
            kind,
            at_text: Some(at_text.to_string()),
        };
        Self {
            mode: SlackMode::Log,
            reason: None,
            room: Some(kept.clone()),
            last_line: Some(kept),
            huddle_state: None,
            slack_running_before_join: running_before_join,
        }
    }

    /// `huddleState` の状態の名前を設定する。
    pub fn with_huddle_state(mut self, state: impl Into<String>) -> Self {
        self.huddle_state = Some(state.into());
        self
    }

    /// マイクの使用で判定する。
    pub fn microphone(reason: SlackFallbackReason) -> Self {
        Self {
            mode: SlackMode::Microphone,
            reason: Some(reason),
            room: None,
            last_line: None,
            huddle_state: None,
            slack_running_before_join: false,
        }
    }

    /// テストだけが使う。録音セッションは見ていないものとして、参加中かを返す。
    ///
    /// 参加の行があり、その時刻より前から `slack.exe` が動いているときは参加中。
    /// 退出の行のあとに続ける条件は [`Self::in_huddle_with_capture`]。
    #[cfg(test)]
    pub fn in_huddle(&self) -> bool {
        self.in_huddle_with_capture(false)
    }

    /// 参加中か。
    ///
    /// 参加の行があり、その時刻より前から slack.exe が動いているときは、次のどちらかで参加中とする。
    /// - 直近の `huddleState` が `STARTED` である（録音セッションの Active は必須にしない）。
    /// - `huddleState` が未取得であり、`slack_capture_active` が真である。
    ///
    /// `STARTED` 以外の状態が観測されているときは参加中にしない。
    /// 退出の行があるときは、参加の行の時刻より前から slack.exe が動いていて、
    /// `huddleState` が `STARTED` で `slack_capture_active` が真のときだけ参加中とする。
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

impl SlackLogLocation {
    pub(crate) fn from_image_path(path: &str) -> Self {
        SlackInstall::from_image_path(path).location()
    }
}

/// 1 回分の読み取りの結果。判定方法やログの場所が変わった回だけ、その変更を返す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackUpdate {
    pub view: SlackView,
    pub switched_to_microphone: Option<SlackFallbackReason>,
    pub returned_to_log: bool,
    /// 最後に読めた場所と異なるログを読み始めた回の、切り替え先の種類。
    pub switched_log_location: Option<SlackLogLocation>,
}

/// 実行ファイルのパスから判定したインストール先と起動時刻。
#[derive(Default)]
pub struct SlackProcess {
    install: Option<SlackInstall>,
    started_ms: Option<i64>,
}

impl SlackProcess {
    /// 実行ファイルのパスをインストール先に変換し、起動時刻（UNIX ミリ秒）と合わせる。
    pub fn from_image_path(path: Option<&str>, started_ms: Option<i64>) -> Self {
        Self {
            install: path.map(SlackInstall::from_image_path),
            started_ms,
        }
    }

    #[cfg(any(feature = "e2e", test))]
    pub fn simulated(started_ms: i64) -> Self {
        Self {
            install: None,
            started_ms: Some(started_ms),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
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

#[derive(PartialEq, Eq)]
enum PackageLog {
    Unknown,
    Roaming,
    Dedicated { missing_since_ms: Option<i64> },
}

struct LogFile {
    path: PathBuf,
    install: Option<SlackInstall>,
}

/// マイクを使用している Slack の種類。パスとパッケージ名は保持しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackMic {
    Off,
    Only(SlackLogLocation),
    /// 複数の種類が使用中、または種類の情報が無い。
    Unspecified,
}

impl From<bool> for SlackMic {
    fn from(in_use: bool) -> Self {
        if in_use {
            Self::Unspecified
        } else {
            Self::Off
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

/// ログの場所、読み取り位置、参加の状態を持つ。会議の検出のスレッドだけが使う。
pub struct SlackWatcher {
    roots: LogRoots,
    log: Option<LogFile>,
    /// 分割後、終了の猶予まで参加判定から除く側。
    other_during_split: Option<SlackInstall>,
    /// 通常版と専用ログの切り替えに時間差がある場合の、共有ログの識別と読み取り位置。
    pending_rotation: Option<(FileId, u64)>,
    /// 分割前の共有ログは、参加した側の再検索でだけ読み直す。
    shared_log: Option<(FileId, SlackInstall)>,
    /// 参加中になったときの行の時刻と、直近でマイクを単独使用した側。
    own_join_ms: Option<i64>,
    mic_location: Option<SlackLogLocation>,
    /// 通常版のログを監視している間の、パッケージごとの書き込み先。
    package_logs: HashMap<SlackInstall, PackageLog>,
    /// 最後に読めたログのインストール先。ログが一時的に見つからない間も保持する。
    last_read_install: Option<SlackInstall>,
    identity: Option<FileId>,
    offset: u64,
    caught_up: bool,
    last_search_ms: Option<i64>,
    /// 監視中のログのファイルが最初に見つからなくなった時刻（UNIX ミリ秒）。
    missing_since_ms: Option<i64>,
    mode: SlackMode,
    reason: Option<SlackFallbackReason>,
    room: Option<SlackKept>,
    last_line: Option<SlackKept>,
    huddle_state: Option<String>,
    /// 直近の `huddleState` の行の時刻（UNIX ミリ秒）。時刻の無い行では `None`。
    huddle_state_at_ms: Option<i64>,
    /// 監視中のログと同じインストール先にあり得るプロセスの起動時刻。
    slack_started_ms: Option<i64>,
    slack_running_before_join: bool,
    /// 直近の `huddleState` の行の時刻より前から `slack.exe` が動いているか（時刻の無い行では真）。
    slack_running_before_huddle_state: bool,
    /// 最後に受けた参加の行の時刻（UNIX ミリ秒）。退出では消さない。
    join_at_ms: Option<i64>,
    /// ログで最後に参加中と判定した時刻（UNIX ミリ秒）。
    /// マイクで判定している間は、Slack がマイクを使っている時刻を含む。
    /// 終了の猶予（20 秒）の間に別の場所のログへ切り替えないために持つ。
    last_in_huddle_ms: Option<i64>,
    mic_since_ms: Option<i64>,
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
            log: None,
            other_during_split: None,
            pending_rotation: None,
            shared_log: None,
            own_join_ms: None,
            mic_location: None,
            package_logs: HashMap::new(),
            last_read_install: None,
            identity: None,
            offset: 0,
            caught_up: false,
            last_search_ms: None,
            missing_since_ms: None,
            mode: SlackMode::Log,
            reason: None,
            room: None,
            last_line: None,
            huddle_state: None,
            huddle_state_at_ms: None,
            slack_started_ms: None,
            slack_running_before_join: false,
            slack_running_before_huddle_state: false,
            join_at_ms: None,
            last_in_huddle_ms: None,
            mic_since_ms: None,
        }
    }

    /// テストだけが使う。録音セッションは見ていないものとして、ログを 1 回読む。
    ///
    /// `now_ms` は調べた時刻、`slack_mic` は Slack がマイクを使っているか、
    /// `slack_exe_started_ms` は動いている `slack.exe` のうち最も早い起動時刻（UNIX ミリ秒。無ければ `None`）。
    #[cfg(test)]
    pub fn poll(
        &mut self,
        now_ms: i64,
        slack_mic: bool,
        slack_exe_started_ms: Option<i64>,
    ) -> SlackUpdate {
        self.poll_with_capture(now_ms, slack_mic, slack_exe_started_ms, false)
    }

    #[cfg(test)]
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

    /// ログを 1 回読む。`slack_capture_active` は、その回の読み取りで slack.exe の録音セッションが Active か。
    ///
    /// 真のときは、`huddleState` が `STARTED` の退出の行だけでは参加中をやめない。
    pub fn poll_with_processes(
        &mut self,
        now_ms: i64,
        mic: impl Into<SlackMic>,
        processes: &[SlackProcess],
        slack_capture_active: bool,
    ) -> SlackUpdate {
        let mic = mic.into();
        let slack_mic = mic != SlackMic::Off;
        let mut flags = PollFlags {
            capture_active: slack_capture_active,
            require_current_join: !slack_mic
                && !slack_capture_active
                && processes
                    .iter()
                    .any(|p| p.install == Some(SlackInstall::Regular))
                && processes.iter().any(|p| {
                    matches!(
                        p.install,
                        Some(SlackInstall::Store(_) | SlackInstall::Msix(_))
                    )
                }),
            joined: self.view().in_huddle_with_capture(slack_capture_active),
            ..PollFlags::default()
        };
        let prev_mode = self.mode;
        let prev_reason = self.reason;
        if flags.joined {
            self.remember_mic(mic);
        }
        let may_be_continuing = prev_mode == SlackMode::Log
            && self.is_huddle_protected(now_ms, slack_mic, slack_capture_active);
        let path = self.ensure_path(now_ms);
        if may_be_continuing && matches!(path, PathState::Ready) {
            self.follow_shared_log(processes, &mut flags);
        }
        self.refresh_start(now_ms, processes, may_be_continuing, &mut flags);
        match path {
            PathState::Ready => self.read_ready_path(now_ms, processes, &mut flags),
            PathState::HoldMissing => {}
            PathState::Missing => {
                self.switch_to_mic(SlackFallbackReason::NotFound, &mut flags);
            }
        }
        self.refresh_running(&mut flags);
        self.update_huddle_grace(now_ms, slack_mic, slack_capture_active);
        if flags.switched.is_none()
            && self.maybe_switch_to_newer_log(now_ms, slack_mic, slack_capture_active)
        {
            self.refresh_start(now_ms, processes, false, &mut flags);
            self.read_ready_path(now_ms, processes, &mut flags);
            self.refresh_running(&mut flags);
            self.update_huddle_grace(now_ms, slack_mic, slack_capture_active);
        }
        self.consider_mic(now_ms, slack_mic, slack_capture_active, &mut flags);
        if self.mode == SlackMode::Microphone {
            self.update_huddle_grace(now_ms, slack_mic, slack_capture_active);
        }
        if flags.joined {
            self.remember_mic(mic);
        } else if self.last_in_huddle_ms.is_none() {
            self.own_join_ms = None;
            self.mic_location = None;
            self.other_during_split = None;
            self.pending_rotation = None;
        }
        let was_mic = prev_mode == SlackMode::Microphone;
        if self.mode == SlackMode::Log || (was_mic && self.reason == prev_reason) {
            flags.switched = None;
        }
        SlackUpdate {
            view: self.view(),
            switched_to_microphone: flags.switched,
            returned_to_log: was_mic && self.mode == SlackMode::Log,
            switched_log_location: if flags.read_log {
                self.take_log_switch()
            } else {
                None
            },
        }
    }

    fn remember_mic(&mut self, mic: SlackMic) {
        if let SlackMic::Only(location) = mic {
            self.mic_location = Some(location);
        }
    }

    /// マイクで判別できないときは、参加前から動いていたのがパッケージ版だけかを調べる。
    fn joined_package(
        &self,
        package: &SlackInstall,
        processes: &[SlackProcess],
        join: i64,
    ) -> bool {
        if let Some(location) = self.mic_location {
            return location == package.location();
        }
        if processes
            .iter()
            .any(|p| p.install.is_none() || p.started_ms.is_none())
        {
            return false;
        }
        let running_before = |install: &SlackInstall| {
            processes.iter().any(|p| {
                p.install.as_ref() == Some(install) && p.started_ms.is_some_and(|at| at < join)
            })
        };
        running_before(package) && !running_before(&SlackInstall::Regular)
    }

    /// 元のファイルの移動先にかかわらず、参加した側のログで退出を追う。
    fn follow_shared_log(&mut self, processes: &[SlackProcess], flags: &mut PollFlags) {
        let (LogRoots::System { local_app_data, .. }, Some(log), Some(old), Some(join)) =
            (&self.roots, &self.log, self.identity, self.own_join_ms)
        else {
            return;
        };
        if self.other_during_split.is_some()
            || log.install != Some(SlackInstall::Regular)
            || self.package_logs.is_empty()
        {
            return;
        }
        flags.regular_file = Some(open_shared(&log.path));
        let Some(Ok(file)) = &flags.regular_file else {
            return;
        };
        let Ok(current) = file_identity(file) else {
            return;
        };
        let rotated = current != old;
        let (old, read_from) = if rotated {
            (old, self.offset)
        } else if let Some(pending) = self.pending_rotation.filter(|(id, _)| *id != current) {
            pending
        } else {
            return;
        };
        let original = |path: &Path| {
            open_shared(&path.with_file_name(ROTATED_FILE_NAME))
                .ok()
                .filter(|file| file_identity(file).ok() == Some(old))
        };
        let packages = local_app_data.join("Packages");
        for (install, location) in &self.package_logs {
            let Some(path) = install.dedicated_log(&packages) else {
                continue;
            };
            let was_shared = *location == PackageLog::Roaming
                || self.pending_rotation.is_some_and(|(id, _)| id == old);
            let previous = if rotated { original(&path) } else { None };
            let previous = previous.or_else(|| {
                if was_shared && path.is_file() {
                    original(&log.path)
                } else {
                    None
                }
            });
            let Some(previous) = previous else { continue };
            // 識別を確認したファイルをそのまま読み、失敗した場合は次の回に再試行する。
            let (rest, offset) = match read_to_end(&previous, read_from) {
                Ok(chunk) => chunk,
                Err(err) => {
                    flags.regular_file = Some(Err(err));
                    return;
                }
            };
            self.pending_rotation = None;
            if self.joined_package(install, processes, join) {
                self.shared_log = Some((old, install.clone()));
                flags.regular_file = None;
                self.identity = Some(old);
                self.offset = offset;
                self.log = Some(LogFile {
                    path,
                    install: Some(install.clone()),
                });
                self.other_during_split = Some(SlackInstall::Regular);
                self.package_logs.clear();
            } else {
                self.shared_log = Some((old, SlackInstall::Regular));
                self.other_during_split = Some(install.clone());
                if rotated {
                    self.offset = offset;
                }
            }
            flags.shared_tail = Some(rest);
            break;
        }
    }

    fn take_log_switch(&mut self) -> Option<SlackLogLocation> {
        let install = self.log.as_ref()?.install.as_ref()?;
        if !self.caught_up || self.last_read_install.as_ref() == Some(install) {
            return None;
        }
        self.last_read_install
            .replace(install.clone())
            .map(|_| install.location())
    }

    fn read_ready_path(&mut self, now_ms: i64, processes: &[SlackProcess], flags: &mut PollFlags) {
        flags.read_log = false;
        if let Some(rest) = flags.shared_tail.take() {
            self.ingest(&rest, flags);
        }
        match self.read(flags) {
            Ok(()) => {
                flags.read_log = true;
                self.missing_since_ms = None;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match self.on_watched_path_missing(now_ms) {
                    PathState::Ready => {
                        self.refresh_start(now_ms, processes, false, flags);
                        if self.read(flags).is_ok() {
                            flags.read_log = true;
                            self.missing_since_ms = None;
                        }
                    }
                    PathState::HoldMissing => {}
                    PathState::Missing => {
                        self.switch_to_mic(SlackFallbackReason::NotFound, flags);
                    }
                }
            }
            Err(_) => {
                // 読めなかったときは、開いたファイルを閉じたうえで、前の位置のまま次の回にやり直す。
            }
        }
    }

    fn is_meeting_active(&self, slack_mic: bool, slack_capture_active: bool) -> bool {
        let view = self.view();
        view.in_huddle_with_capture(slack_capture_active) || (view.uses_microphone() && slack_mic)
    }

    fn update_huddle_grace(&mut self, now_ms: i64, slack_mic: bool, slack_capture_active: bool) {
        if self.log.is_none() {
            self.last_in_huddle_ms = None;
            return;
        }
        if self.is_meeting_active(slack_mic, slack_capture_active) {
            self.last_in_huddle_ms = Some(now_ms);
        } else if self
            .last_in_huddle_ms
            .is_some_and(|at| now_ms.saturating_sub(at) >= DEFAULT_END_GRACE_MS)
        {
            self.last_in_huddle_ms = None;
        }
    }

    fn is_huddle_protected(
        &self,
        now_ms: i64,
        slack_mic: bool,
        slack_capture_active: bool,
    ) -> bool {
        self.is_meeting_active(slack_mic, slack_capture_active)
            || self
                .last_in_huddle_ms
                .is_some_and(|at| now_ms.saturating_sub(at) < DEFAULT_END_GRACE_MS)
    }

    /// 自動検出をオフにしても、進行中の会議とログの切り替えの猶予は維持する。
    pub fn clear_package_logs_if_idle(&mut self) -> bool {
        self.pending_rotation = None;
        if self.last_in_huddle_ms.is_some() || self.missing_since_ms.is_some() {
            return false;
        }
        self.package_logs.clear();
        true
    }

    fn refresh_package_logs(&mut self, now_ms: i64, processes: &[SlackProcess]) {
        let (LogRoots::System { local_app_data, .. }, Some(log)) = (&self.roots, &self.log) else {
            return;
        };
        if log.install != Some(SlackInstall::Regular) || self.missing_since_ms.is_some() {
            return;
        }
        for install in processes
            .iter()
            .filter_map(|process| process.install.as_ref())
        {
            if *install != SlackInstall::Regular {
                self.package_logs
                    .entry(install.clone())
                    .or_insert(PackageLog::Unknown);
            }
        }
        let packages = local_app_data.join("Packages");
        for (install, location) in &mut self.package_logs {
            let Some(path) = install.dedicated_log(&packages) else {
                continue;
            };
            match path.try_exists() {
                // 監視先の確認後に元のファイルが移動した場合も、直前の対応を保つ。
                Ok(true) if !log.path.is_file() => {}
                Ok(true) => {
                    // 専用ログが先にできたときも、通常版の切り替え時に同じファイルか確かめる。
                    if *location == PackageLog::Roaming
                        && self.own_join_ms.is_some()
                        && self.other_during_split.is_none()
                        && self.pending_rotation.is_none()
                    {
                        self.pending_rotation = self.identity.map(|id| (id, self.offset));
                    }
                    *location = PackageLog::Dedicated {
                        missing_since_ms: None,
                    }
                }
                Ok(false) => {
                    if let PackageLog::Dedicated { missing_since_ms } = location {
                        let since = *missing_since_ms.get_or_insert(now_ms);
                        if now_ms.saturating_sub(since) < MISSING_GRACE_MS {
                            continue;
                        }
                    }
                    *location = PackageLog::Roaming;
                }
                Err(_) => match location {
                    PackageLog::Dedicated { missing_since_ms } => *missing_since_ms = None,
                    _ => *location = PackageLog::Unknown,
                },
            }
        }
    }

    /// 参加の行を読む前に、監視先に対応するプロセスの起動時刻を調べる。
    fn refresh_start(
        &mut self,
        now_ms: i64,
        processes: &[SlackProcess],
        may_be_continuing: bool,
        flags: &mut PollFlags,
    ) {
        self.refresh_package_logs(now_ms, processes);
        let current_start = self.log.as_ref().and_then(|log| {
            processes
                .iter()
                .filter_map(|process| match &process.install {
                    None => process.started_ms,
                    Some(install) if self.other_during_split.as_ref() == Some(install) => None,
                    Some(install)
                        if log
                            .install
                            .as_ref()
                            .is_none_or(|watched| watched == install) =>
                    {
                        process.started_ms
                    }
                    Some(install) => process
                        .started_ms
                        .filter(|_| self.package_logs.get(install) == Some(&PackageLog::Roaming)),
                })
                .min()
        });
        // 直前の起動時刻は参加の継続に限って使い、マイクからログに戻る根拠にはしない。
        flags.can_return_on_join = current_start.is_some();
        flags.slack_running = !processes.is_empty();
        let previous_start = self.slack_started_ms.filter(|_| {
            may_be_continuing
                && processes
                    .iter()
                    .any(|p| p.install.is_none() && p.started_ms.is_none())
        });
        self.slack_started_ms = current_start.into_iter().chain(previous_start).min();
    }

    /// Slack の再起動より前の `huddleState` は、未取得として扱う。
    fn refresh_running(&mut self, flags: &mut PollFlags) {
        let slack_started_ms = self.slack_started_ms;
        self.slack_running_before_join = self
            .join_at_ms
            .is_some_and(|join_at| slack_started_ms.is_some_and(|started| started < join_at));
        self.slack_running_before_huddle_state = match self.huddle_state_at_ms {
            Some(state_at) => slack_started_ms.is_some_and(|started| started < state_at),
            None => true,
        };
        // 同じ回に複数の参加の行を読んでも、未参加から参加中になった行を使う。
        let joined = self.view().in_huddle_with_capture(flags.capture_active);
        if joined && (!flags.joined || self.own_join_ms.is_none()) {
            self.pending_rotation = None;
            self.own_join_ms = self.join_at_ms;
            self.mic_location = None;
        }
        flags.joined = joined;
    }

    fn view(&self) -> SlackView {
        let huddle_state = if self.slack_running_before_huddle_state {
            self.huddle_state.clone()
        } else {
            None
        };
        SlackView {
            mode: self.mode,
            reason: self.reason,
            room: self.room.clone(),
            last_line: self.last_line.clone(),
            huddle_state,
            slack_running_before_join: self.slack_running_before_join,
        }
    }

    fn is_not_found_fallback(&self) -> bool {
        self.mode == SlackMode::Microphone && self.reason == Some(SlackFallbackReason::NotFound)
    }

    fn clear_watched_file(&mut self) {
        self.log = None;
        self.pending_rotation = None;
        self.other_during_split = None;
        self.own_join_ms = None;
        self.mic_location = None;
        self.package_logs.clear();
        self.identity = None;
        self.offset = 0;
        self.caught_up = false;
        self.missing_since_ms = None;
        self.room = None;
        self.last_line = None;
        self.join_at_ms = None;
        self.huddle_state = None;
        self.huddle_state_at_ms = None;
        self.slack_started_ms = None;
        self.slack_running_before_join = false;
        self.slack_running_before_huddle_state = false;
        self.last_in_huddle_ms = None;
    }

    fn ensure_path(&mut self, now_ms: i64) -> PathState {
        if let Some(log) = &self.log {
            if log.path.is_file() {
                return PathState::Ready;
            }
            return self.on_watched_path_missing(now_ms);
        }
        if self.search_for_log(now_ms) {
            PathState::Ready
        } else {
            PathState::Missing
        }
    }

    fn on_watched_path_missing(&mut self, now_ms: i64) -> PathState {
        if !self.caught_up && self.is_not_found_fallback() {
            self.clear_watched_file();
            return PathState::Missing;
        }
        let since = *self.missing_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(since) < MISSING_GRACE_MS {
            return PathState::HoldMissing;
        }
        self.clear_watched_file();
        self.last_search_ms = Some(now_ms);
        match locate(&self.roots) {
            Some(log) => {
                self.log = Some(log);
                PathState::Ready
            }
            None => PathState::Missing,
        }
    }

    fn search_for_log(&mut self, now_ms: i64) -> bool {
        let due = self
            .last_search_ms
            .is_none_or(|searched| now_ms.saturating_sub(searched) >= SEARCH_INTERVAL_MS);
        if !due {
            return false;
        }
        self.last_search_ms = Some(now_ms);
        match locate(&self.roots) {
            Some(log) => {
                self.log = Some(log);
                self.identity = None;
                self.offset = 0;
                self.caught_up = false;
                self.missing_since_ms = None;
                true
            }
            None => false,
        }
    }

    fn maybe_switch_to_newer_log(
        &mut self,
        now_ms: i64,
        slack_mic: bool,
        slack_capture_active: bool,
    ) -> bool {
        let Some(current) = &self.log else {
            return false;
        };
        if !matches!(self.roots, LogRoots::System { .. }) || self.missing_since_ms.is_some() {
            return false;
        }
        let due = self
            .last_search_ms
            .is_none_or(|searched| now_ms.saturating_sub(searched) >= SEARCH_INTERVAL_MS);
        if !due {
            return false;
        }
        self.last_search_ms = Some(now_ms);
        if self.is_huddle_protected(now_ms, slack_mic, slack_capture_active) {
            return false;
        }
        let Some(candidate) = locate(&self.roots) else {
            return false;
        };
        if candidate.path == current.path {
            return false;
        }
        let candidate_mtime = candidate
            .path
            .metadata()
            .and_then(|meta| meta.modified())
            .ok();
        let current_mtime = current
            .path
            .metadata()
            .and_then(|meta| meta.modified())
            .ok();
        if matches!((candidate_mtime, current_mtime), (Some(cand), Some(curr)) if cand > curr) {
            self.clear_watched_file();
            self.log = Some(candidate);
            true
        } else {
            false
        }
    }

    fn read(&mut self, flags: &mut PollFlags) -> io::Result<()> {
        let path = self.log.as_ref().expect("ログのパスがある").path.clone();
        if !self.caught_up {
            self.catch_up(&path, flags)?;
            self.caught_up = true;
            return Ok(());
        }
        self.read_incremental(&path, flags)
    }

    fn catch_up(&mut self, path: &Path, flags: &mut PollFlags) -> io::Result<()> {
        let file = open_shared(path)?;
        let id = file_identity(&file)?;
        let chunk = read_until_last_newline(&file, 0)?;
        drop(file);
        // 参加か huddleState の行が欠けていれば、前のファイルから順に読む。
        let has_join = text_has_join_line(&chunk.text);
        let mut previous_text = None;
        let mut require_current_join = !has_join && flags.require_current_join;
        if !has_join || !text_has_huddle_state_line(&chunk.text) {
            let previous = path.with_file_name(ROTATED_FILE_NAME);
            if let Ok(previous_file) = open_shared(&previous) {
                if let Ok(previous_id) = file_identity(&previous_file) {
                    let participant = self
                        .shared_log
                        .as_ref()
                        .filter(|(shared, _)| *shared == previous_id)
                        .map(|(_, install)| install);
                    let watched = self.log.as_ref().and_then(|log| log.install.as_ref());
                    if previous_id != id && (participant.is_none() || participant == watched) {
                        previous_text = Some(read_until_last_newline(&previous_file, 0)?.text);
                        require_current_join &= participant.is_none();
                    }
                }
            }
        }
        if self.is_not_found_fallback() {
            if flags.slack_running && !flags.can_return_on_join {
                self.switch_to_mic(SlackFallbackReason::StartUnavailable, flags);
            } else {
                self.mode = SlackMode::Log;
                self.reason = None;
                self.mic_since_ms = None;
            }
        }
        if let Some(text) = previous_text {
            // 退出だけが別のログに残る場合も、huddleState は引き継ぐ。
            for line in text.lines() {
                if !require_current_join || classify(line) != Some(SlackLineKind::Join) {
                    self.ingest_line(line, flags);
                }
            }
        }
        self.identity = Some(id);
        self.offset = chunk.next_offset;
        self.ingest(&chunk.text, flags);
        Ok(())
    }

    fn read_incremental(&mut self, path: &Path, flags: &mut PollFlags) -> io::Result<()> {
        let file = flags
            .regular_file
            .take()
            .unwrap_or_else(|| open_shared(path))?;
        let id = file_identity(&file)?;
        let len = file.metadata()?.len();
        let rotated = self
            .identity
            .is_some_and(|old| old != id || len < self.offset);
        if rotated {
            if let Some(old) = self.identity {
                let previous = path.with_file_name(ROTATED_FILE_NAME);
                if let Ok(previous_file) = open_shared(&previous) {
                    if file_identity(&previous_file).ok() == Some(old) {
                        let (rest, next_offset) = read_to_end(&previous_file, self.offset)?;
                        drop(previous_file);
                        // 新しいファイルを読む前に位置を進める。ここで失敗しても、残りを二度読まない。
                        self.offset = next_offset;
                        if old != id
                            && self.own_join_ms.is_some()
                            && self.other_during_split.is_none()
                            && (self
                                .package_logs
                                .values()
                                .any(|p| *p == PackageLog::Roaming)
                                || self.pending_rotation.is_some_and(|(id, _)| id == old))
                        {
                            self.pending_rotation = Some((old, next_offset));
                        }
                        self.ingest(&rest, flags);
                    }
                }
            }
            let chunk = read_until_last_newline(&file, 0)?;
            drop(file);
            self.identity = Some(id);
            self.offset = chunk.next_offset;
            self.ingest(&chunk.text, flags);
            return Ok(());
        }
        let chunk = read_until_last_newline(&file, self.offset)?;
        drop(file);
        self.identity = Some(id);
        self.offset = chunk.next_offset;
        self.ingest(&chunk.text, flags);
        Ok(())
    }

    fn ingest(&mut self, text: &str, flags: &mut PollFlags) {
        for line in text.split('\n') {
            let line = line.trim_end_matches('\r');
            if !line.is_empty() {
                self.ingest_line(line, flags);
            }
        }
    }

    fn ingest_line(&mut self, line: &str, flags: &mut PollFlags) {
        let Some(kind) = classify(line) else {
            return;
        };
        match kind {
            SlackLineKind::Join | SlackLineKind::Leave => match stamp_at_start(line) {
                Stamp::Present { at_ms, text } => {
                    let kept = SlackKept {
                        kind,
                        at_text: Some(text),
                    };
                    if kind == SlackLineKind::Join {
                        self.accept_join(kept, at_ms, flags);
                    } else if self.mode == SlackMode::Log {
                        // 参加より前から動いている印は消さない。調査のたびに付け直す。
                        self.room = Some(kept.clone());
                        self.last_line = Some(kept);
                    } else {
                        self.last_line = Some(kept);
                    }
                }
                Stamp::Absent | Stamp::Malformed => {
                    self.last_line = Some(SlackKept {
                        kind,
                        at_text: None,
                    });
                    self.switch_to_mic(SlackFallbackReason::BadTimestamp, flags);
                }
            },
            SlackLineKind::HuddleState => {
                let (at_text, at_ms) = match stamp_at_start(line) {
                    Stamp::Present { at_ms, text } => (Some(text), Some(at_ms)),
                    Stamp::Absent | Stamp::Malformed => (None, None),
                };
                if let Some(name) = state_name(line) {
                    self.huddle_state = Some(name);
                    self.huddle_state_at_ms = at_ms;
                }
                self.last_line = Some(SlackKept {
                    kind: SlackLineKind::HuddleState,
                    at_text,
                });
            }
        }
        // STARTED の直後に本人の参加の行が続く場合、以前の参加の行には結び付けない。
        if kind != SlackLineKind::HuddleState || self.huddle_state.as_deref() != Some("STARTED") {
            self.refresh_running(flags);
        }
    }

    fn accept_join(&mut self, kept: SlackKept, at_ms: i64, flags: &PollFlags) {
        if self.mode == SlackMode::Microphone && !flags.can_return_on_join {
            self.last_line = Some(kept);
            return;
        }
        self.mode = SlackMode::Log;
        self.reason = None;
        self.room = Some(kept.clone());
        self.last_line = Some(kept);
        self.join_at_ms = Some(at_ms);
        // 再検索で読み直した過去の参加行では、マイクの継続時間を消さない。
        if self.caught_up {
            self.mic_since_ms = None;
        }
    }

    fn switch_to_mic(&mut self, reason: SlackFallbackReason, flags: &mut PollFlags) {
        if self.mode == SlackMode::Microphone && self.reason == Some(reason) {
            return;
        }
        self.mode = SlackMode::Microphone;
        self.reason = Some(reason);
        self.mic_since_ms = None;
        flags.switched = Some(reason);
    }

    fn consider_mic(
        &mut self,
        now_ms: i64,
        slack_mic: bool,
        slack_capture_active: bool,
        flags: &mut PollFlags,
    ) {
        if self.mode != SlackMode::Log {
            self.mic_since_ms = None;
            return;
        }
        if self.view().in_huddle_with_capture(slack_capture_active) || !slack_mic {
            self.mic_since_ms = None;
            return;
        }
        match self.mic_since_ms {
            None => self.mic_since_ms = Some(now_ms),
            Some(since) if now_ms.saturating_sub(since) >= MIC_FALLBACK_MS => {
                self.switch_to_mic(SlackFallbackReason::MicWhileIdle, flags);
            }
            Some(_) => {}
        }
    }
}

enum PathState {
    Ready,
    HoldMissing,
    Missing,
}

#[derive(Default)]
struct PollFlags {
    capture_active: bool,
    require_current_join: bool,
    joined: bool,
    switched: Option<SlackFallbackReason>,
    can_return_on_join: bool,
    slack_running: bool,
    read_log: bool,
    regular_file: Option<io::Result<File>>,
    shared_tail: Option<String>,
}

fn env_path(key: &str) -> PathBuf {
    std::env::var_os(key).map(PathBuf::from).unwrap_or_default()
}

fn locate(roots: &LogRoots) -> Option<LogFile> {
    match roots {
        LogRoots::Directory(dir) => {
            let path = dir.join(LOG_FILE_NAME);
            path.is_file().then_some(LogFile {
                path,
                install: None,
            })
        }
        LogRoots::System {
            local_app_data,
            app_data,
        } => candidate_logs(local_app_data, app_data)
            .into_iter()
            .max_by_key(|log| log.path.metadata().and_then(|meta| meta.modified()).ok()),
    }
}

fn candidate_logs(local_app_data: &Path, app_data: &Path) -> Vec<LogFile> {
    let mut found = Vec::new();
    let packages = local_app_data.join("Packages");
    if let Ok(entries) = fs::read_dir(&packages) {
        for entry in entries.flatten() {
            if let Some(install) =
                SlackInstall::from_package_folder(&entry.file_name().to_string_lossy())
            {
                let path = package_log(&entry.path());
                if path.is_file() {
                    found.push(LogFile {
                        path,
                        install: Some(install),
                    });
                }
            }
        }
    }
    let path = regular_log(app_data);
    if path.is_file() {
        found.push(LogFile {
            path,
            install: Some(SlackInstall::Regular),
        });
    }
    found
}

fn regular_log(app_data: &Path) -> PathBuf {
    app_data
        .join("Slack")
        .join("logs")
        .join("default")
        .join(LOG_FILE_NAME)
}

fn package_log(package_dir: &Path) -> PathBuf {
    package_dir
        .join("LocalCache")
        .join("Roaming")
        .join("Slack")
        .join("logs")
        .join("default")
        .join(LOG_FILE_NAME)
}

fn classify(line: &str) -> Option<SlackLineKind> {
    if !line.contains("[HUDDLES]") {
        return None;
    }
    if line.contains("sh_room_join,") {
        return Some(SlackLineKind::Join);
    }
    if line.contains("sh_room_leave,") {
        return Some(SlackLineKind::Leave);
    }
    if line.contains("huddleState") {
        return Some(SlackLineKind::HuddleState);
    }
    None
}

fn text_has_join_line(text: &str) -> bool {
    text.split('\n').any(|line| {
        matches!(
            classify(line.trim_end_matches('\r')),
            Some(SlackLineKind::Join)
        )
    })
}

fn text_has_huddle_state_line(text: &str) -> bool {
    text.split('\n').any(|line| {
        let line = line.trim_end_matches('\r');
        matches!(classify(line), Some(SlackLineKind::HuddleState)) && state_name(line).is_some()
    })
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

/// 回り終わったファイルの残り。末尾が改行で終わっていなくても、最後の行まで読む。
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
pub fn running_slack_processes() -> Vec<SlackProcess> {
    #[cfg(windows)]
    {
        windows_processes::list("slack.exe")
    }
    #[cfg(not(windows))]
    {
        Vec::new()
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

    pub(super) fn list(executable: &str) -> Vec<SlackProcess> {
        let Some(session) = process_session(std::process::id()) else {
            return Vec::new();
        };
        let entries = enumerate_session(executable, session)
            .unwrap_or_else(|| enumerate_snapshot(executable));
        let mut path = vec![0u16; 32_768];
        read_session_processes(entries, session, |pid| {
            let details = read_process(pid, executable, session, &mut path)?;
            Some(SlackProcess::from_image_path(
                details.path.as_deref(),
                details.started_ms,
            ))
        })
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

    fn enumerate_snapshot(executable: &str) -> Vec<ProcessEntry> {
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return Vec::new();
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
        processes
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
    // [MTG-050]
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
        assert!(!list(&name).is_empty());
        assert!(enumerate_snapshot(&name)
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
    use std::time::{Duration, SystemTime};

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
    // [MTG-050][MTG-053]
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
    // [MTG-050]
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
    // [MTG-051]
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
    // [MTG-050][MTG-051]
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
    // [MTG-050][MTG-051]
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
        assert_eq!(polled.view.room.as_ref().unwrap().kind, SlackLineKind::Leave);
        assert!(polled.view.slack_running_before_join);
    }

    /// 見つからない間は 60 秒ごとに探し、複数あるときは更新が新しいログを使う。
    // [MTG-049]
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
    // [MTG-052]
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
    // [MTG-052][MTG-008][LOG-005]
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
    // [MTG-052][LOG-005]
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
    // [MTG-050][MTG-052]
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
    // [MTG-052]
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

    fn state_line_named(name: &str) -> String {
        format!(
            "[11/28/26, 13:30:00:000] info: [HUDDLES] updateActiveHuddleReference huddleState {name}, substate OTHER\n"
        )
    }

    /// 退出の行だけでは、huddleState が STARTED で録音セッションが Active の間は参加中のままにする。
    /// STARTED でなくなると、録音セッションが Active でも参加中をやめる。
    // [MTG-050][MTG-053]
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
    // [MTG-050]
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
    // [MTG-050][MTG-008][MTG-058][MTG-059]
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
    // [MTG-050]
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
    // [MTG-050]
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
    // [MTG-050][MTG-008]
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
    // [MTG-050]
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
    // [MTG-050]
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
    // [MTG-050]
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

    fn check_unreadable_start_on_log_discovery(initially_present: bool) {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        let mut slack = watcher(folder.path());
        let mut tracker = MeetingTracker::default();
        let mut events = Vec::new();
        let processes = [SlackProcess::default()];
        if initially_present {
            fs::write(&log, started_join_lines()).unwrap();
        }
        for now in (0..=320_000).step_by(2_000) {
            if initially_present && now == 102_000 {
                fs::remove_file(&log).unwrap();
            }
            if now == (if initially_present { 132_000 } else { 32_000 }) {
                fs::write(&log, started_join_lines()).unwrap();
            }
            let mic = now <= 300_000;
            let update = slack.poll_with_processes(now, mic, &processes, mic);
            if let Some(event) = observe_slack(&mut tracker, update, now, mic) {
                events.push((now, event));
            }
        }
        let start = if initially_present { 64_000 } else { 4_000 };
        assert_eq!(
            events,
            [
                (start, MeetingEvent::started(MeetingApp::SlackHuddle)),
                (320_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
            ]
        );
        assert_eq!(slack.mode, SlackMode::Microphone);
        assert_eq!(slack.reason, Some(SlackFallbackReason::StartUnavailable));
    }

    // [MTG-052][MTG-008]
    #[test]
    fn unreadable_start_keeps_mic_meeting_when_log_first_appears() {
        check_unreadable_start_on_log_discovery(false);
    }

    // [MTG-052][MTG-008]
    #[test]
    fn unreadable_start_keeps_mic_meeting_when_log_returns_after_grace() {
        check_unreadable_start_on_log_discovery(true);
    }

    fn store_and_regular_logs(root: &Path) -> (SlackWatcher, PathBuf, PathBuf) {
        let local = root.join("local");
        let roaming = root.join("roaming");
        let regular = regular_log(&roaming);
        let package = package_log(&local.join("Packages").join("91750D7E.Slack_abcd012345678"));
        for path in [&regular, &package] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        (SlackWatcher::with_roots(local, roaming), regular, package)
    }

    fn observe_slack(
        tracker: &mut crate::meetings::MeetingTracker,
        update: SlackUpdate,
        now: i64,
        mic: bool,
    ) -> Option<crate::meetings::MeetingEvent> {
        use crate::meetings::{MicUser, Observation};

        tracker.observe(
            &Observation {
                slack: Some(update.view),
                mic_users: vec![MicUser {
                    id: "slack.exe".into(),
                    in_use: mic,
                }],
                ..Observation::default()
            },
            None,
            now,
        )
    }

    // [MTG-050][MTG-007]
    #[test]
    fn reinstalled_store_starts_on_the_same_schedule_using_the_regular_log() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};
        use std::io::Write;

        for reinstall in [false, true] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            fs::write(&regular, "ready\n").unwrap();
            let store = [SlackProcess::from_image_path(Some(STORE_EXE), Some(0))];
            if reinstall {
                fs::write(&package, "ready\n").unwrap();
                set_mtime_secs(&package, 10);
                set_mtime_secs(&regular, 30);
                slack.poll_with_processes(0, false, &store, false);
                fs::remove_file(&package).unwrap();
            }
            slack.poll_with_processes(2_000, false, &[], false);
            slack.poll_with_processes(22_000, false, &store, false);
            fs::OpenOptions::new()
                .append(true)
                .open(&regular)
                .unwrap()
                .write_all(started_join_lines().as_bytes())
                .unwrap();
            let mut tracker = MeetingTracker::default();
            let mut events = Vec::new();
            for now in (24_000..=100_000).step_by(2_000) {
                let update = slack.poll_with_processes(now, true, &store, true);
                if let Some(event) = observe_slack(&mut tracker, update, now, true) {
                    events.push((now, event));
                }
            }
            assert_eq!(
                events,
                [(28_000, MeetingEvent::started(MeetingApp::SlackHuddle))],
                "reinstall={reinstall}"
            );
        }
    }

    // [MTG-050]
    #[test]
    fn brief_dedicated_log_gaps_preserve_the_regular_huddle_and_mapping() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        fs::write(&regular, started_join_lines()).unwrap();
        fs::write(&package, "ready\n").unwrap();
        set_mtime_secs(&package, 10);
        set_mtime_secs(&regular, 30);
        let both = [
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(10)),
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
        ];
        let mut check = |now| {
            assert!(slack
                .poll_with_processes(now, false, &both, false)
                .view
                .in_huddle());
            assert_eq!(slack.slack_started_ms, Some(10));
        };
        check(0);
        for start in [2_000, 24_000] {
            fs::remove_file(&package).unwrap();
            check(start);
            check(start + MISSING_GRACE_MS - 1);
            fs::write(&package, "ready\n").unwrap();
            check(start + MISSING_GRACE_MS);
        }
    }

    fn append_log(log: &Path, text: &str) {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(log)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    // [MTG-050][MTG-051][MTG-008]
    #[test]
    fn split_logs_end_at_the_same_time_as_a_single_log() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for regular_start in [None, Some(0), Some(i64::MAX / 2)] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            fs::write(&regular, started_join_lines()).unwrap();
            let mut processes = vec![SlackProcess::from_image_path(Some(STORE_EXE), Some(0))];
            if regular_start.is_some() {
                processes.push(SlackProcess::from_image_path(
                    Some(REGULAR_EXE),
                    regular_start,
                ));
            }
            let mut tracker = MeetingTracker::default();
            let mut events = Vec::new();
            for now in (0..=300_000).step_by(2_000) {
                if regular_start.is_some() {
                    if now == 12_000 {
                        fs::rename(&regular, package.with_file_name(ROTATED_FILE_NAME)).unwrap();
                        fs::write(&package, "ready\n").unwrap();
                    }
                    if now == 16_000 {
                        fs::write(&regular, "ready\n").unwrap();
                        append_log(&package, "next\n");
                    }
                }
                if now == 202_000 {
                    let active = if regular_start.is_some() {
                        &package
                    } else {
                        &regular
                    };
                    append_log(active, &state_line_named("NOT_STARTED"));
                    append_log(active, &leave_line());
                }
                let mic = now < 202_000;
                let usage = if regular_start == Some(0) && mic {
                    SlackMic::Only(SlackLogLocation::Store)
                } else {
                    SlackMic::from(mic)
                };
                let update = slack.poll_with_processes(now, usage, &processes, mic);
                if let Some(event) = observe_slack(&mut tracker, update, now, mic) {
                    events.push((now, event));
                }
            }
            assert_eq!(
                events,
                [
                    (4_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                    (220_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                ],
                "regular_start={regular_start:?}"
            );
        }
    }

    // [MTG-050][MTG-051][MTG-008]
    #[test]
    fn split_logs_ignore_the_other_install_during_participation_and_grace() {
        for moved_to_package in [true, false] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            let both = [
                SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
                SlackProcess::from_image_path(Some(REGULAR_EXE), Some(1)),
            ];
            fs::write(&regular, started_join_lines()).unwrap();
            assert!(slack
                .poll_with_processes(
                    0,
                    SlackMic::Only(if moved_to_package {
                        SlackLogLocation::Store
                    } else {
                        SlackLogLocation::Regular
                    }),
                    &both,
                    false
                )
                .view
                .in_huddle());
            let (active, other) = if moved_to_package {
                (&package, &regular)
            } else {
                (&regular, &package)
            };
            fs::rename(&regular, active.with_file_name(ROTATED_FILE_NAME)).unwrap();
            fs::write(active, "ready\n").unwrap();
            fs::write(
                other,
                format!("{}{}", state_line_named("NOT_STARTED"), leave_line()),
            )
            .unwrap();
            for now in (2_000..=40_000).step_by(2_000) {
                assert!(slack
                    .poll_with_processes(now, false, &both, false)
                    .view
                    .in_huddle());
            }
            append_log(active, &leave_line());
            assert!(!slack
                .poll_with_processes(42_000, false, &both, false)
                .view
                .in_huddle());
            append_log(other, &join_line());
            set_mtime_secs(active, 10);
            set_mtime_secs(other, 30);
            for now in (44_000..=124_000).step_by(2_000) {
                assert!(
                    !slack
                        .poll_with_processes(now, false, &both, false)
                        .view
                        .in_huddle(),
                    "{now}"
                );
            }
            append_log(other, &started_join_lines());
            assert!(slack
                .poll_with_processes(126_000, false, &both, false)
                .view
                .in_huddle());
            assert!(slack.other_during_split.is_none());
        }
    }

    // [MTG-050][MTG-051][LOG-005]
    #[test]
    fn split_logs_wait_for_the_new_file_and_release_the_other_on_exit() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = [
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(1)),
        ];
        fs::write(&regular, started_join_lines()).unwrap();
        assert!(slack
            .poll_with_processes(0, SlackMic::Only(SlackLogLocation::Store), &both, false)
            .view
            .in_huddle());
        let previous = package.with_file_name(ROTATED_FILE_NAME);
        fs::rename(&regular, &previous).unwrap();
        fs::write(&regular, "ready\n").unwrap();
        let pending = slack.poll_with_processes(2_000, false, &both, false);
        assert!(pending.view.in_huddle());
        assert_eq!(pending.switched_log_location, None);
        append_log(&previous, &leave_line());
        fs::write(&package, "ready\n").unwrap();
        let left = slack.poll_with_processes(4_000, false, &both, false);
        assert!(!left.view.in_huddle());
        assert_eq!(left.switched_log_location, Some(SlackLogLocation::Store));
        append_log(&package, &started_join_lines());
        assert!(slack
            .poll_with_processes(6_000, false, &both, false)
            .view
            .in_huddle());
        fs::remove_file(&regular).unwrap();
        for now in (8_000..=26_000).step_by(2_000) {
            assert!(!slack
                .poll_with_processes(now, false, &both[1..], false)
                .view
                .in_huddle());
            assert_eq!(slack.other_during_split.is_some(), now < 26_000);
        }
    }

    // [MTG-050][MTG-051][MTG-052]
    #[test]
    fn split_logs_do_not_replay_the_other_join_after_a_new_search() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = [
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(1)),
        ];
        fs::write(&regular, started_join_lines()).unwrap();
        assert!(slack
            .poll_with_processes(0, SlackMic::Only(SlackLogLocation::Store), &both, false)
            .view
            .in_huddle());
        fs::rename(&regular, package.with_file_name(ROTATED_FILE_NAME)).unwrap();
        fs::write(&regular, join_line()).unwrap();
        fs::write(&package, "ready\n").unwrap();
        assert!(slack
            .poll_with_processes(2_000, false, &both, false)
            .view
            .in_huddle());
        fs::remove_file(&package).unwrap();
        for now in (4_000..24_000).step_by(2_000) {
            assert!(slack
                .poll_with_processes(now, false, &both, false)
                .view
                .in_huddle());
        }
        assert!(!slack
            .poll_with_processes(24_000, false, &both, false)
            .view
            .in_huddle());
        assert!(slack.other_during_split.is_none());
    }

    fn split_files(regular: &Path, package: &Path, moved: bool) {
        let previous = if moved { package } else { regular };
        fs::rename(regular, previous.with_file_name(ROTATED_FILE_NAME)).unwrap();
        fs::write(regular, "ready\n").unwrap();
        fs::write(package, "ready\n").unwrap();
    }

    fn both_installs() -> [SlackProcess; 2] {
        [
            SlackProcess::from_image_path(Some(REGULAR_EXE), Some(0)),
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
        ]
    }

    // [MTG-050][MTG-051][MTG-008]
    #[test]
    fn store_huddle_survives_staggered_rotation_in_either_order() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for late_regular in [false, true] {
            for store_first in [false, true] {
                for delay in [2_000, 6_000, 16_000] {
                    let root = dir();
                    let (mut slack, regular, package) = store_and_regular_logs(root.path());
                    let mut both = both_installs();
                    if late_regular {
                        both[0].started_ms = parse_stamp("11/28/26, 13:22:40:000");
                    }
                    let mut tracker = MeetingTracker::default();
                    let mut events = Vec::new();
                    fs::write(&regular, "ready\n").unwrap();
                    for now in (0..=440_000).step_by(2_000) {
                        if now == 4_000 {
                            append_log(&regular, &started_join_lines());
                        }
                        if now == 12_000 {
                            fs::rename(&regular, regular.with_file_name(ROTATED_FILE_NAME))
                                .unwrap();
                            fs::write(if store_first { &package } else { &regular }, "ready\n")
                                .unwrap();
                        }
                        if now == 12_000 + delay {
                            fs::write(if store_first { &regular } else { &package }, "ready\n")
                                .unwrap();
                        }
                        if now == 100_000 {
                            fs::rename(&package, package.with_file_name(ROTATED_FILE_NAME))
                                .unwrap();
                            fs::write(&package, "ready\n").unwrap();
                        }
                        if now == 202_000 {
                            append_log(&package, &state_line_named("NOT_STARTED"));
                            append_log(&package, &leave_line());
                        }
                        let processes = if (late_regular && now < 8_000) || now >= 400_000 {
                            &both[1..]
                        } else {
                            &both[..]
                        };
                        let active = (4_000..202_000).contains(&now);
                        let mic = if active {
                            SlackMic::Only(SlackLogLocation::Store)
                        } else {
                            SlackMic::Off
                        };
                        let update = slack.poll_with_processes(now, mic, processes, active);
                        if now == 12_000 + delay {
                            assert_eq!(update.switched_log_location, Some(SlackLogLocation::Store));
                        }
                        if let Some(event) = observe_slack(&mut tracker, update, now, active) {
                            events.push((now, event));
                        }
                    }
                    assert_eq!(
                        events,
                        [
                            (8_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                            (220_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                        ],
                        "{late_regular} {store_first} {delay}"
                    );
                }
            }
        }
    }

    // [MTG-050][MTG-051][MTG-052]
    #[test]
    fn participant_recovers_its_own_shared_join_after_a_long_gap() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for store in [true, false] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            let mut both = both_installs();
            let other = if store { 0 } else { 1 };
            both[other].started_ms = parse_stamp("11/28/26, 13:22:40:000");
            let active = if store { &package } else { &regular };
            let saved = active.with_file_name("saved");
            let mut tracker = MeetingTracker::default();
            let mut events = Vec::new();
            fs::write(&regular, "ready\n").unwrap();
            for now in (0..=440_000).step_by(2_000) {
                match now {
                    4_000 => append_log(&regular, &started_join_lines()),
                    12_000 => split_files(&regular, &package, store),
                    102_000 => fs::rename(active, &saved).unwrap(),
                    126_000 => {
                        fs::rename(&saved, active).unwrap();
                        set_mtime_secs(&regular, if store { 10 } else { 30 });
                        set_mtime_secs(&package, if store { 30 } else { 10 });
                    }
                    400_000 => append_log(active, &leave_line()),
                    _ => {}
                }
                let update = slack.poll_with_processes(now, false, &both, false);
                if let Some(event) = observe_slack(&mut tracker, update, now, false) {
                    events.push((now, event));
                }
            }
            assert_eq!(
                events,
                [
                    (8_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                    (140_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                    (186_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                    (418_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                ],
                "{store}"
            );
        }
    }

    // [MTG-050][MTG-051]
    #[test]
    fn unreadable_regular_process_prevents_inference_from_store_start() {
        for path in [Some(REGULAR_EXE), None] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            fs::write(&regular, started_join_lines()).unwrap();
            let mut both = both_installs();
            assert!(slack
                .poll_with_processes(0, false, &both, false)
                .view
                .in_huddle());
            both[0] = SlackProcess::from_image_path(path, None);
            split_files(&regular, &package, true);
            let update = slack.poll_with_processes(2_000, false, &both, false);
            assert_eq!(update.switched_log_location, None);
            assert_eq!(slack.log.as_ref().unwrap().path, regular);
        }
    }

    // [MTG-050][MTG-051]
    #[test]
    fn new_regular_huddle_during_grace_does_not_inherit_store_mic() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        fs::write(&regular, started_join_lines()).unwrap();
        let both = both_installs();
        let mic = SlackMic::Only(SlackLogLocation::Store);
        assert!(slack
            .poll_with_processes(0, mic, &both, false)
            .view
            .in_huddle());
        append_log(&regular, &leave_line());
        assert!(!slack
            .poll_with_processes(2_000, false, &both, false)
            .view
            .in_huddle());
        append_log(&regular, &started_join_lines());
        assert!(slack
            .poll_with_processes(4_000, false, &both, false)
            .view
            .in_huddle());
        split_files(&regular, &package, true);
        append_log(&regular, &leave_line());
        assert!(!slack
            .poll_with_processes(6_000, false, &both, false)
            .view
            .in_huddle());
        assert_eq!(slack.log.as_ref().unwrap().path, regular);
    }

    // [MTG-050][MTG-051]
    #[test]
    fn missing_store_log_does_not_extend_a_split_regular_huddle() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = both_installs();
        fs::write(&regular, started_join_lines()).unwrap();
        assert!(slack
            .poll_with_processes(0, false, &both, false)
            .view
            .in_huddle());
        split_files(&regular, &package, false);
        assert!(slack
            .poll_with_processes(2_000, false, &both, false)
            .view
            .in_huddle());
        fs::remove_file(&package).unwrap();
        slack.poll_with_processes(4_000, false, &both, false);
        assert!(!slack
            .poll_with_processes(24_000, false, &both[1..], false)
            .view
            .in_huddle());
    }

    // [MTG-050][MTG-051]
    #[test]
    fn store_log_created_before_shared_log_moves_still_follows_the_participant() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = both_installs();
        fs::write(&regular, started_join_lines()).unwrap();
        let mic = SlackMic::Only(SlackLogLocation::Store);
        slack.poll_with_processes(0, mic, &both, false);
        fs::write(&package, "ready\n").unwrap();
        slack.poll_with_processes(2_000, false, &both, false);
        fs::rename(&regular, regular.with_file_name(ROTATED_FILE_NAME)).unwrap();
        fs::write(&regular, "ready\n").unwrap();
        append_log(&package, &leave_line());
        let update = slack.poll_with_processes(4_000, false, &both, false);
        assert_eq!(update.switched_log_location, Some(SlackLogLocation::Store));
        assert!(!update.view.in_huddle());
    }

    // [MTG-050][MTG-051]
    #[test]
    fn pending_rotation_is_scoped_to_the_current_huddle_and_path() {
        for reset in ["leave", "disable", "missing", "rejoin"] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            let both = both_installs();
            fs::write(&regular, started_join_lines()).unwrap();
            let mic = SlackMic::Only(SlackLogLocation::Store);
            slack.poll_with_processes(0, mic, &both, false);
            fs::rename(&regular, regular.with_file_name(ROTATED_FILE_NAME)).unwrap();
            fs::write(&regular, "ready\n").unwrap();
            slack.poll_with_processes(2_000, false, &both, false);
            assert!(slack.pending_rotation.is_some());
            match reset {
                "disable" => {
                    slack.clear_package_logs_if_idle();
                }
                "missing" => {
                    fs::remove_file(&regular).unwrap();
                    slack.poll_with_processes(4_000, false, &both, false);
                    fs::write(&package, "ready\n").unwrap();
                    slack.poll_with_processes(24_000, false, &both, false);
                }
                _ => {
                    append_log(&regular, &leave_line());
                    slack.poll_with_processes(4_000, false, &both, false);
                    if reset == "rejoin" {
                        append_log(&regular, &started_join_lines());
                        slack.poll_with_processes(6_000, mic, &both, false);
                    } else {
                        slack.poll_with_processes(24_000, false, &both, false);
                    }
                }
            }
            assert!(slack.pending_rotation.is_none(), "{reset}");
            fs::write(&package, "ready\n").unwrap();
            let update = slack.poll_with_processes(26_000, false, &both, false);
            assert_eq!(update.switched_log_location, None, "{reset}");
            assert!(slack.shared_log.is_none(), "{reset}");
        }
    }

    // [MTG-050][MTG-051][MTG-052]
    #[test]
    fn rereading_a_finished_shared_huddle_does_not_restart_the_mic_timer() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let mut both = both_installs();
        let mic = SlackMic::Only(SlackLogLocation::Store);
        fs::write(&regular, started_join_lines()).unwrap();
        slack.poll_with_processes(0, mic, &both, false);
        split_files(&regular, &package, true);
        slack.poll_with_processes(2_000, mic, &both, false);
        append_log(&package, &state_line_named("NOT_STARTED"));
        append_log(&package, &leave_line());
        slack.poll_with_processes(4_000, false, &both, false);

        both[0].started_ms = None;
        append_log(&regular, &started_join_lines());
        set_mtime_secs(&regular, 30);
        set_mtime_secs(&package, 10);
        let mic = SlackMic::Only(SlackLogLocation::Regular);
        let update = slack.poll_with_processes(60_000, mic, &both, false);
        assert_eq!(
            update.switched_log_location,
            Some(SlackLogLocation::Regular)
        );
        set_mtime_secs(&package, 40);
        for now in (62_000..120_000).step_by(2_000) {
            assert!(!slack
                .poll_with_processes(now, mic, &both, false)
                .view
                .uses_microphone());
        }
        let update = slack.poll_with_processes(120_000, mic, &both, false);
        assert_eq!(update.switched_log_location, Some(SlackLogLocation::Store));
        assert_eq!(
            update.switched_to_microphone,
            Some(SlackFallbackReason::MicWhileIdle)
        );
    }

    fn restart_after_split(moved: bool, left: bool) -> (tempfile::TempDir, SlackWatcher) {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = both_installs();
        let mic = SlackMic::Only(if moved {
            SlackLogLocation::Regular
        } else {
            SlackLogLocation::Store
        });
        fs::write(&regular, started_join_lines()).unwrap();
        assert!(slack
            .poll_with_processes(2_000, mic, &both, false)
            .view
            .in_huddle());
        split_files(&regular, &package, moved);
        assert!(slack
            .poll_with_processes(12_000, mic, &both, false)
            .view
            .in_huddle());
        if left {
            let active = if moved { &regular } else { &package };
            append_log(active, &state_line_named("NOT_STARTED"));
            append_log(active, &leave_line());
            assert!(!slack
                .poll_with_processes(200_000, false, &both, false)
                .view
                .in_huddle());
        }
        set_mtime_secs(&regular, if moved { 10 } else { 30 });
        set_mtime_secs(&package, if moved { 30 } else { 10 });
        let (restarted, _, _) = store_and_regular_logs(root.path());
        (root, restarted)
    }

    // [MTG-050][MTG-051]
    #[test]
    fn restart_after_split_does_not_record_a_finished_huddle() {
        for moved in [false, true] {
            let (_root, mut slack) = restart_after_split(moved, true);
            let mut tracker = crate::meetings::MeetingTracker::default();
            for now in (300_000..=420_000).step_by(2_000) {
                let update = slack.poll_with_processes(now, false, &both_installs(), false);
                assert_eq!(
                    observe_slack(&mut tracker, update, now, false),
                    None,
                    "{moved} {now}"
                );
            }
        }
    }

    // [MTG-050][MTG-051]
    #[test]
    fn restart_after_split_keeps_a_huddle_with_mic_or_capture() {
        for moved in [false, true] {
            for (mic, capture) in [(true, false), (false, true)] {
                let (_root, mut slack) = restart_after_split(moved, false);
                let update = slack.poll_with_processes(300_000, mic, &both_installs(), capture);
                assert!(update.view.in_huddle_with_capture(capture));
            }
        }
    }

    // [MTG-050][MTG-051][MTG-008]
    #[test]
    fn regular_huddle_ends_on_leave_or_process_exit_after_split() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for mic in [
            SlackMic::Off,
            SlackMic::Only(SlackLogLocation::Regular),
            SlackMic::Unspecified,
        ] {
            for moved in [false, true] {
                for (stop_regular, stop_store) in [(false, false), (true, false), (false, true)] {
                    let root = dir();
                    let (mut slack, regular, package) = store_and_regular_logs(root.path());
                    fs::write(&regular, started_join_lines()).unwrap();
                    let both = [
                        SlackProcess::from_image_path(Some(REGULAR_EXE), Some(0)),
                        SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
                    ];
                    let mut tracker = MeetingTracker::default();
                    let mut events = Vec::new();
                    for now in (0..=600_000).step_by(2_000) {
                        if now == 12_000 {
                            split_files(&regular, &package, moved);
                        }
                        if now == 202_000 && !stop_regular {
                            append_log(&regular, &state_line_named("NOT_STARTED"));
                            append_log(&regular, &leave_line());
                        }
                        let processes = if stop_store && now >= 102_000 {
                            &both[..1]
                        } else if stop_regular && now >= 202_000 {
                            &both[1..]
                        } else {
                            &both[..]
                        };
                        let usage = if now < 202_000 { mic } else { SlackMic::Off };
                        let active = usage != SlackMic::Off;
                        let update = slack.poll_with_processes(now, usage, processes, active);
                        if now == 12_000 {
                            assert_eq!(slack.log.as_ref().unwrap().path, regular);
                        }
                        if let Some(event) = observe_slack(&mut tracker, update, now, active) {
                            events.push((now, event));
                        }
                    }
                    assert_eq!(
                        events,
                        [
                            (4_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                            (220_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                        ],
                        "{mic:?} {moved} {stop_regular} {stop_store}"
                    );
                }
            }
        }
    }

    // [MTG-050][MTG-051][MTG-008]
    #[test]
    fn store_huddle_follows_mic_then_start_time_or_defaults_to_regular() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for moved in [false, true] {
            for late_regular in [false, true] {
                for mic in [false, true] {
                    let root = dir();
                    let (mut slack, regular, package) = store_and_regular_logs(root.path());
                    fs::write(&regular, started_join_lines()).unwrap();
                    let start = if late_regular {
                        parse_stamp("11/28/26, 13:22:40:000").unwrap()
                    } else {
                        0
                    };
                    let both = [
                        SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
                        SlackProcess::from_image_path(Some(REGULAR_EXE), Some(start)),
                    ];
                    let mut tracker = MeetingTracker::default();
                    let mut events = Vec::new();
                    for now in (0..=500_000).step_by(2_000) {
                        if now == 10_000 {
                            append_log(&regular, &join_line_at("11/28/26, 13:22:42:000"));
                        }
                        if now == 12_000 {
                            split_files(&regular, &package, moved);
                        }
                        if now == 202_000 {
                            append_log(&package, &state_line_named("NOT_STARTED"));
                            append_log(&package, &leave_line());
                            set_mtime_secs(&regular, 30);
                            set_mtime_secs(&package, 10);
                        }
                        let processes = if (late_regular && now < 8_000) || now >= 402_000 {
                            &both[..1]
                        } else {
                            &both[..]
                        };
                        let usage = match (mic, now) {
                            (true, 0) => SlackMic::Only(SlackLogLocation::Regular),
                            (true, 2_000) => SlackMic::Only(SlackLogLocation::Store),
                            (true, 4_000) => SlackMic::Unspecified,
                            _ => SlackMic::Off,
                        };
                        let update = slack.poll_with_processes(now, usage, processes, false);
                        if let Some(event) =
                            observe_slack(&mut tracker, update, now, usage != SlackMic::Off)
                        {
                            events.push((now, event));
                        }
                    }
                    let end = if mic || late_regular {
                        220_000
                    } else {
                        420_000
                    };
                    assert_eq!(
                        events,
                        [
                            (4_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                            (end, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                        ],
                        "{moved} {late_regular} {mic}"
                    );
                    assert!(slack.mic_location.is_none());
                    assert!(slack.own_join_ms.is_none());
                }
            }
        }
    }

    // [MTG-050][MTG-051][MTG-008]
    #[test]
    fn package_started_after_own_join_does_not_inherit_even_after_peer_join() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for peer in [false, true] {
            for regular_stops in [false, true] {
                let root = dir();
                let (mut slack, regular, package) = store_and_regular_logs(root.path());
                let both = [
                    SlackProcess::from_image_path(Some(REGULAR_EXE), Some(0)),
                    SlackProcess::from_image_path(
                        Some(STORE_EXE),
                        parse_stamp("11/28/26, 13:22:40:000"),
                    ),
                ];
                let mut tracker = MeetingTracker::default();
                let mut events = Vec::new();
                fs::write(&regular, started_join_lines()).unwrap();
                for now in (0..=300_000).step_by(2_000) {
                    if now == 10_000 && peer {
                        append_log(&regular, &join_line_at("11/28/26, 13:22:42:000"));
                    }
                    if now == 12_000 {
                        split_files(&regular, &package, true);
                    }
                    if now == 202_000 && !regular_stops {
                        append_log(&regular, &leave_line());
                    }
                    let processes = if now < 8_000 {
                        &both[..1]
                    } else if regular_stops && now >= 12_000 {
                        &both[1..]
                    } else {
                        &both[..]
                    };
                    let update = slack.poll_with_processes(now, false, processes, false);
                    if now == 12_000 {
                        assert_eq!(slack.log.as_ref().unwrap().path, regular);
                    }
                    if let Some(event) = observe_slack(&mut tracker, update, now, false) {
                        events.push((now, event));
                    }
                }
                let end = if regular_stops { 30_000 } else { 220_000 };
                assert_eq!(
                    events,
                    [
                        (4_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                        (end, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                    ]
                );
            }
        }
    }

    // [MTG-049][MTG-050][MTG-051]
    #[test]
    fn returning_to_regular_log_never_replays_the_finished_shared_huddle() {
        for missing in [false, true] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            let both = [
                SlackProcess::from_image_path(Some(REGULAR_EXE), Some(0)),
                SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
            ];
            fs::write(&regular, started_join_lines()).unwrap();
            let mic = SlackMic::Only(SlackLogLocation::Store);
            assert!(slack.poll_with_processes(0, mic, &both, false).view.in_huddle());
            split_files(&regular, &package, false);
            assert!(slack.poll_with_processes(2_000, false, &both, false).view.in_huddle());
            append_log(&package, &leave_line());
            assert!(!slack.poll_with_processes(4_000, false, &both, false).view.in_huddle());
            if missing {
                fs::remove_file(&package).unwrap();
            } else {
                set_mtime_secs(&package, 10);
            }
            set_mtime_secs(&regular, 30);
            for now in (6_000..=120_000).step_by(2_000) {
                assert!(!slack.poll_with_processes(now, false, &both, false).view.in_huddle());
            }
            assert_eq!(slack.log.as_ref().unwrap().path, regular);
            assert!(slack.room.is_none());
            assert!(slack.huddle_state.is_none());
        }
    }

    // [MTG-050][MTG-051]
    #[test]
    fn split_reads_remaining_leave_from_either_location() {
        for moved in [false, true] {
            let root = dir();
            let (mut slack, regular, package) = store_and_regular_logs(root.path());
            let both = [
                SlackProcess::from_image_path(Some(REGULAR_EXE), Some(0)),
                SlackProcess::from_image_path(Some(STORE_EXE), Some(i64::MAX)),
            ];
            fs::write(&regular, started_join_lines()).unwrap();
            assert!(slack
                .poll_with_processes(0, false, &both, false)
                .view
                .in_huddle());
            append_log(&regular, &leave_line());
            split_files(&regular, &package, moved);
            assert!(!slack
                .poll_with_processes(2_000, false, &both, false)
                .view
                .in_huddle());
        }
    }

    // [MTG-049][MTG-050][MTG-051]
    #[test]
    fn split_and_separate_logs_start_the_next_huddle_on_the_same_poll() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker};

        for mic in [false, true] {
            for second_join in [false, true] {
                for split in [false, true] {
                    let root = dir();
                    let (mut slack, regular, package) = store_and_regular_logs(root.path());
                    let both = [
                        SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
                        SlackProcess::from_image_path(
                            Some(REGULAR_EXE),
                            if mic {
                                Some(0)
                            } else {
                                parse_stamp("11/28/26, 13:22:40:000")
                            },
                        ),
                    ];
                    if split {
                        fs::write(&regular, started_join_lines()).unwrap();
                    } else {
                        fs::write(&regular, "ready\n").unwrap();
                        fs::write(&package, started_join_lines()).unwrap();
                        set_mtime_secs(&regular, 10);
                        set_mtime_secs(&package, 20);
                    }
                    let mut tracker = MeetingTracker::default();
                    let mut events = Vec::new();
                    for now in (0..=320_000).step_by(2_000) {
                        if split && now == 12_000 {
                            split_files(&regular, &package, false);
                        }
                        if now == 202_000 {
                            append_log(&package, &state_line_named("NOT_STARTED"));
                            append_log(&package, &leave_line());
                        }
                        if now == 206_000 {
                            if second_join {
                                append_log(&regular, &state_line_named("STARTED"));
                            }
                            append_log(&regular, &join_line_at("11/28/26, 13:30:01:000"));
                            set_mtime_secs(&regular, 30);
                            set_mtime_secs(&package, 20);
                        }
                        let usage = match now {
                            _ if !mic => SlackMic::Off,
                            0..=200_000 => SlackMic::Only(SlackLogLocation::Store),
                            206_000.. if second_join => SlackMic::Only(SlackLogLocation::Regular),
                            _ => SlackMic::Off,
                        };
                        let active = usage != SlackMic::Off;
                        let update = slack.poll_with_processes(now, usage, &both, active);
                        if let Some(event) = observe_slack(&mut tracker, update, now, active) {
                            events.push((now, event));
                        }
                    }
                    let mut expected = vec![
                        (4_000, MeetingEvent::started(MeetingApp::SlackHuddle)),
                        (220_000, MeetingEvent::Ended(MeetingApp::SlackHuddle)),
                    ];
                    if second_join {
                        expected.push((244_000, MeetingEvent::started(MeetingApp::SlackHuddle)));
                    }
                    assert_eq!(events, expected, "{mic} {second_join} {split}");
                }
            }
        }
    }

    // [MTG-050][MTG-051]
    #[test]
    fn first_join_in_one_read_determines_the_install() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = [
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
            SlackProcess::from_image_path(Some(REGULAR_EXE), parse_stamp("11/28/26, 13:22:40:000")),
        ];
        fs::write(&regular, started_join_lines()).unwrap();
        append_log(&regular, &join_line_at("11/28/26, 13:22:42:000"));
        assert!(slack
            .poll_with_processes(0, false, &both, false)
            .view
            .in_huddle());
        split_files(&regular, &package, false);
        let update = slack.poll_with_processes(2_000, false, &both, false);
        assert_eq!(update.switched_log_location, Some(SlackLogLocation::Store));
    }

    // [MTG-050]
    #[test]
    fn peer_before_started_does_not_replace_own_join() {
        let root = dir();
        let (mut slack, regular, package) = store_and_regular_logs(root.path());
        let both = [
            SlackProcess::from_image_path(Some(STORE_EXE), Some(0)),
            SlackProcess::from_image_path(Some(REGULAR_EXE), parse_stamp("11/28/26, 13:22:30:000")),
        ];
        fs::write(&regular, join_line_at("11/28/26, 13:22:20:000")).unwrap();
        assert!(!slack.poll_with_processes(0, false, &both, false).view.in_huddle());
        append_log(&regular, &started_join_lines());
        assert!(slack.poll_with_processes(2_000, false, &both, false).view.in_huddle());
        split_files(&regular, &package, true);
        slack.poll_with_processes(4_000, false, &both, false);
        assert_eq!(slack.log.as_ref().unwrap().path, regular);
    }

    // [MTG-052][LOG-005]
    #[test]
    fn finding_log_changes_the_reason_once_until_join_with_start() {
        let folder = dir();
        let log = folder.path().join(LOG_FILE_NAME);
        let mut slack = watcher(folder.path());
        let unknown = [SlackProcess::default()];
        let update = slack.poll_with_processes(0, true, &unknown, false);
        assert_eq!(
            update.switched_to_microphone,
            Some(SlackFallbackReason::NotFound)
        );
        fs::write(&log, started_join_lines()).unwrap();
        let found = slack.poll_with_processes(60_000, true, &unknown, false);
        assert_eq!(
            found.switched_to_microphone,
            Some(SlackFallbackReason::StartUnavailable)
        );
        let waiting = slack.poll(62_000, true, Some(0));
        assert_eq!(waiting.switched_to_microphone, None);
        assert_eq!(
            waiting.view.reason,
            Some(SlackFallbackReason::StartUnavailable)
        );
        append_log(&log, &join_line());
        assert!(slack.poll(64_000, true, Some(0)).returned_to_log);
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
            let mut poll = |now| {
                let update = slack.poll_with_processes(now, false, &processes, false);
                assert_eq!(update.view.mode, SlackMode::Log);
                let event = tracker.observe(
                    &Observation {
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
    // [MTG-050][MTG-051]
    #[test]
    fn package_rotation_moves_both_files_without_interrupting_the_meeting() {
        check_package_rotation(true, true);
    }

    /// 前のログが元の場所に残り、専用のログに参加の行がある場合も会議は続く。
    // [MTG-050][MTG-051]
    #[test]
    fn package_rotation_moves_only_the_new_log_with_a_join() {
        check_package_rotation(false, true);
    }

    /// 新しいログも元の場所にある場合は監視先を変えない。
    // [MTG-050][MTG-051]
    #[test]
    fn package_rotation_keeps_both_files_in_roaming() {
        check_package_rotation(false, false);
    }

    /// 専用のログが一時的に消えても、通常版の終了の猶予を延ばさない。
    // [MTG-050][MTG-008]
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

    /// 設定をオフにしても会議と猶予の間は対応を保ち、終了後と再検索時に消す。
    // [MTG-018][MTG-050][MTG-051][MTG-052]
    #[test]
    fn package_log_mapping_expires_after_grace_or_a_new_search() {
        let root = dir();
        let roaming = root.path().join("roaming");
        let log = regular_log(&roaming);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, started_join_lines()).unwrap();
        let mut slack = SlackWatcher::with_roots(root.path().join("local"), roaming);
        let store = [SlackProcess::from_image_path(Some(STORE_EXE), Some(0))];
        assert!(slack
            .poll_with_processes(0, false, &store, false)
            .view
            .in_huddle());
        assert!(!slack.clear_package_logs_if_idle());
        assert!(!slack
            .poll_with_processes(2_000, false, &[], false)
            .view
            .in_huddle());
        assert!(!slack.clear_package_logs_if_idle());
        slack.poll_with_processes(DEFAULT_END_GRACE_MS, false, &[], false);
        assert!(slack.clear_package_logs_if_idle());
        assert!(slack.package_logs.is_empty());

        let now = DEFAULT_END_GRACE_MS + 2_000;
        slack.poll_with_processes(now, false, &store, false);
        fs::remove_file(log).unwrap();
        let missing = now + 2_000;
        slack.poll_with_processes(missing, false, &store, false);
        assert!(!slack.clear_package_logs_if_idle());
        assert!(!slack.package_logs.is_empty());
        slack.poll_with_processes(missing + MISSING_GRACE_MS, false, &store, false);
        assert!(slack.package_logs.is_empty());
    }

    /// 退出後の猶予を過ぎたら、再起動前の STARTED と他の人の参加行を根拠にしない。
    // [MTG-050]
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
    // [MTG-050][MTG-053]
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
        assert_eq!(not_started.view.huddle_state.as_deref(), Some("NOT_STARTED"));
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
        assert_eq!(after_leave.view.room.as_ref().unwrap().kind, SlackLineKind::Join);
        assert_eq!(after_leave.view.huddle_state.as_deref(), Some("SURVEY"));
        assert!(!after_leave.view.in_huddle_with_capture(false));
        assert!(!after_leave.view.in_huddle_with_capture(true));
        assert_no_secrets(&after_leave.view);
    }

    /// Slack の再起動より前の huddleState は未取得（None）として扱う。
    /// 再起動前に古い STARTED が残っていても、再起動後の他人の参加の行だけでは候補にしない。
    /// 再起動後に録音セッションが Active なら未取得の補完で候補にし、新しい STARTED が来れば録音セッション無しでも候補にする。
    // [MTG-050][MTG-053]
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
    // [MTG-050][MTG-051]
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
    // [MTG-051][MTG-052]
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
        let mut f = std::fs::OpenOptions::new().append(true).open(&current).unwrap();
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
    // [MTG-049][MTG-051][MTG-052]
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

    /// 複数の場所に Slack のログがあるときは、監視中も検索の間隔ごとに確認し、更新がより新しいログへ切り替える。
    /// 一時不在の猶予中は古い別ログへ切り替えない。
    // [MTG-049][MTG-051][LOG-005]
    #[test]
    fn switches_to_strictly_newer_log_in_another_install_on_search_interval() {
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
        let touch = |path: &Path, secs: u64| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };

        fs::write(&store_log, started_join_lines()).unwrap();
        fs::write(&regular_log, leave_line()).unwrap();
        touch(&store_log, 10);
        touch(&regular_log, 5);

        let mut slack = SlackWatcher::with_roots(&local, &roaming);
        assert!(slack.poll(0, false, Some(0)).view.in_huddle());

        // 更新時刻が同じだけでは切り替えない。
        touch(&regular_log, 10);
        assert!(slack.poll(SEARCH_INTERVAL_MS, false, Some(0)).view.in_huddle());

        // 監視中のログが一時的に無い間（猶予内）は、古い別ログへ切り替えない。
        let store_rotated = store_log.with_file_name(ROTATED_FILE_NAME);
        fs::rename(&store_log, &store_rotated).unwrap();
        let during_rotation = slack.poll(SEARCH_INTERVAL_MS + 2_000, false, Some(0));
        assert_eq!(during_rotation.view.mode, SlackMode::Log);
        assert!(during_rotation.view.in_huddle());
        fs::write(&store_log, leave_line()).unwrap();
        touch(&store_log, 15);
        assert!(
            !slack
                .poll(SEARCH_INTERVAL_MS + 4_000, false, Some(0))
                .view
                .in_huddle()
        );

        // 別の場所のログがより新しくなったら、次の検索間隔でそちらへ切り替える。
        fs::write(&regular_log, started_join_lines()).unwrap();
        touch(&regular_log, 30);
        assert!(
            !slack
                .poll(SEARCH_INTERVAL_MS * 2 - 1, false, Some(0))
                .view
                .in_huddle(),
            "検索の間隔までは切り替えない"
        );
        let switched = slack.poll(SEARCH_INTERVAL_MS * 2, false, Some(0));
        assert!(
            switched.view.in_huddle(),
            "更新がより新しい別場所のログへ切り替える"
        );
        assert_eq!(
            switched.switched_log_location,
            Some(SlackLogLocation::Regular)
        );
        assert_eq!(
            slack
                .poll(SEARCH_INTERVAL_MS * 2 + 2_000, false, Some(0))
                .switched_log_location,
            None
        );
    }

    /// 場所が一つのときは、最初に読んだ回、ログが回った回、見つけ直した回にも場所の変更を報告しない。
    // [MTG-049][LOG-005]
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

    /// 参加中および終了の猶予（20 秒）の間は、別の場所のログがより新しくても切り替わらず会議が続く。
    /// 退出して猶予を過ぎたあとは、更新時刻がより新しい別場所のログへ切り替わる。
    // [MTG-049][MTG-050][MTG-008]
    #[test]
    fn does_not_switch_to_newer_log_while_in_huddle_or_end_grace_and_switches_after_leave() {
        use crate::meetings::{
            CaptureSignal, CaptureSnap, MeetingApp, MeetingEvent, MeetingTracker, Observation,
            Phase,
        };
        use std::io::Write;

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

        let slack_capture = |active: bool| {
            let sessions = if active {
                vec![CaptureSnap {
                    name: "slack.exe".into(),
                    state: "active".into(),
                }]
            } else {
                Vec::new()
            };
            CaptureSignal {
                opened: true,
                complete: true,
                sessions,
            }
        };
        let obs = |view: SlackView, capture_active: bool| Observation {
            slack: Some(view),
            capture: Some(slack_capture(capture_active)),
            ..Observation::default()
        };

        fs::write(&store_log, started_join_lines()).unwrap();
        fs::write(&regular_log, leave_line()).unwrap();
        set_mtime_secs(&store_log, 10);
        set_mtime_secs(&regular_log, 5);

        let mut slack = SlackWatcher::with_roots(&local, &roaming);
        let mut tracker = MeetingTracker::default();

        let initial = slack.poll_with_capture(0, false, Some(0), false);
        assert!(initial.view.in_huddle_with_capture(false));
        assert_eq!(tracker.observe(&obs(initial.view, false), None, 0), None);
        let confirm = slack.poll_with_capture(4_000, false, Some(0), false);
        assert_eq!(
            tracker.observe(&obs(confirm.view, false), None, 4_000),
            Some(MeetingEvent::started(MeetingApp::SlackHuddle))
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 1. 参加の行と STARTED で参加中: 別場所のログがより新しくても切り替わらず会議が続く。
        set_mtime_secs(&regular_log, 30);
        let at_interval = slack.poll_with_capture(SEARCH_INTERVAL_MS, false, Some(0), false);
        assert!(
            at_interval.view.in_huddle_with_capture(false),
            "参加中は別場所のログが新しくても切り替えない"
        );
        assert_eq!(
            tracker.observe(&obs(at_interval.view, false), None, SEARCH_INTERVAL_MS),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 2. slack.exe の一時的な未検出による終了の猶予（20 秒）の間も切り替えない。
        let before_blip = SEARCH_INTERVAL_MS * 2 - 10_000;
        let still_active = slack.poll_with_capture(before_blip, false, Some(0), false);
        assert!(still_active.view.in_huddle_with_capture(false));
        assert_eq!(
            tracker.observe(&obs(still_active.view, false), None, before_blip),
            None
        );
        let blip = slack.poll_with_capture(SEARCH_INTERVAL_MS * 2, false, None, false);
        assert!(!blip.view.in_huddle_with_capture(false));
        assert_eq!(
            tracker.observe(&obs(blip.view, false), None, SEARCH_INTERVAL_MS * 2),
            None
        );
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::SlackHuddle));
        let recovered = slack.poll_with_capture(
            before_blip + DEFAULT_END_GRACE_MS - 1,
            false,
            Some(0),
            false,
        );
        assert!(
            recovered.view.in_huddle_with_capture(false),
            "終了の猶予の間に別ログへ切り替わらないため、slack.exe が戻れば参加中に戻る"
        );
        assert_eq!(
            tracker.observe(
                &obs(recovered.view, false),
                None,
                before_blip + DEFAULT_END_GRACE_MS - 1
            ),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 3. 退出の行のあとも STARTED かつ録音セッション Active で参加中なら切り替えない。
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&store_log)
            .unwrap();
        f.write_all(leave_line().as_bytes()).unwrap();
        drop(f);
        set_mtime_secs(&store_log, 35);
        set_mtime_secs(&regular_log, 40);
        let held_by_capture =
            slack.poll_with_capture(SEARCH_INTERVAL_MS * 3, true, Some(0), true);
        assert!(
            held_by_capture.view.in_huddle_with_capture(true),
            "退出の行のあとでも STARTED かつ録音セッション Active の間は切り替えない"
        );
        assert_eq!(
            tracker.observe(
                &obs(held_by_capture.view, true),
                None,
                SEARCH_INTERVAL_MS * 3
            ),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 録音セッションの一時的な非 Active による終了の猶予（20 秒）の間も切り替えない。
        let before_mute = SEARCH_INTERVAL_MS * 4 - 10_000;
        let still_held = slack.poll_with_capture(before_mute, true, Some(0), true);
        assert!(still_held.view.in_huddle_with_capture(true));
        assert_eq!(
            tracker.observe(&obs(still_held.view, true), None, before_mute),
            None
        );
        let muted = slack.poll_with_capture(SEARCH_INTERVAL_MS * 4, true, Some(0), false);
        assert!(!muted.view.in_huddle_with_capture(false));
        assert_eq!(
            tracker.observe(&obs(muted.view, false), None, SEARCH_INTERVAL_MS * 4),
            None
        );
        assert_eq!(tracker.phase(), Phase::Fading(MeetingApp::SlackHuddle));
        let unmuted = slack.poll_with_capture(
            before_mute + DEFAULT_END_GRACE_MS - 1,
            true,
            Some(0),
            true,
        );
        assert!(
            unmuted.view.in_huddle_with_capture(true),
            "終了の猶予の間に録音セッションが Active へ戻れば会議が続く"
        );
        assert_eq!(
            tracker.observe(
                &obs(unmuted.view, true),
                None,
                before_mute + DEFAULT_END_GRACE_MS - 1
            ),
            None
        );
        assert_eq!(tracker.phase(), Phase::Active(MeetingApp::SlackHuddle));

        // 4. 退出して終了の猶予を過ぎたあとは、更新時刻が同じなら切り替わらず、より新しければ切り替わる。
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&store_log)
            .unwrap();
        f.write_all(state_line_named("NOT_STARTED").as_bytes())
            .unwrap();
        drop(f);
        set_mtime_secs(&store_log, 60);
        let leave_at = before_mute + DEFAULT_END_GRACE_MS + 2_000;
        let left = slack.poll_with_capture(leave_at, false, Some(0), false);
        assert!(!left.view.in_huddle_with_capture(false));
        assert_eq!(tracker.observe(&obs(left.view, false), None, leave_at), None);
        let ended_at = before_mute + DEFAULT_END_GRACE_MS * 2;
        let ended_poll = slack.poll_with_capture(ended_at, false, Some(0), false);
        assert_eq!(
            tracker.observe(&obs(ended_poll.view, false), None, ended_at),
            Some(MeetingEvent::Ended(MeetingApp::SlackHuddle))
        );

        fs::write(&regular_log, started_join_lines()).unwrap();
        set_mtime_secs(&regular_log, 60);
        let same_mtime = slack.poll_with_capture(SEARCH_INTERVAL_MS * 5, false, Some(0), false);
        assert!(
            !same_mtime.view.in_huddle_with_capture(false),
            "参加中でないときも更新時刻が同じだけでは切り替えない"
        );

        set_mtime_secs(&regular_log, 70);
        assert!(
            !slack
                .poll_with_capture(SEARCH_INTERVAL_MS * 6 - 1, false, Some(0), false)
                .view
                .in_huddle_with_capture(false),
            "次の確認の間隔までは切り替えない"
        );
        let switched = slack.poll_with_capture(SEARCH_INTERVAL_MS * 6, false, Some(0), false);
        assert!(
            switched.view.in_huddle_with_capture(false),
            "退出して猶予を過ぎたあとは、より新しい別場所のログへ切り替える"
        );
    }

    /// 監視中のファイルが 20 秒以上見つからないときの再検索で、別の場所のログが見つかる経路を確かめる。
    /// 猶予内は別場所へ切り替えず、猶予が切れた時点で保持状態を片づけて別場所のログを読む。
    // [MTG-049][MTG-051][MTG-052]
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
    // [MTG-049][MTG-052]
    #[test]
    fn not_found_recovery_continues_active_huddle_and_mic_fallback_holds_log_while_active() {
        use crate::meetings::{MeetingApp, MeetingEvent, MeetingTracker, MicUser, Observation, Phase};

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

        // 2. BadTimestamp でマイク判定フォールバック中に会議が続いている間は、
        //    別場所の古い参加・退出履歴を含むログへ切り替えない。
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
            "マイク判定フォールバックで会議中は別場所のログへ切り替えない"
        );
        assert!(!during_mic.returned_to_log);

        // マイク使用が終わって終了の猶予を過ぎたあとは、別場所の新しいログへ切り替える。
        let idle_at = SEARCH_INTERVAL_MS + 2_000;
        assert_eq!(
            fallback_watcher.poll(idle_at, false, Some(0)).view.mode,
            SlackMode::Microphone
        );
        let after_grace = fallback_watcher.poll(SEARCH_INTERVAL_MS * 2, false, Some(0));
        assert_eq!(after_grace.view.mode, SlackMode::Log);
        assert!(after_grace.returned_to_log);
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
}
