//! アプリの起動・終了・パニック・Windows セッション終了の追跡と記録。
//!
//! - 起動時に前回の終了記録（`app.exit`）が欠けていた場合、`app.previous_exit_missing` を記録する
//! - Rust のパニック時に、発生箇所（アプリ自身のソースファイル・行・列）とスレッド区分・進行中の処理だけを
//!   `app.panic` に記録する（パニックメッセージ・スタックトレース・外部クレートのパスは書かない）
//! - Windows では `WM_QUERYENDSESSION`・`WM_ENDSESSION` を観測し、`app.session_ending` を記録する

use std::cell::Cell;
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, RwLock, TryLockError};
use std::thread::ThreadId;

use kiroscribe_core::debug_log::{
    detect_os_reboot, format_ms, sanitize_app_source_file, ActiveWorkKind, DebugLog, ExitReason,
    LogEvent, PanicOrigin, PanicThreadKind, PreviousSessionSummary, SessionEndFlags,
    SessionEndPhase,
};
use kiroscribe_core::Database;
use serde::{Deserialize, Serialize};
use tauri::Manager;

use crate::background::BackgroundState;
use crate::runtime::AppHandle;
use crate::state::AppState;

/// データベース（`settings` テーブル）に保存する前回起動状態のキー。
/// デバッグ用 ZIP には含めない。
pub const RUN_STATE_KEY: &str = "app.runState";

/// ログの `app.started` と DB の `started_at_ms` が同じ起動回を指すとみなす許容差（ミリ秒）。
const SESSION_MATCH_TOLERANCE_MS: i64 = 60_000;

/// 進行中処理の件数をスレッド間でロックなしに数えるカウンタ。
/// パニックフックからも安全に読み出せる。
#[derive(Default)]
pub struct ActiveWorkCounters {
    counts: [AtomicUsize; 5],
}

impl ActiveWorkCounters {
    const ALL: [ActiveWorkKind; 5] = [
        ActiveWorkKind::Recording,
        ActiveWorkKind::RecordingFinishing,
        ActiveWorkKind::Enhance,
        ActiveWorkKind::Chat,
        ActiveWorkKind::UpdateInstalling,
    ];

    const fn index(kind: ActiveWorkKind) -> usize {
        match kind {
            ActiveWorkKind::Recording => 0,
            ActiveWorkKind::RecordingFinishing => 1,
            ActiveWorkKind::Enhance => 2,
            ActiveWorkKind::Chat => 3,
            ActiveWorkKind::UpdateInstalling => 4,
        }
    }

    fn increment(&self, kind: ActiveWorkKind) {
        self.counts[Self::index(kind)].fetch_add(1, Ordering::SeqCst);
    }

    fn decrement(&self, kind: ActiveWorkKind) {
        self.counts[Self::index(kind)].fetch_sub(1, Ordering::SeqCst);
    }

    /// 1 件以上進行中の処理区分を固定順で返す。
    pub fn snapshot(&self) -> Vec<ActiveWorkKind> {
        Self::ALL
            .into_iter()
            .filter(|&kind| self.counts[Self::index(kind)].load(Ordering::SeqCst) > 0)
            .collect()
    }
}

/// 進行中処理の RAII ガード。正常終了・失敗・キャンセル・パニックのいずれでも件数を戻す。
pub struct ActiveWorkGuard {
    counters: Arc<ActiveWorkCounters>,
    kind: ActiveWorkKind,
}

impl Drop for ActiveWorkGuard {
    fn drop(&mut self) {
        self.counters.decrement(self.kind);
    }
}

/// データベースに保存する実行状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunState {
    pub started_at_ms: i64,
    #[serde(default)]
    pub os_uptime_ms: Option<u64>,
    pub clean_exit: bool,
    #[serde(default)]
    pub exit_reason: Option<ExitReason>,
    /// 起動したときのアプリの版
    #[serde(default)]
    pub app_version: Option<String>,
}

/// アプリのライフサイクル状態（Tauri state として管理する）。
#[derive(Default)]
pub struct LifecycleState {
    active_work: Arc<ActiveWorkCounters>,
    /// 明示的に設定された終了理由（0=未設定、1=TrayQuit、2=SessionEnding、3=StartupFailed、4=Update、5=Other）。
    exit_reason: AtomicU8,
    /// Windows からセッション終了通知（`query` / `ending`）を受けている状態か。
    session_ending: AtomicBool,
    /// 今回起動の実行状態（終了時の更新や更新失敗時の復元に使う）。
    current_run: Mutex<Option<RunState>>,
}

impl LifecycleState {
    const REASON_TRAY_QUIT: u8 = 1;
    const REASON_SESSION_ENDING: u8 = 2;
    const REASON_STARTUP_FAILED: u8 = 3;
    const REASON_UPDATE: u8 = 4;
    const REASON_OTHER: u8 = 5;

    fn encode_reason(reason: ExitReason) -> u8 {
        match reason {
            ExitReason::TrayQuit => Self::REASON_TRAY_QUIT,
            ExitReason::SessionEnding => Self::REASON_SESSION_ENDING,
            ExitReason::StartupFailed => Self::REASON_STARTUP_FAILED,
            ExitReason::Update => Self::REASON_UPDATE,
            ExitReason::Other => Self::REASON_OTHER,
        }
    }

    fn decode_reason(code: u8) -> Option<ExitReason> {
        match code {
            Self::REASON_TRAY_QUIT => Some(ExitReason::TrayQuit),
            Self::REASON_SESSION_ENDING => Some(ExitReason::SessionEnding),
            Self::REASON_STARTUP_FAILED => Some(ExitReason::StartupFailed),
            Self::REASON_UPDATE => Some(ExitReason::Update),
            Self::REASON_OTHER => Some(ExitReason::Other),
            _ => None,
        }
    }

    pub fn counters(&self) -> Arc<ActiveWorkCounters> {
        Arc::clone(&self.active_work)
    }

    pub fn track_work(&self, kind: ActiveWorkKind) -> ActiveWorkGuard {
        self.active_work.increment(kind);
        ActiveWorkGuard {
            counters: Arc::clone(&self.active_work),
            kind,
        }
    }

    #[cfg(test)]
    pub fn active_work(&self) -> Vec<ActiveWorkKind> {
        self.active_work.snapshot()
    }

    pub fn set_exit_reason(&self, reason: ExitReason) {
        self.exit_reason
            .store(Self::encode_reason(reason), Ordering::SeqCst);
    }

    pub fn set_session_ending(&self, ending: bool) {
        self.session_ending.store(ending, Ordering::SeqCst);
    }

    /// 終了時の理由を決める。明示的な理由を優先し、未設定ならセッション終了・トレイ終了・その他の順で判定する。
    pub fn resolve_exit_reason(&self, quitting: bool) -> ExitReason {
        if let Some(reason) = Self::decode_reason(self.exit_reason.load(Ordering::SeqCst)) {
            return reason;
        }
        if self.session_ending.load(Ordering::SeqCst) {
            return ExitReason::SessionEnding;
        }
        if quitting {
            return ExitReason::TrayQuit;
        }
        ExitReason::Other
    }

    fn set_current_run(&self, state: RunState) {
        *self
            .current_run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(state);
    }

    fn current_run(&self) -> Option<RunState> {
        self.current_run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// 進行中処理の開始を記録し、ドロップ時に自動で解除するガードを返す。
pub fn track_work(app: &AppHandle, kind: ActiveWorkKind) -> Option<ActiveWorkGuard> {
    app.try_state::<LifecycleState>()
        .map(|state| state.track_work(kind))
}

/// 明示的な終了理由を設定する。
pub fn set_exit_reason(app: &AppHandle, reason: ExitReason) {
    if let Some(state) = app.try_state::<LifecycleState>() {
        state.set_exit_reason(reason);
    }
}

/// 現在のアプリ状態から終了理由を決める。
pub fn resolve_exit_reason(app: &AppHandle) -> ExitReason {
    let quitting = app
        .try_state::<BackgroundState>()
        .is_some_and(|background| background.is_quitting());
    match app.try_state::<LifecycleState>() {
        Some(state) => state.resolve_exit_reason(quitting),
        None if quitting => ExitReason::TrayQuit,
        None => ExitReason::Other,
    }
}

/// Windows のセッション終了通知を記録し、終了理由判定用のフラグを更新する。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn record_session_end(app: &AppHandle, phase: SessionEndPhase, flags: SessionEndFlags) {
    if let Some(state) = app.try_state::<LifecycleState>() {
        state.set_session_ending(phase != SessionEndPhase::Cancelled);
    }
    crate::debug::record(
        app,
        LogEvent::AppSessionEnding {
            phase,
            kind: flags.kind,
            logoff: flags.logoff,
            close_app: flags.close_app,
            critical: flags.critical,
        },
    );
}

/// Windows のメインウィンドウおよびイベントループ用の隠しウィンドウに
/// `WM_QUERYENDSESSION`・`WM_ENDSESSION` の監視を取り付ける。
/// メインスレッド（`setup`）から呼ぶこと。
#[cfg(windows)]
pub fn install_session_end_watcher(app: &AppHandle) {
    use crate::background::MAIN_LABEL;

    let main_hwnd = app
        .get_webview_window(MAIN_LABEL)
        .and_then(|window| window.hwnd().ok())
        .map(|hwnd| hwnd.0 as isize);
    let handle = app.clone();
    kiroscribe_core::windows_session::install_session_end_watchers_for_thread(
        main_hwnd,
        move |phase, flags| record_session_end(&handle, phase, flags),
    );
}

// ---- パニックフック ----

#[derive(Clone)]
struct PanicHookTarget {
    log: DebugLog,
    counters: Arc<ActiveWorkCounters>,
    main_thread: ThreadId,
}

static PANIC_TARGET: RwLock<Option<PanicHookTarget>> = RwLock::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();

thread_local! {
    static IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

struct ReentrancyGuard;

impl ReentrancyGuard {
    fn enter() -> Option<Self> {
        IN_PANIC_HOOK.with(|flag| {
            if flag.get() {
                return None;
            }
            flag.set(true);
            Some(Self)
        })
    }
}

impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        IN_PANIC_HOOK.with(|flag| flag.set(false));
    }
}

/// パニック発生箇所とスレッド情報・進行中処理から `LogEvent::AppPanic` を組み立てる。
/// パニックメッセージや外部クレートのパスは含めない。
pub(crate) fn build_panic_event(
    location: Option<(&str, u32, u32)>,
    thread_name: Option<&str>,
    is_main: bool,
    active_work: Vec<ActiveWorkKind>,
) -> LogEvent {
    let (origin, file, line, col) = match location {
        Some((raw_file, line, col)) => match sanitize_app_source_file(raw_file) {
            Some(app_file) => (PanicOrigin::App, Some(app_file), Some(line), Some(col)),
            None => (PanicOrigin::External, None, None, None),
        },
        None => (PanicOrigin::Unknown, None, None, None),
    };
    LogEvent::AppPanic {
        origin,
        file,
        line,
        col,
        thread: PanicThreadKind::classify(thread_name, is_main),
        active_work,
    }
}

fn record_panic_from_info(info: &PanicHookInfo<'_>) {
    let Some(_guard) = ReentrancyGuard::enter() else {
        return;
    };
    let target = match PANIC_TARGET.try_read() {
        Ok(guard) => guard.clone(),
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().clone(),
        Err(TryLockError::WouldBlock) => return,
    };
    let Some(target) = target else {
        return;
    };
    let current = std::thread::current();
    let is_main = current.id() == target.main_thread;
    let location = info
        .location()
        .map(|loc| (loc.file(), loc.line(), loc.column()));
    let event = build_panic_event(
        location,
        current.name(),
        is_main,
        target.counters.snapshot(),
    );
    let _ = target.log.record_panic(event);
}

/// パニック時に発生箇所とスレッド区分だけをデバッグログへ残すフックを登録する。
/// 既存のパニックフックは連鎖して呼ぶ。
pub fn install_panic_hook(log: DebugLog, counters: Arc<ActiveWorkCounters>, main_thread: ThreadId) {
    {
        let mut slot = PANIC_TARGET
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(PanicHookTarget {
            log,
            counters,
            main_thread,
        });
    }
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record_panic_from_info(info);
            prev(info);
        }));
    });
}

#[cfg(all(test, feature = "e2e"))]
pub(crate) fn clear_panic_hook_target() {
    let mut slot = PANIC_TARGET
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = None;
}

// ---- 前回起動の終了確認と DB 永続化 ----

pub(crate) fn load_run_state(db: &Database) -> Option<RunState> {
    let raw = db.get_value(RUN_STATE_KEY).ok().flatten()?;
    serde_json::from_str::<RunState>(&raw).ok()
}

pub(crate) fn save_run_state(db: &Database, state: &RunState) {
    if let Ok(json) = serde_json::to_string(state) {
        let _ = db.set_value(RUN_STATE_KEY, &json);
    }
}

fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// ログから読んだ前回起動の要約が、DB の `RunState` と同じ起動回を指しているか。
fn log_matches_run_state(prev_run: &RunState, log: &PreviousSessionSummary) -> bool {
    if let Some(started_ms) = log.prev_started_at.as_deref().and_then(parse_rfc3339_ms) {
        return (started_ms - prev_run.started_at_ms).abs() <= SESSION_MATCH_TOLERANCE_MS;
    }
    if let Some(last_ms) = log.last_event_at.as_deref().and_then(parse_rfc3339_ms) {
        return last_ms
            >= prev_run
                .started_at_ms
                .saturating_sub(SESSION_MATCH_TOLERANCE_MS);
    }
    false
}

/// DB の前回実行状態と既存ログの要約から、終了記録の欠落を判定する。
/// 終了記録が残っている場合や更新の引き継ぎでは `None` を返す。
pub(crate) fn evaluate_previous_exit(
    prev_run: Option<&RunState>,
    prev_log: Option<&PreviousSessionSummary>,
    restarted_after_update: bool,
    curr_started_at_ms: i64,
    curr_uptime_ms: Option<u64>,
    curr_app_version: &str,
) -> Option<LogEvent> {
    match prev_run {
        Some(run) => {
            if run.clean_exit || restarted_after_update {
                return None;
            }
            let matched_log = prev_log.filter(|log| log_matches_run_state(run, log));
            if matched_log.is_some_and(|log| log.ended_with_exit && !log.hit_log_full) {
                return None;
            }
            let prev_started_at = matched_log
                .and_then(|log| log.prev_started_at.clone())
                .or_else(|| {
                    let formatted = format_ms(run.started_at_ms);
                    (!formatted.is_empty()).then_some(formatted)
                });
            Some(LogEvent::AppPreviousExitMissing {
                prev_started_at,
                last_event: matched_log.and_then(|log| log.last_event.clone()),
                last_event_at: matched_log.and_then(|log| log.last_event_at.clone()),
                active_work: matched_log
                    .map(|log| log.active_work.clone())
                    .unwrap_or_default(),
                os_rebooted: detect_os_reboot(
                    run.started_at_ms,
                    run.os_uptime_ms,
                    curr_started_at_ms,
                    curr_uptime_ms,
                ),
                had_panic: matched_log.is_some_and(|log| log.had_panic),
                had_session_ending: matched_log.is_some_and(|log| log.had_session_ending),
                version_changed: run
                    .app_version
                    .as_deref()
                    .map(|prev| prev != curr_app_version),
            })
        }
        None => {
            let log = prev_log?;
            if log.ended_with_exit
                || log.hit_log_full
                || restarted_after_update
                || log.ended_with_update_installing
            {
                return None;
            }
            Some(LogEvent::AppPreviousExitMissing {
                prev_started_at: log.prev_started_at.clone(),
                last_event: log.last_event.clone(),
                last_event_at: log.last_event_at.clone(),
                active_work: log.active_work.clone(),
                os_rebooted: None,
                had_panic: log.had_panic,
                had_session_ending: log.had_session_ending,
                version_changed: None,
            })
        }
    }
}

/// 起動時に DB を開いた直後に呼び、前回の終了記録欠落を確認・記録してから今回の起動状態を保存する。
pub fn on_startup_db_opened(
    app: &AppHandle,
    db: &Database,
    prev_log: Option<&PreviousSessionSummary>,
    restarted_after_update: bool,
    started_at_ms: i64,
    curr_uptime_ms: Option<u64>,
) -> Option<LogEvent> {
    let prev_run = load_run_state(db);
    let app_version = app.package_info().version.to_string();
    let missing = evaluate_previous_exit(
        prev_run.as_ref(),
        prev_log,
        restarted_after_update,
        started_at_ms,
        curr_uptime_ms,
        &app_version,
    );
    if let Some(event) = &missing {
        crate::debug::record(app, event.clone());
    }
    let current = RunState {
        started_at_ms,
        os_uptime_ms: curr_uptime_ms,
        clean_exit: false,
        exit_reason: None,
        app_version: Some(app_version),
    };
    save_run_state(db, &current);
    if let Some(state) = app.try_state::<LifecycleState>() {
        state.set_current_run(current);
    }
    missing
}

/// 正常終了を DB に記録する。
pub fn mark_clean_exit(app: &AppHandle, db: &Database, reason: ExitReason) {
    let base = app
        .try_state::<LifecycleState>()
        .and_then(|state| state.current_run())
        .or_else(|| load_run_state(db));
    let Some(mut run) = base else {
        return;
    };
    run.clean_exit = true;
    run.exit_reason = Some(reason);
    save_run_state(db, &run);
    if let Some(state) = app.try_state::<LifecycleState>() {
        state.set_current_run(run);
    }
}

/// `AppState` が登録されている場合に、正常終了を DB に記録する。
pub fn mark_clean_exit_for_app(app: &AppHandle, reason: ExitReason) {
    if let Some(state) = app.try_state::<AppState>() {
        mark_clean_exit(app, &state.db(), reason);
    }
}

/// 更新のインストーラ起動に失敗した場合など、正常終了扱いを取り消して実行中状態に戻す。
pub fn restore_running_state(app: &AppHandle, db: &Database) {
    let base = app
        .try_state::<LifecycleState>()
        .and_then(|state| state.current_run())
        .or_else(|| load_run_state(db));
    let Some(mut run) = base else {
        return;
    };
    run.clean_exit = false;
    run.exit_reason = None;
    save_run_state(db, &run);
    if let Some(state) = app.try_state::<LifecycleState>() {
        state.set_current_run(run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prev_summary(
        prev_started_at: Option<&str>,
        last_event: Option<&str>,
        last_event_at: Option<&str>,
    ) -> PreviousSessionSummary {
        PreviousSessionSummary {
            prev_started_at: prev_started_at.map(str::to_string),
            last_event: last_event.map(str::to_string),
            last_event_at: last_event_at.map(str::to_string),
            active_work: Vec::new(),
            ended_with_exit: false,
            had_panic: false,
            had_session_ending: false,
            hit_log_full: false,
            ended_with_update_installing: false,
        }
    }

    // [LOG-013]
    #[test]
    fn active_work_guards_count_concurrent_tasks_and_clean_up_on_drop() {
        let state = LifecycleState::default();
        assert!(state.active_work().is_empty());

        let g1 = state.track_work(ActiveWorkKind::Enhance);
        let g2 = state.track_work(ActiveWorkKind::Enhance);
        let g3 = state.track_work(ActiveWorkKind::Recording);
        assert_eq!(
            state.active_work(),
            vec![ActiveWorkKind::Recording, ActiveWorkKind::Enhance]
        );

        drop(g1);
        assert_eq!(
            state.active_work(),
            vec![ActiveWorkKind::Recording, ActiveWorkKind::Enhance],
            "同じ区分の別タスクが残っているあいだは進行中として残る"
        );
        drop(g2);
        assert_eq!(state.active_work(), vec![ActiveWorkKind::Recording]);
        drop(g3);
        assert!(state.active_work().is_empty());
    }

    // [LOG-003][LOG-013]
    #[test]
    fn exit_reason_resolution_respects_priority_and_session_cancel() {
        let state = LifecycleState::default();
        assert_eq!(state.resolve_exit_reason(false), ExitReason::Other);
        assert_eq!(state.resolve_exit_reason(true), ExitReason::TrayQuit);

        state.set_session_ending(true);
        assert_eq!(state.resolve_exit_reason(false), ExitReason::SessionEnding);
        state.set_session_ending(false);
        assert_eq!(state.resolve_exit_reason(false), ExitReason::Other);

        state.set_session_ending(true);
        state.set_exit_reason(ExitReason::TrayQuit);
        assert_eq!(state.resolve_exit_reason(true), ExitReason::TrayQuit);

        state.set_exit_reason(ExitReason::StartupFailed);
        assert_eq!(state.resolve_exit_reason(false), ExitReason::StartupFailed);

        state.set_exit_reason(ExitReason::Update);
        assert_eq!(state.resolve_exit_reason(false), ExitReason::Update);
    }

    // [LOG-009][LOG-013]
    #[test]
    fn build_panic_event_keeps_only_app_source_location_and_thread_kind() {
        let app_event = build_panic_event(
            Some((r"src-tauri\src\ai.rs", 204, 15)),
            Some("tokio-runtime-worker"),
            false,
            vec![ActiveWorkKind::Enhance],
        );
        match app_event {
            LogEvent::AppPanic {
                origin,
                file,
                line,
                col,
                thread,
                active_work,
            } => {
                assert_eq!(origin, PanicOrigin::App);
                assert_eq!(file.as_deref(), Some("src-tauri/src/ai.rs"));
                assert_eq!(line, Some(204));
                assert_eq!(col, Some(15));
                assert_eq!(thread, PanicThreadKind::TokioWorker);
                assert_eq!(active_work, vec![ActiveWorkKind::Enhance]);
            }
            other => panic!("想定外のイベント: {other:?}"),
        }

        // 外部クレートのパス（利用者名を含む絶対パス）は書かず origin=external にする
        let ext_event = build_panic_event(
            Some((
                r"C:\Users\alice\.cargo\registry\src\tao-0.38.0\src\lib.rs",
                10,
                2,
            )),
            Some("custom-secret-thread"),
            false,
            Vec::new(),
        );
        match ext_event {
            LogEvent::AppPanic {
                origin,
                file,
                line,
                col,
                thread,
                active_work,
            } => {
                assert_eq!(origin, PanicOrigin::External);
                assert_eq!(file, None);
                assert_eq!(line, None);
                assert_eq!(col, None);
                assert_eq!(thread, PanicThreadKind::Other);
                assert!(active_work.is_empty());
            }
            other => panic!("想定外のイベント: {other:?}"),
        }

        let unknown_event = build_panic_event(None, None, true, Vec::new());
        match unknown_event {
            LogEvent::AppPanic {
                origin,
                file,
                line,
                col,
                thread,
                active_work,
            } => {
                assert_eq!(origin, PanicOrigin::Unknown);
                assert_eq!(file, None);
                assert_eq!(line, None);
                assert_eq!(col, None);
                assert_eq!(thread, PanicThreadKind::Main);
                assert!(active_work.is_empty());
            }
            other => panic!("想定外のイベント: {other:?}"),
        }
    }

    // [LOG-013]
    #[test]
    fn evaluate_previous_exit_distinguishes_clean_update_and_missing_exits() {
        let prev_started_ms = 1_770_000_000_000_i64;
        let prev_started_str = format_ms(prev_started_ms);
        let curr_started_ms = prev_started_ms + 120_000;
        let prev_version = "0.0.1";
        let curr_version = "0.0.2";

        // 正常終了済みなら出さない
        let clean_run = RunState {
            started_at_ms: prev_started_ms,
            os_uptime_ms: Some(3_600_000),
            clean_exit: true,
            exit_reason: Some(ExitReason::TrayQuit),
            app_version: Some(prev_version.into()),
        };
        assert!(evaluate_previous_exit(
            Some(&clean_run),
            None,
            false,
            curr_started_ms,
            Some(3_720_000),
            curr_version,
        )
        .is_none());

        // 異常終了（同じ OS 起動のまま）＋ enhance 進行中
        let unclean_run = RunState {
            started_at_ms: prev_started_ms,
            os_uptime_ms: Some(3_600_000),
            clean_exit: false,
            exit_reason: None,
            app_version: Some(prev_version.into()),
        };
        let mut summary = prev_summary(
            Some(&prev_started_str),
            Some("ai.started"),
            Some(&format_ms(prev_started_ms + 30_000)),
        );
        summary.active_work = vec![ActiveWorkKind::Enhance];
        summary.had_panic = true;
        let detected = evaluate_previous_exit(
            Some(&unclean_run),
            Some(&summary),
            false,
            curr_started_ms,
            Some(3_720_000),
            curr_version,
        )
        .unwrap();
        match detected {
            LogEvent::AppPreviousExitMissing {
                prev_started_at,
                last_event,
                last_event_at,
                active_work,
                os_rebooted,
                had_panic,
                had_session_ending,
                version_changed,
            } => {
                assert_eq!(prev_started_at.as_deref(), Some(prev_started_str.as_str()));
                assert_eq!(last_event.as_deref(), Some("ai.started"));
                assert_eq!(last_event_at, Some(format_ms(prev_started_ms + 30_000)));
                assert_eq!(active_work, vec![ActiveWorkKind::Enhance]);
                assert_eq!(os_rebooted, Some(false));
                assert!(had_panic);
                assert!(!had_session_ending);
                assert_eq!(version_changed, Some(true));
            }
            other => panic!("想定外のイベント: {other:?}"),
        }

        // OS 再起動を挟んだ異常終了（稼働時間が巻き戻っている）
        let rebooted = evaluate_previous_exit(
            Some(&unclean_run),
            Some(&summary),
            false,
            curr_started_ms,
            Some(45_000),
            curr_version,
        );
        assert!(matches!(
            rebooted,
            Some(LogEvent::AppPreviousExitMissing {
                os_rebooted: Some(true),
                ..
            })
        ));

        // 更新による再起動なら出さない
        assert!(evaluate_previous_exit(
            Some(&unclean_run),
            Some(&summary),
            true,
            curr_started_ms,
            Some(3_720_000),
            curr_version,
        )
        .is_none());

        // 保存した版が今の版と同じ
        let same_version = evaluate_previous_exit(
            Some(&unclean_run),
            Some(&summary),
            false,
            curr_started_ms,
            Some(3_720_000),
            prev_version,
        );
        assert!(matches!(
            same_version,
            Some(LogEvent::AppPreviousExitMissing {
                version_changed: Some(false),
                ..
            })
        ));

        // 版を保存していない実行状態では、版が変わったかを判定しない
        let run_without_version = RunState {
            app_version: None,
            ..unclean_run.clone()
        };
        let unknown_version = evaluate_previous_exit(
            Some(&run_without_version),
            Some(&summary),
            false,
            curr_started_ms,
            Some(3_720_000),
            curr_version,
        );
        assert!(matches!(
            unknown_version,
            Some(LogEvent::AppPreviousExitMissing {
                version_changed: None,
                ..
            })
        ));

        // 旧バージョンからの初回移行（DB 状態なし）: update.installing 終わりや log.file.full は誤検知しない
        let mut old_update = prev_summary(Some(&prev_started_str), Some("update.installing"), None);
        old_update.ended_with_update_installing = true;
        assert!(evaluate_previous_exit(
            None,
            Some(&old_update),
            false,
            curr_started_ms,
            Some(100_000),
            curr_version,
        )
        .is_none());
        let mut old_full = prev_summary(Some(&prev_started_str), Some("log.file.full"), None);
        old_full.hit_log_full = true;
        assert!(evaluate_previous_exit(
            None,
            Some(&old_full),
            false,
            curr_started_ms,
            Some(100_000),
            curr_version,
        )
        .is_none());
        // 旧バージョンでの異常終了は検知する（os_rebooted は判定材料がないため None）
        let old_crash = evaluate_previous_exit(
            None,
            Some(&summary),
            false,
            curr_started_ms,
            Some(100_000),
            curr_version,
        );
        assert!(matches!(
            old_crash,
            Some(LogEvent::AppPreviousExitMissing {
                os_rebooted: None,
                had_panic: true,
                version_changed: None,
                ..
            })
        ));
    }

    /// 版の欄が無い実行状態も読める。
    // [LOG-013]
    #[test]
    fn run_state_without_app_version_is_readable() {
        let run: RunState = serde_json::from_str(
            r#"{"startedAtMs":1,"osUptimeMs":2,"cleanExit":false,"exitReason":null}"#,
        )
        .unwrap();
        assert_eq!(run.app_version, None);
    }
}
