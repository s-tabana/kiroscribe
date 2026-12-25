//! 会議の相棒の専用ウィンドウ（録音中だけ画面右下に表示する）。

use std::collections::BTreeSet;

use kiroscribe_core::companion::CompanionResult;
use kiroscribe_core::debug_log::{
    CompanionWindowFailureKind, CompanionWindowStateKind, CompanionWindowTrigger,
    ContentProtectionStatus, LogEvent,
};
use kiroscribe_core::time::Moment;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};

use super::live::{Badge, Listening, LiveSnapshot};
use super::EVENT_COMPANION_WINDOW;
use crate::background::{
    bottom_right_position, primary_monitor_geometry, set_visible_position, BackgroundState,
    MonitorGeometry, POPUP_HEIGHT, POPUP_MARGIN_BOTTOM, POPUP_MARGIN_RIGHT, POPUP_WIDTH,
};
use crate::error::CmdResult;
use crate::runtime::AppHandle;

pub const COMPANION_LABEL: &str = "companion-window";

pub const COMPANION_WIDTH: f64 = POPUP_WIDTH;
pub const COMPANION_PILL_HEIGHT: f64 = 40.0;
pub const COMPANION_GAP_ABOVE_POPUP: f64 = 10.0;
/// 会議のポップアップの有無にかかわらず、主モニターの下端から 202px 上に下端を固定する。
pub const COMPANION_MARGIN_BOTTOM: f64 =
    POPUP_MARGIN_BOTTOM + POPUP_HEIGHT + COMPANION_GAP_ABOVE_POPUP;
/// 主モニターの作業領域上端からの最小余白（論理 px）。
pub const COMPANION_MARGIN_TOP: f64 = 16.0;
/// 広げたときの論理高さの上限（px）。
pub const COMPANION_MAX_HEIGHT: f64 = 560.0;
/// 「見つかりませんでした」を先頭に表示する時間（ミリ秒）。
pub const NOT_FOUND_DISPLAY_MS: i64 = 10_000;

/// 相棒のウィンドウの画面側での表示状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompanionWindowDisplayMode {
    Pill,
    Expanded,
}

/// 一覧の先頭に一時表示する「見つかりませんでした」の項目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionNotFoundItem {
    pub segment_id: i64,
    pub target: String,
    pub remaining_ms: u64,
}

/// 相棒のウィンドウへ送る状態一式。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionWindowPayload {
    pub note_id: String,
    pub revision: u64,
    pub mode: CompanionWindowDisplayMode,
    pub has_unread_new: bool,
    pub limit_reached: bool,
    pub fresh_segment_id: Option<i64>,
    pub searching: Option<String>,
    pub not_found: Vec<CompanionNotFoundItem>,
    pub found: Vec<CompanionResult>,
}

/// メインウィンドウで指定資料の詳細を開くための通知。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCompanionDetailEvent {
    pub note_id: String,
    pub segment_id: i64,
}

/// 相棒のウィンドウの配置と大きさ（位置は物理ピクセル、幅・高さは論理 px）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowLayout {
    pub position: PhysicalPosition<i32>,
    pub width: f64,
    pub height: f64,
    pub max_height: f64,
}

/// 相棒のウィンドウの位置と高さを計算する。
/// 会議のポップアップと同じ右下基準計算を使い、作業領域からはみ出さないように収める。
pub(crate) fn companion_window_layout(
    monitor: &MonitorGeometry,
    desired_height: f64,
) -> WindowLayout {
    let scale = if monitor.scale.is_finite() && monitor.scale > 0.0 {
        monitor.scale
    } else {
        1.0
    };
    let work_left = monitor.work_position.x;
    let work_top = monitor.work_position.y;
    let work_right = work_left + monitor.work_size.width as i32;
    let work_bottom = work_top + monitor.work_size.height as i32;

    let fixed_bottom = monitor.position.y + monitor.size.height as i32
        - (COMPANION_MARGIN_BOTTOM * scale).round() as i32;
    let anchor_bottom = fixed_bottom.min(work_bottom);
    let min_top = work_top + (COMPANION_MARGIN_TOP * scale).round() as i32;
    let available_phys = (anchor_bottom - min_top).max(0);
    let available_logical = (available_phys as f64 / scale).floor();
    let max_height = COMPANION_MAX_HEIGHT
        .min(available_logical)
        .max(COMPANION_PILL_HEIGHT);

    let sanitized_height = if desired_height.is_finite() && desired_height > 0.0 {
        desired_height
    } else {
        COMPANION_PILL_HEIGHT
    };
    let height = sanitized_height.clamp(COMPANION_PILL_HEIGHT, max_height);

    let base = bottom_right_position(
        &monitor.position,
        &monitor.size,
        scale,
        COMPANION_WIDTH,
        height,
        POPUP_MARGIN_RIGHT,
        COMPANION_MARGIN_BOTTOM,
    );
    let height_phys = (height * scale).round() as i32;

    // 右端にタスクバーがある場合は作業領域右端から 16px 内側へ収め、左端もはみ出さないようにする。
    let max_x = work_right - ((COMPANION_WIDTH + POPUP_MARGIN_RIGHT) * scale).round() as i32;
    let x = base.x.min(max_x).max(work_left);

    // 上端が作業領域からはみ出さないことを優先する。
    let raw_y = if anchor_bottom < fixed_bottom {
        anchor_bottom - height_phys
    } else {
        base.y
    };
    let y = raw_y.max(work_top);

    WindowLayout {
        position: PhysicalPosition::new(x, y),
        width: COMPANION_WIDTH,
        height,
        max_height,
    }
}

/// `LiveCompanion` の状態変化がウィンドウに伝わる際の発生理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncCause {
    Start,
    Resume,
    Pause,
    Stop,
    Disabled,
    MissingApiKey,
    AuthError,
    Limit,
    Update,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum InternalMode {
    #[default]
    Closed,
    Hidden,
    Pill,
    Expanded,
}

impl InternalMode {
    fn has_window(self) -> bool {
        matches!(self, Self::Pill | Self::Expanded)
    }

    fn display_mode(self) -> Option<CompanionWindowDisplayMode> {
        match self {
            Self::Pill => Some(CompanionWindowDisplayMode::Pill),
            Self::Expanded => Some(CompanionWindowDisplayMode::Expanded),
            Self::Closed | Self::Hidden => None,
        }
    }

    fn log_kind(self) -> CompanionWindowStateKind {
        match self {
            Self::Pill => CompanionWindowStateKind::Pill,
            Self::Expanded => CompanionWindowStateKind::Expanded,
            Self::Hidden => CompanionWindowStateKind::Hidden,
            Self::Closed => CompanionWindowStateKind::Closed,
        }
    }
}

#[derive(Debug, Clone)]
struct TrackedNotFound {
    segment_id: i64,
    target: String,
    shown_at: Moment,
}

#[derive(Debug, Clone)]
struct StateTransitionLog {
    state: CompanionWindowStateKind,
    trigger: CompanionWindowTrigger,
    found_count: usize,
}

enum WindowAction {
    None,
    Open {
        payload: CompanionWindowPayload,
        height: f64,
        generation: u64,
    },
    Emit(CompanionWindowPayload),
    EmitAndResize {
        payload: CompanionWindowPayload,
        height: f64,
    },
    Close,
}

/// 録音セッション中の相棒ウィンドウの状態（`BackgroundState` に保持する）。
pub(crate) struct CompanionWindowState {
    mode: InternalMode,
    session_note_id: Option<String>,
    last_revision: u64,
    auto_expand_suppressed: bool,
    hidden_for_session: bool,
    has_unread_new: bool,
    limit_reached: bool,
    fresh_segment_id: Option<i64>,
    found_order: Vec<i64>,
    seen_not_found_ids: BTreeSet<i64>,
    not_found_banners: Vec<TrackedNotFound>,
    searching: Option<String>,
    found: Vec<CompanionResult>,
    current_height: f64,
    generation: u64,
    opening: bool,
    closing: bool,
}

impl Default for CompanionWindowState {
    fn default() -> Self {
        Self {
            mode: InternalMode::Closed,
            session_note_id: None,
            last_revision: 0,
            auto_expand_suppressed: false,
            hidden_for_session: false,
            has_unread_new: false,
            limit_reached: false,
            fresh_segment_id: None,
            found_order: Vec::new(),
            seen_not_found_ids: BTreeSet::new(),
            not_found_banners: Vec::new(),
            searching: None,
            found: Vec::new(),
            current_height: COMPANION_PILL_HEIGHT,
            generation: 0,
            opening: false,
            closing: false,
        }
    }
}

impl CompanionWindowState {
    fn reset_session(&mut self) {
        self.session_note_id = None;
        self.auto_expand_suppressed = false;
        self.hidden_for_session = false;
        self.has_unread_new = false;
        self.limit_reached = false;
        self.fresh_segment_id = None;
        self.found_order.clear();
        self.seen_not_found_ids.clear();
        self.not_found_banners.clear();
        self.searching = None;
        self.found.clear();
        self.current_height = COMPANION_PILL_HEIGHT;
    }

    fn payload(&self, now: Moment) -> Option<CompanionWindowPayload> {
        let mode = self.mode.display_mode()?;
        let note_id = self.session_note_id.clone()?;
        let not_found = self
            .not_found_banners
            .iter()
            .rev()
            .filter_map(|item| {
                let elapsed = now.since(item.shown_at);
                let remaining = NOT_FOUND_DISPLAY_MS.saturating_sub(elapsed);
                (remaining > 0).then(|| CompanionNotFoundItem {
                    segment_id: item.segment_id,
                    target: item.target.clone(),
                    remaining_ms: (remaining as u64).min(NOT_FOUND_DISPLAY_MS as u64),
                })
            })
            .collect();
        Some(CompanionWindowPayload {
            note_id,
            revision: self.last_revision,
            mode,
            has_unread_new: self.has_unread_new,
            limit_reached: self.limit_reached,
            fresh_segment_id: self.fresh_segment_id,
            searching: self.searching.clone(),
            not_found,
            found: self.found.clone(),
        })
    }

    fn close_on_inactive(
        &mut self,
        cause: SyncCause,
        status: Option<Listening>,
        window_exists: bool,
    ) -> (WindowAction, Option<StateTransitionLog>) {
        let trigger = close_trigger(cause, status);
        let had_window = self.mode.has_window() || window_exists;
        let was_closed = self.mode == InternalMode::Closed;
        let found_count = self.found.len();
        self.mode = InternalMode::Closed;
        self.generation = self.generation.wrapping_add(1);
        if cause == SyncCause::Stop {
            self.reset_session();
        }
        let log = (!was_closed).then_some(StateTransitionLog {
            state: CompanionWindowStateKind::Closed,
            trigger,
            found_count,
        });
        let action = if had_window {
            self.closing = window_exists;
            WindowAction::Close
        } else {
            WindowAction::None
        };
        (action, log)
    }

    fn apply_snapshot(
        &mut self,
        snapshot: LiveSnapshot,
        cause: SyncCause,
        now: Moment,
        window_exists: bool,
    ) -> (WindowAction, Option<StateTransitionLog>) {
        if snapshot.revision < self.last_revision {
            return (WindowAction::None, None);
        }
        self.last_revision = snapshot.revision;

        let is_limit = snapshot.status == Some(Listening::Limit);
        let is_active = snapshot.status == Some(Listening::Listening)
            || (is_limit && self.mode != InternalMode::Closed);
        if !is_active {
            return self.close_on_inactive(cause, snapshot.status, window_exists);
        }

        // 新しい録音（別のノートまたは停止後の再開）では畳む・閉じる状態を初期化する。
        if self.session_note_id.as_deref() != Some(snapshot.note_id.as_str()) {
            self.reset_session();
            self.session_note_id = Some(snapshot.note_id.clone());
        }

        let mut searching: Option<(i64, String)> = None;
        let mut found: Vec<CompanionResult> = Vec::new();
        let mut new_found_ids: Vec<i64> = Vec::new();
        let mut new_not_found: Vec<TrackedNotFound> = Vec::new();

        for entry in snapshot.badges {
            match entry.badge {
                Badge::Searching { target } => {
                    if searching
                        .as_ref()
                        .is_none_or(|(seg_id, _)| entry.segment_id >= *seg_id)
                    {
                        searching = Some((entry.segment_id, target));
                    }
                }
                Badge::NotFound { target } => {
                    if self.seen_not_found_ids.insert(entry.segment_id) {
                        new_not_found.push(TrackedNotFound {
                            segment_id: entry.segment_id,
                            target,
                            shown_at: now,
                        });
                    }
                }
                Badge::Found { result } => {
                    if !self.found_order.contains(&entry.segment_id) {
                        new_found_ids.push(entry.segment_id);
                    }
                    found.push(result);
                }
            }
        }
        new_found_ids.sort_unstable();
        new_found_ids.dedup();
        let newest_new_found_id = new_found_ids.last().copied();
        self.found_order.extend(new_found_ids);
        found.sort_by(|a, b| {
            let pos_a = self.found_order.iter().position(|&id| id == a.segment_id);
            let pos_b = self.found_order.iter().position(|&id| id == b.segment_id);
            pos_b
                .cmp(&pos_a)
                .then_with(|| b.segment_id.cmp(&a.segment_id))
        });
        new_not_found.sort_by_key(|item| item.segment_id);
        self.not_found_banners.extend(new_not_found);
        self.not_found_banners
            .retain(|item| now.since(item.shown_at) < NOT_FOUND_DISPLAY_MS);
        self.searching = searching.map(|(_, target)| target);
        self.found = found;
        self.limit_reached = is_limit;

        // 回数上限に達したあとは、実行中の検索が終わった時点で見つかった資料が 0 件のときだけ閉じる。
        if is_limit && self.searching.is_none() && self.found.is_empty() {
            return self.close_on_inactive(SyncCause::Limit, snapshot.status, window_exists);
        }

        let prev_mode = self.mode;
        let mut log: Option<StateTransitionLog> = None;

        if let Some(new_id) = newest_new_found_id {
            self.fresh_segment_id = Some(new_id);
            self.hidden_for_session = false;
            if !self.auto_expand_suppressed {
                self.mode = InternalMode::Expanded;
                self.has_unread_new = false;
                if prev_mode != InternalMode::Expanded {
                    log = Some(StateTransitionLog {
                        state: CompanionWindowStateKind::Expanded,
                        trigger: CompanionWindowTrigger::Found,
                        found_count: self.found.len(),
                    });
                }
            } else if self.mode == InternalMode::Expanded {
                self.has_unread_new = false;
            } else {
                self.mode = InternalMode::Pill;
                self.has_unread_new = true;
                self.current_height = COMPANION_PILL_HEIGHT;
                log = Some(StateTransitionLog {
                    state: CompanionWindowStateKind::Pill,
                    trigger: CompanionWindowTrigger::Found,
                    found_count: self.found.len(),
                });
            }
        } else if self.mode == InternalMode::Closed {
            if self.hidden_for_session {
                self.mode = InternalMode::Hidden;
            } else {
                let next_mode = if !self.auto_expand_suppressed && !self.found.is_empty() {
                    InternalMode::Expanded
                } else {
                    self.current_height = COMPANION_PILL_HEIGHT;
                    InternalMode::Pill
                };
                self.mode = next_mode;
                let trigger = match cause {
                    SyncCause::Start => CompanionWindowTrigger::RecordingStarted,
                    _ => CompanionWindowTrigger::CompanionResumed,
                };
                log = Some(StateTransitionLog {
                    state: next_mode.log_kind(),
                    trigger,
                    found_count: self.found.len(),
                });
            }
        }

        let action = self.resolve_open_or_emit(now, window_exists);
        (action, log)
    }

    fn resolve_open_or_emit(&mut self, now: Moment, window_exists: bool) -> WindowAction {
        if !self.mode.has_window() {
            return WindowAction::None;
        }
        let Some(payload) = self.payload(now) else {
            return WindowAction::None;
        };
        if window_exists {
            if self.closing {
                return WindowAction::None;
            }
            return WindowAction::Emit(payload);
        }
        // OS 側のウィンドウがすでに無ければ、前回の終了待ちフラグを片付けて新しく作る。
        self.closing = false;
        if self.opening {
            return WindowAction::None;
        }
        self.opening = true;
        self.generation = self.generation.wrapping_add(1);
        let initial_height = match self.mode {
            InternalMode::Pill => COMPANION_PILL_HEIGHT,
            InternalMode::Expanded => self.current_height.max(COMPANION_PILL_HEIGHT),
            InternalMode::Closed | InternalMode::Hidden => COMPANION_PILL_HEIGHT,
        };
        WindowAction::Open {
            payload,
            height: initial_height,
            generation: self.generation,
        }
    }

    fn user_expand(
        &mut self,
        now: Moment,
    ) -> (Option<CompanionWindowPayload>, Option<StateTransitionLog>) {
        if !self.mode.has_window() {
            return (None, None);
        }
        let prev = self.mode;
        self.mode = InternalMode::Expanded;
        self.has_unread_new = false;
        let log = (prev != InternalMode::Expanded).then_some(StateTransitionLog {
            state: CompanionWindowStateKind::Expanded,
            trigger: CompanionWindowTrigger::UserExpand,
            found_count: self.found.len(),
        });
        (self.payload(now), log)
    }

    fn user_collapse(
        &mut self,
        now: Moment,
    ) -> (
        WindowAction,
        Option<CompanionWindowPayload>,
        Option<StateTransitionLog>,
    ) {
        if !self.mode.has_window() {
            return (WindowAction::None, None, None);
        }
        let prev = self.mode;
        self.mode = InternalMode::Pill;
        self.auto_expand_suppressed = true;
        self.has_unread_new = false;
        self.current_height = COMPANION_PILL_HEIGHT;
        let log = (prev != InternalMode::Pill).then_some(StateTransitionLog {
            state: CompanionWindowStateKind::Pill,
            trigger: CompanionWindowTrigger::UserCollapse,
            found_count: self.found.len(),
        });
        let payload = self.payload(now);
        let action = match payload.clone() {
            Some(p) => WindowAction::EmitAndResize {
                payload: p,
                height: COMPANION_PILL_HEIGHT,
            },
            None => WindowAction::None,
        };
        (action, payload, log)
    }

    fn user_close(&mut self, window_exists: bool) -> (WindowAction, Option<StateTransitionLog>) {
        let was_visible = self.mode.has_window();
        if self.mode == InternalMode::Closed {
            return (WindowAction::None, None);
        }
        self.mode = InternalMode::Hidden;
        self.auto_expand_suppressed = true;
        self.hidden_for_session = true;
        self.has_unread_new = false;
        self.current_height = COMPANION_PILL_HEIGHT;
        self.generation = self.generation.wrapping_add(1);
        let log = was_visible.then_some(StateTransitionLog {
            state: CompanionWindowStateKind::Hidden,
            trigger: CompanionWindowTrigger::UserClose,
            found_count: self.found.len(),
        });
        let action = if window_exists {
            self.closing = true;
            WindowAction::Close
        } else {
            WindowAction::None
        };
        (action, log)
    }

    fn close_for_quit(
        &mut self,
        window_exists: bool,
    ) -> (WindowAction, Option<StateTransitionLog>) {
        let was_closed = self.mode == InternalMode::Closed;
        let found_count = self.found.len();
        self.mode = InternalMode::Closed;
        self.generation = self.generation.wrapping_add(1);
        self.reset_session();
        let log = (!was_closed).then_some(StateTransitionLog {
            state: CompanionWindowStateKind::Closed,
            trigger: CompanionWindowTrigger::AppQuit,
            found_count,
        });
        let action = if window_exists {
            self.closing = true;
            WindowAction::Close
        } else {
            WindowAction::None
        };
        (action, log)
    }

    fn on_external_closed(&mut self, still_closing: bool) -> (bool, Option<StateTransitionLog>) {
        self.closing = still_closing;
        if self.mode.has_window() && !self.opening {
            self.mode = InternalMode::Hidden;
            self.auto_expand_suppressed = true;
            self.hidden_for_session = true;
            self.has_unread_new = false;
            self.current_height = COMPANION_PILL_HEIGHT;
            self.generation = self.generation.wrapping_add(1);
            return (
                false,
                Some(StateTransitionLog {
                    state: CompanionWindowStateKind::Hidden,
                    trigger: CompanionWindowTrigger::WindowClosed,
                    found_count: self.found.len(),
                }),
            );
        }
        (false, None)
    }

    /// 閉じ待ち（`closing == true`）中に再表示が必要になったあと、旧ウィンドウが破棄されたか。
    fn on_window_destroyed(&mut self) -> (bool, Option<StateTransitionLog>) {
        let was_closing = self.closing;
        self.closing = false;
        if was_closing {
            // 閉じる指示のあと破棄が完了した。すでに次の表示要求が入っていれば作り直す。
            return (self.mode.has_window() && !self.opening, None);
        }
        self.on_external_closed(false)
    }

    fn target_height_for_resize(&mut self, requested: f64) -> Option<(f64, f64)> {
        if !self.mode.has_window() {
            return None;
        }
        let previous = self.current_height;
        let next = match self.mode {
            InternalMode::Pill => COMPANION_PILL_HEIGHT,
            InternalMode::Expanded => {
                if requested.is_finite() && requested > 0.0 {
                    requested.clamp(COMPANION_PILL_HEIGHT, COMPANION_MAX_HEIGHT)
                } else {
                    COMPANION_PILL_HEIGHT
                }
            }
            InternalMode::Closed | InternalMode::Hidden => return None,
        };
        self.current_height = next;
        Some((previous, next))
    }
}

fn close_trigger(cause: SyncCause, status: Option<Listening>) -> CompanionWindowTrigger {
    match cause {
        SyncCause::Stop => CompanionWindowTrigger::RecordingStopped,
        SyncCause::Pause => CompanionWindowTrigger::Paused,
        SyncCause::Disabled => CompanionWindowTrigger::Disabled,
        SyncCause::MissingApiKey => CompanionWindowTrigger::MissingApiKey,
        SyncCause::AuthError => CompanionWindowTrigger::AuthError,
        SyncCause::Limit => CompanionWindowTrigger::Limit,
        SyncCause::Start | SyncCause::Resume | SyncCause::Update => match status {
            Some(Listening::ApiKey) => CompanionWindowTrigger::MissingApiKey,
            Some(Listening::Limit) => CompanionWindowTrigger::Limit,
            None | Some(Listening::Listening) => CompanionWindowTrigger::RecordingStopped,
        },
    }
}

fn record_transition(app: &AppHandle, log: Option<StateTransitionLog>) {
    if let Some(entry) = log {
        crate::debug::record(
            app,
            LogEvent::CompanionWindowState {
                state: entry.state,
                trigger: entry.trigger,
                found_count: entry.found_count,
            },
        );
    }
}

fn classify_window_error(err: &tauri::Error) -> (CompanionWindowFailureKind, Option<i32>) {
    match err {
        tauri::Error::WebviewLabelAlreadyExists(_) | tauri::Error::WindowLabelAlreadyExists(_) => {
            (CompanionWindowFailureKind::AlreadyExists, None)
        }
        tauri::Error::Io(io_err) => (CompanionWindowFailureKind::Io, io_err.raw_os_error()),
        tauri::Error::Runtime(_) => (CompanionWindowFailureKind::Runtime, None),
        _ => (CompanionWindowFailureKind::Other, None),
    }
}

/// `LiveCompanion` の最新スナップショットに合わせて相棒のウィンドウを開閉・更新する。
/// ロックの競合を避けるため、`LiveCompanion` と `RecorderState` のロックを外してから呼ぶ。
pub(crate) fn sync_snapshot(app: &AppHandle, snapshot: LiveSnapshot, cause: SyncCause) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    let window_exists = app.get_webview_window(COMPANION_LABEL).is_some();
    let (action, log) = {
        let mut state = background.companion_window.lock().unwrap();
        state.apply_snapshot(snapshot, cause, Moment::now(), window_exists)
    };
    record_transition(app, log);
    execute_action(app, action);
}

/// アプリの終了時に相棒のウィンドウを閉じる。
pub(crate) fn close_on_quit(app: &AppHandle) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    let window_exists = app.get_webview_window(COMPANION_LABEL).is_some();
    let (action, log) = {
        let mut state = background.companion_window.lock().unwrap();
        state.close_for_quit(window_exists)
    };
    record_transition(app, log);
    execute_action(app, action);
}

/// OS 側で相棒のウィンドウが閉じられた（`CloseRequested`）ときに状態を合わせる。
pub(crate) fn on_window_close_requested(app: &AppHandle) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    let (_, log) = {
        let mut state = background.companion_window.lock().unwrap();
        if state.closing || !state.mode.has_window() {
            return;
        }
        state.on_external_closed(true)
    };
    record_transition(app, log);
}

/// 相棒のウィンドウの破棄（`Destroyed`）が完了したときに状態を合わせ、必要なら再作成する。
pub(crate) fn on_window_destroyed(app: &AppHandle) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    let (reopen, log) = {
        let mut state = background.companion_window.lock().unwrap();
        state.on_window_destroyed()
    };
    record_transition(app, log);
    if reopen {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            reopen_if_needed(&handle);
        });
    }
}

fn reopen_if_needed(app: &AppHandle) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    if background.is_exit_waiting() || background.is_quitting() {
        return;
    }
    let window_exists = app.get_webview_window(COMPANION_LABEL).is_some();
    let action = {
        let mut state = background.companion_window.lock().unwrap();
        state.resolve_open_or_emit(Moment::now(), window_exists)
    };
    execute_action(app, action);
}

fn execute_action(app: &AppHandle, action: WindowAction) {
    match action {
        WindowAction::None => {}
        WindowAction::Emit(payload) => {
            let _ = app.emit_to(COMPANION_LABEL, EVENT_COMPANION_WINDOW, payload);
        }
        WindowAction::EmitAndResize { payload, height } => {
            resize_existing_window(app, None, height);
            let _ = app.emit_to(COMPANION_LABEL, EVENT_COMPANION_WINDOW, payload);
        }
        WindowAction::Close => {
            if let Some(window) = app.get_webview_window(COMPANION_LABEL) {
                let _ = window.close();
            }
        }
        WindowAction::Open {
            payload,
            height,
            generation,
        } => {
            open_companion_window(app, payload, height, generation);
        }
    }
}

fn open_companion_window(
    app: &AppHandle,
    initial_payload: CompanionWindowPayload,
    height: f64,
    generation: u64,
) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    // メインスレッドが終了処理を待つ間や終了処理中は新しいウィンドウを作らない。
    if background.is_exit_waiting() || background.is_quitting() {
        let mut state = background.companion_window.lock().unwrap();
        state.opening = false;
        return;
    }

    let monitor = primary_monitor_geometry(app);
    let layout = monitor.as_ref().map(|m| companion_window_layout(m, height));
    let (x, y, win_width, win_height) = match (&monitor, layout) {
        (Some(m), Some(layout)) => {
            let logical = layout.position.to_logical::<f64>(m.scale);
            (logical.x, logical.y, layout.width, layout.height)
        }
        _ => (
            80.0,
            80.0,
            COMPANION_WIDTH,
            height.max(COMPANION_PILL_HEIGHT),
        ),
    };

    #[allow(unused_mut)]
    let mut builder = WebviewWindowBuilder::new(
        app,
        COMPANION_LABEL,
        WebviewUrl::App("index.html#/companion".into()),
    )
    .title("Kiroscribe 会議の相棒")
    .inner_size(win_width, win_height)
    .position(x, y)
    .resizable(false)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .focused(false)
    .content_protected(true);
    #[cfg(feature = "e2e")]
    if let Some(args) = crate::e2e::browser_args() {
        builder = builder.additional_browser_args(&args);
    }

    match builder.build() {
        Ok(window) => {
            if let Some(layout) = layout {
                set_visible_position(&window, layout.position, true);
            }
            record_content_protection(app, &window);

            // build() の間に停止や閉じるが起きていれば、残さずにすぐ閉じる。
            let (keep_open, latest_payload) = {
                let mut state = background.companion_window.lock().unwrap();
                state.opening = false;
                let keep = state.generation == generation
                    && state.mode.has_window()
                    && !background.is_quitting()
                    && !background.is_exit_waiting();
                if !keep {
                    state.closing = true;
                }
                let latest = keep.then(|| state.payload(Moment::now())).flatten();
                (keep, latest)
            };
            if !keep_open {
                let _ = window.close();
                return;
            }
            let payload = latest_payload.unwrap_or(initial_payload);
            let _ = app.emit_to(COMPANION_LABEL, EVENT_COMPANION_WINDOW, payload);
        }
        Err(err) => {
            {
                let mut state = background.companion_window.lock().unwrap();
                state.opening = false;
            }
            let (kind, os_error) = classify_window_error(&err);
            crate::debug::record(app, LogEvent::CompanionWindowFailed { kind, os_error });
            eprintln!("相棒のウィンドウを表示できませんでした: {err}");
        }
    }
}

fn record_content_protection(
    app: &AppHandle,
    window: &tauri::WebviewWindow<crate::runtime::Runtime>,
) {
    #[cfg(all(windows, not(test)))]
    let (status, os_error) = match window.hwnd() {
        Ok(hwnd) => kiroscribe_core::windows_session::verify_capture_exclusion(hwnd.0 as isize),
        Err(_) => (ContentProtectionStatus::Failed, None),
    };
    #[cfg(not(all(windows, not(test))))]
    let (status, os_error) = {
        let _ = window;
        (ContentProtectionStatus::Unsupported, None)
    };
    crate::debug::record(
        app,
        LogEvent::CompanionWindowProtection { status, os_error },
    );
}

fn resize_existing_window(app: &AppHandle, previous_height: Option<f64>, target_height: f64) {
    let Some(window) = app.get_webview_window(COMPANION_LABEL) else {
        return;
    };
    let Some(monitor) = primary_monitor_geometry(app) else {
        let _ = window.set_size(LogicalSize::new(
            COMPANION_WIDTH,
            target_height.clamp(COMPANION_PILL_HEIGHT, COMPANION_MAX_HEIGHT),
        ));
        return;
    };
    let layout = companion_window_layout(&monitor, target_height);
    let size = LogicalSize::new(layout.width, layout.height);
    let growing = previous_height.is_some_and(|prev| layout.height > prev);
    // 広げるときは上に動かしてから高さ変更、縮めるときは高さ変更してから下に動かし、
    // 途中のフレームでも会議のポップアップに重ならないようにする。
    if growing {
        set_visible_position(&window, layout.position, false);
        let _ = window.set_size(size);
        set_visible_position(&window, layout.position, false);
    } else {
        let _ = window.set_size(size);
        set_visible_position(&window, layout.position, false);
    }
}

#[tauri::command]
pub fn get_companion_window_state(
    background: tauri::State<'_, BackgroundState>,
) -> CmdResult<Option<CompanionWindowPayload>> {
    let state = background.companion_window.lock().unwrap();
    Ok(state.payload(Moment::now()))
}

#[tauri::command]
pub fn expand_companion_window(
    app: AppHandle,
    background: tauri::State<'_, BackgroundState>,
) -> CmdResult<Option<CompanionWindowPayload>> {
    let (payload, log) = {
        let mut state = background.companion_window.lock().unwrap();
        state.user_expand(Moment::now())
    };
    record_transition(&app, log);
    if let Some(ref payload) = payload {
        let _ = app.emit_to(COMPANION_LABEL, EVENT_COMPANION_WINDOW, payload.clone());
    }
    Ok(payload)
}

#[tauri::command]
pub fn collapse_companion_window(
    app: AppHandle,
    background: tauri::State<'_, BackgroundState>,
) -> CmdResult<Option<CompanionWindowPayload>> {
    let (action, payload, log) = {
        let mut state = background.companion_window.lock().unwrap();
        state.user_collapse(Moment::now())
    };
    record_transition(&app, log);
    execute_action(&app, action);
    Ok(payload)
}

#[tauri::command]
pub fn close_companion_window(
    app: AppHandle,
    background: tauri::State<'_, BackgroundState>,
) -> CmdResult<()> {
    let window_exists = app.get_webview_window(COMPANION_LABEL).is_some();
    let (action, log) = {
        let mut state = background.companion_window.lock().unwrap();
        state.user_close(window_exists)
    };
    record_transition(&app, log);
    execute_action(&app, action);
    Ok(())
}

#[tauri::command]
pub fn resize_companion_window(
    app: AppHandle,
    background: tauri::State<'_, BackgroundState>,
    height: f64,
) -> CmdResult<()> {
    let resized = {
        let mut state = background.companion_window.lock().unwrap();
        state.target_height_for_resize(height)
    };
    if let Some((prev, next)) = resized {
        resize_existing_window(&app, Some(prev), next);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::background::popup_position;
    use kiroscribe_core::companion::SourceKind;
    use tauri::PhysicalSize;

    fn sample_monitor(
        pos: (i32, i32),
        size: (u32, u32),
        work_pos: (i32, i32),
        work_size: (u32, u32),
        scale: f64,
    ) -> MonitorGeometry {
        MonitorGeometry {
            position: PhysicalPosition::new(pos.0, pos.1),
            size: PhysicalSize::new(size.0, size.1),
            work_position: PhysicalPosition::new(work_pos.0, work_pos.1),
            work_size: PhysicalSize::new(work_size.0, work_size.1),
            scale,
        }
    }

    fn sample_result(segment_id: i64, title: &str) -> CompanionResult {
        let db = kiroscribe_core::Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        let mut segment = db
            .add_segment(
                &note.id,
                kiroscribe_core::transcript::Speaker::Them,
                0,
                1_000,
                "経費精算の手順を教えてください",
            )
            .unwrap();
        // 任意の segment_id でテストするため、同じ DB に件数分追加するか保存済みの id を使う
        while segment.id < segment_id {
            segment = db
                .add_segment(
                    &note.id,
                    kiroscribe_core::transcript::Speaker::Them,
                    0,
                    1_000,
                    "経費精算の手順を教えてください",
                )
                .unwrap();
        }
        let location = format!("D:\\共有資料\\経理\\{title}");
        let found = kiroscribe_core::companion::Found {
            candidate: kiroscribe_core::companion::Candidate {
                kind: SourceKind::Folder,
                title: title.to_string(),
                location: location.clone(),
                send_location: format!("共有資料\\経理\\{title}"),
                excerpt: Some("申請は月末の 5 営業日前までに行います。".to_string()),
                sent_excerpt: None,
                part: None,
                no_content: false,
                path: Some(location),
                note_id: None,
            },
            passage: Some("申請は月末の 5 営業日前までに行います。".to_string()),
            clues: vec!["申請".to_string()],
        };
        db.save_companion_result(&segment, found).unwrap()
    }

    fn snapshot_of(
        note_id: &str,
        revision: u64,
        status: Option<Listening>,
        badges: Vec<(i64, Badge)>,
    ) -> LiveSnapshot {
        LiveSnapshot::for_test(note_id, revision, status, badges)
    }

    /// 相棒のウィンドウの位置は会議のポップアップの真上（下端 202px）に固定され、
    /// ポップアップと重ならず、拡大率・複数画面・作業領域の上端を考慮して収まる。
    // [CMP-047][CMP-084][CMP-085]
    #[test]
    fn companion_window_layout_stacks_above_popup_and_clamps_to_work_area() {
        // 100% 1920x1080、下部タスクバー 48px
        let m100 = sample_monitor((0, 0), (1920, 1080), (0, 0), (1920, 1032), 1.0);
        let popup = popup_position(&m100.position, &m100.size, m100.scale);
        let pill = companion_window_layout(&m100, COMPANION_PILL_HEIGHT);
        assert_eq!(pill.width, 380.0);
        assert_eq!(pill.height, 40.0);
        // 会議のポップアップと同じ右端揃えで、下端はポップアップ上端から 10px 上
        assert_eq!(pill.position.x, popup.x);
        assert_eq!(pill.position.y + 40, popup.y - 10);
        assert_eq!(1080 - (pill.position.y + 40), 202);

        // 広げたときも下端は 202px のまま上方向に伸び、上限 560px を超えない
        let tall = companion_window_layout(&m100, 900.0);
        assert_eq!(tall.height, 560.0);
        assert_eq!(tall.position.x, popup.x);
        assert_eq!(tall.position.y + 560, popup.y - 10);

        // 150% 拡大（1920x1080 物理、下部タスクバー 72px 物理）
        let m150 = sample_monitor((0, 0), (1920, 1080), (0, 0), (1920, 1008), 1.5);
        let popup150 = popup_position(&m150.position, &m150.size, m150.scale);
        let expanded150 = companion_window_layout(&m150, 600.0);
        // 論理高さ 720 - 下端 202 - 上余白 16 = 502px が上限
        assert_eq!(expanded150.max_height, 502.0);
        assert_eq!(expanded150.height, 502.0);
        assert_eq!(expanded150.position.x, popup150.x);
        assert_eq!(expanded150.position.y, 24);
        assert_eq!(
            expanded150.position.y + (expanded150.height * 1.5).round() as i32,
            popup150.y - 15
        );

        // 125% 拡大
        let m125 = sample_monitor((0, 0), (1920, 1080), (0, 0), (1920, 1020), 1.25);
        let popup125 = popup_position(&m125.position, &m125.size, m125.scale);
        let pill125 = companion_window_layout(&m125, 40.0);
        assert_eq!(pill125.position.x, popup125.x);
        assert!(pill125.position.y + 50 < popup125.y);

        // 複数画面で主モニターの原点が負座標のとき
        let multi = sample_monitor(
            (-1920, -200),
            (1920, 1080),
            (-1920, -200),
            (1920, 1032),
            1.0,
        );
        let popup_multi = popup_position(&multi.position, &multi.size, multi.scale);
        let pill_multi = companion_window_layout(&multi, 40.0);
        assert_eq!(pill_multi.position.x, popup_multi.x);
        assert_eq!(pill_multi.position.y + 40, popup_multi.y - 10);

        // 上部タスクバー（48px）かつ高さの低い画面で作業領域上端からはみ出さない
        let top_bar = sample_monitor((0, 0), (1280, 600), (0, 48), (1280, 552), 1.0);
        let clamped = companion_window_layout(&top_bar, 500.0);
        assert_eq!(clamped.max_height, 334.0);
        assert_eq!(clamped.height, 334.0);
        assert_eq!(clamped.position.y, 64);
        assert!(clamped.position.y >= top_bar.work_position.y);

        // 極小画面でも作業領域の上端より上に出ない
        let tiny = sample_monitor((0, 0), (800, 220), (0, 0), (800, 220), 1.0);
        let tiny_layout = companion_window_layout(&tiny, 40.0);
        assert_eq!(tiny_layout.position.y, 0);
        assert_eq!(tiny_layout.height, 40.0);

        // 右側タスクバー（60px）のときは作業領域の右端から 16px 内側に収める
        let right_bar = sample_monitor((0, 0), (1920, 1080), (0, 0), (1860, 1080), 1.0);
        let right_layout = companion_window_layout(&right_bar, 40.0);
        assert_eq!(right_layout.position.x, 1860 - 380 - 16);
    }

    /// 作業領域の下端が、主モニターの下端から 202px の位置より上なら、作業領域の下端にそろえる。
    // [CMP-084]
    #[test]
    fn companion_window_layout_uses_the_work_area_bottom_when_it_is_higher() {
        let monitor = sample_monitor((0, 0), (1920, 1080), (0, 0), (1920, 780), 1.0);
        for height in [40, 300] {
            let layout = companion_window_layout(&monitor, f64::from(height));
            assert_eq!(layout.position.y + height, 780);
        }
    }

    /// 録音開始→検索→発見（自動展開）→畳む→新着（帯のまま）→閉じる→新着（帯で再表示）→停止→次の録音で初期化。
    // [CMP-046][CMP-097][CMP-052][LOG-075][IPC-010][CMP-098][CMP-100][CMP-088][CMP-049]
    #[test]
    fn companion_window_state_machine_transitions_and_resets_across_recordings() {
        let mut state = CompanionWindowState::default();

        // 1. 録音開始: 帯で開く
        let (action, log) = state.apply_snapshot(
            snapshot_of("note-1", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        assert!(matches!(action, WindowAction::Open { height, .. } if height == 40.0));
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Pill);
        assert_eq!(log.trigger, CompanionWindowTrigger::RecordingStarted);
        assert_eq!(log.found_count, 0);
        state.opening = false;

        // 2. 検索中: 帯のまま内容だけ更新
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                2,
                Some(Listening::Listening),
                vec![(
                    1,
                    Badge::Searching {
                        target: "経費精算の手順".into(),
                    },
                )],
            ),
            SyncCause::Update,
            Moment::simulated(2_000, 2_000),
            true,
        );
        assert!(log.is_none());
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
                assert_eq!(payload.searching.as_deref(), Some("経費精算の手順"));
            }
            _ => panic!("帯のまま更新されるはず"),
        }

        // 3. 1 件目が見つかる: 自動で広がる
        let r1 = sample_result(1, "経費精算マニュアル_2026.docx");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                3,
                Some(Listening::Listening),
                vec![(1, Badge::Found { result: r1.clone() })],
            ),
            SyncCause::Update,
            Moment::simulated(3_000, 3_000),
            true,
        );
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Expanded);
        assert_eq!(log.trigger, CompanionWindowTrigger::Found);
        assert_eq!(log.found_count, 1);
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Expanded);
                assert!(!payload.has_unread_new);
                assert_eq!(payload.fresh_segment_id, Some(1));
                assert_eq!(payload.found.len(), 1);
            }
            _ => panic!("展開の通知が送られるはず"),
        }

        // 4. 見つからなかった: 10 秒だけ not_found に残り、見つかった一覧は維持
        let (action, _) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                4,
                Some(Listening::Listening),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (
                        2,
                        Badge::NotFound {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(4_000, 4_000),
            true,
        );
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.found.len(), 1);
                assert_eq!(payload.not_found.len(), 1);
                assert_eq!(
                    serde_json::to_value(&payload.not_found).unwrap(),
                    serde_json::json!([{
                        "segmentId": 2,
                        "target": "出張の日当の規程",
                        "remainingMs": 10_000,
                    }])
                );
            }
            _ => panic!("見つからなかった通知が含まれるはず"),
        }
        // 10 秒後には消える
        assert!(state
            .payload(Moment::simulated(14_000, 14_000))
            .unwrap()
            .not_found
            .is_empty());

        // 5. 利用者が畳む: 帯へ戻る
        let (action, payload, log) = state.user_collapse(Moment::simulated(15_000, 15_000));
        assert!(matches!(action, WindowAction::EmitAndResize { height, .. } if height == 40.0));
        assert_eq!(payload.unwrap().mode, CompanionWindowDisplayMode::Pill);
        assert_eq!(log.unwrap().trigger, CompanionWindowTrigger::UserCollapse);

        // 6. 畳んだあとに 2 件目が見つかる: 自動では広げず新着の帯にする
        let r2 = sample_result(3, "交通費申請の手順.pdf");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                5,
                Some(Listening::Listening),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (3, Badge::Found { result: r2.clone() }),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(16_000, 16_000),
            true,
        );
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Pill);
        assert_eq!(log.trigger, CompanionWindowTrigger::Found);
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
                assert!(payload.has_unread_new);
                assert_eq!(payload.fresh_segment_id, Some(3));
                assert_eq!(payload.found.len(), 2);
                assert_eq!(payload.found[0].segment_id, 3);
            }
            _ => panic!("帯の新着通知になるはず"),
        }

        // 7. 利用者が閉じる: Hidden になりウィンドウを閉じる
        let (action, log) = state.user_close(true);
        assert!(matches!(action, WindowAction::Close));
        assert_eq!(
            log.as_ref().unwrap().state,
            CompanionWindowStateKind::Hidden
        );
        assert_eq!(log.unwrap().trigger, CompanionWindowTrigger::UserClose);
        state.closing = false;

        // 検索中と見つからなかっただけでは再表示しない
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                6,
                Some(Listening::Listening),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (3, Badge::Found { result: r2.clone() }),
                    (
                        4,
                        Badge::Searching {
                            target: "年末の締め".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(17_000, 17_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                7,
                Some(Listening::Listening),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (3, Badge::Found { result: r2.clone() }),
                    (
                        4,
                        Badge::NotFound {
                            target: "年末の締め".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(17_500, 17_500),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        // 8. 閉じたあとに 3 件目が見つかる: 自動展開せず新着の帯として再表示
        let r3 = sample_result(5, "年末締めのスケジュール.xlsx");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                8,
                Some(Listening::Listening),
                vec![
                    (1, Badge::Found { result: r1 }),
                    (3, Badge::Found { result: r2 }),
                    (5, Badge::Found { result: r3 }),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(18_000, 18_000),
            false,
        );
        assert_eq!(log.unwrap().state, CompanionWindowStateKind::Pill);
        match action {
            WindowAction::Open {
                payload, height, ..
            } => {
                assert_eq!(height, 40.0);
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
                assert!(payload.has_unread_new);
                assert_eq!(payload.fresh_segment_id, Some(5));
            }
            _ => panic!("新着の帯として再作成されるはず"),
        }
        state.opening = false;

        // 9. 録音を止める: ウィンドウを閉じ、畳む・閉じる状態を初期化する
        let (action, log) = state.apply_snapshot(
            snapshot_of("note-1", 9, None, vec![]),
            SyncCause::Stop,
            Moment::simulated(19_000, 19_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        assert_eq!(
            log.as_ref().unwrap().state,
            CompanionWindowStateKind::Closed
        );
        assert_eq!(
            log.unwrap().trigger,
            CompanionWindowTrigger::RecordingStopped
        );
        state.closing = false;

        // 10. 次の録音では初めの動き（自動展開）に戻る
        let (action, _) = state.apply_snapshot(
            snapshot_of("note-2", 10, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(20_000, 20_000),
            false,
        );
        assert!(matches!(action, WindowAction::Open { .. }));
        state.opening = false;

        let r_next = sample_result(10, "新資料.pdf");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-2",
                11,
                Some(Listening::Listening),
                vec![(10, Badge::Found { result: r_next })],
            ),
            SyncCause::Update,
            Moment::simulated(21_000, 21_000),
            true,
        );
        assert_eq!(log.unwrap().state, CompanionWindowStateKind::Expanded);
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Expanded);
            }
            _ => panic!("次の録音では自動で広がるはず"),
        }
    }

    /// 古い更新番号（revision）が届いても、新しい状態を上書きしない。
    // [CMP-046]
    #[test]
    fn stale_snapshot_revision_is_ignored() {
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-1", 10, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        state.opening = false;
        let (action, _) = state.apply_snapshot(
            snapshot_of("note-1", 11, None, vec![]),
            SyncCause::Stop,
            Moment::simulated(2_000, 2_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        state.closing = false;

        // 遅れて届いた revision 10 では再表示しない
        let (action, log) = state.apply_snapshot(
            snapshot_of("note-1", 10, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(3_000, 3_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());
    }

    /// 並行する 2 件の検索が逆順に終わっても、新しく見つかった資料が一覧の先頭になる。
    // [CMP-092][IPC-010]
    #[test]
    fn found_list_is_ordered_by_discovery_order_even_when_searches_finish_out_of_order() {
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-1", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        state.opening = false;

        // 発言 10 と発言 20 の検索が並行して動き、後の発言 20 が先に見つかる
        let r10 = sample_result(10, "前の発言の資料.docx");
        let r20 = sample_result(20, "後の発言の資料.pdf");
        let (action, _) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                2,
                Some(Listening::Listening),
                vec![
                    (
                        10,
                        Badge::Searching {
                            target: "前の検索".into(),
                        },
                    ),
                    (
                        20,
                        Badge::Found {
                            result: r20.clone(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(2_000, 2_000),
            true,
        );
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.fresh_segment_id, Some(20));
                assert_eq!(
                    payload
                        .found
                        .iter()
                        .map(|r| r.segment_id)
                        .collect::<Vec<_>>(),
                    vec![20]
                );
            }
            _ => panic!("展開の通知が送られるはず"),
        }

        // 続いて前の発言 10 の検索が終わると、新着の発言 10 が一覧の先頭になる
        let (action, _) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                3,
                Some(Listening::Listening),
                vec![
                    (
                        10,
                        Badge::Found {
                            result: r10.clone(),
                        },
                    ),
                    (
                        20,
                        Badge::Found {
                            result: r20.clone(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(3_000, 3_000),
            true,
        );
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.fresh_segment_id, Some(10));
                assert_eq!(
                    payload
                        .found
                        .iter()
                        .map(|r| r.segment_id)
                        .collect::<Vec<_>>(),
                    vec![10, 20]
                );
            }
            _ => panic!("新着の更新が送られるはず"),
        }

        // 一時停止→再開しても見つかった順を保つ
        let (action, _) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                4,
                None,
                vec![
                    (
                        10,
                        Badge::Found {
                            result: r10.clone(),
                        },
                    ),
                    (
                        20,
                        Badge::Found {
                            result: r20.clone(),
                        },
                    ),
                ],
            ),
            SyncCause::Pause,
            Moment::simulated(4_000, 4_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        state.closing = false;

        let (action, _) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                5,
                Some(Listening::Listening),
                vec![
                    (10, Badge::Found { result: r10 }),
                    (20, Badge::Found { result: r20 }),
                ],
            ),
            SyncCause::Resume,
            Moment::simulated(5_000, 5_000),
            false,
        );
        match action {
            WindowAction::Open { payload, .. } => {
                assert_eq!(
                    payload
                        .found
                        .iter()
                        .map(|r| r.segment_id)
                        .collect::<Vec<_>>(),
                    vec![10, 20]
                );
            }
            _ => panic!("再開で再作成されるはず"),
        }
    }

    /// 回数上限に達しても実行中の検索が終わるまでは閉じず、0 件なら limit で閉じ、1 件以上なら残す。
    // [CMP-060][CMP-083][LOG-075]
    #[test]
    fn limit_delays_close_until_searches_finish_and_keeps_window_when_found_exists() {
        // 1. 0 件のまま上限に達し、実行中の検索も NotFound で終わると limit で閉じる
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-1", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        state.opening = false;

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                2,
                Some(Listening::Limit),
                vec![(
                    1,
                    Badge::Searching {
                        target: "最後の検索".into(),
                    },
                )],
            ),
            SyncCause::Limit,
            Moment::simulated(2_000, 2_000),
            true,
        );
        assert!(log.is_none());
        match action {
            WindowAction::Emit(payload) => {
                assert!(payload.limit_reached);
                assert_eq!(payload.searching.as_deref(), Some("最後の検索"));
            }
            _ => panic!("検索中は閉じずに更新するはず"),
        }

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                3,
                Some(Listening::Limit),
                vec![(
                    1,
                    Badge::NotFound {
                        target: "最後の検索".into(),
                    },
                )],
            ),
            SyncCause::Update,
            Moment::simulated(3_000, 3_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Closed);
        assert_eq!(log.trigger, CompanionWindowTrigger::Limit);
        assert_eq!(log.found_count, 0);
        state.closing = false;

        // すでに閉じたあとに上限状態のスナップショットが届いても再び開かない
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                4,
                Some(Listening::Limit),
                vec![(
                    2,
                    Badge::Searching {
                        target: "100 回目の判定".into(),
                    },
                )],
            ),
            SyncCause::Update,
            Moment::simulated(4_000, 4_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        // 2. 上限に達した検索で見つかると展開して残し、帯へ畳んでも limit_reached を保つ
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-2", 10, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(10_000, 10_000),
            false,
        );
        state.opening = false;

        let _ = state.apply_snapshot(
            snapshot_of(
                "note-2",
                11,
                Some(Listening::Limit),
                vec![(
                    1,
                    Badge::Searching {
                        target: "40 回目の検索".into(),
                    },
                )],
            ),
            SyncCause::Limit,
            Moment::simulated(11_000, 11_000),
            true,
        );

        let r1 = sample_result(1, "上限到達回の資料.pdf");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-2",
                12,
                Some(Listening::Limit),
                vec![(1, Badge::Found { result: r1.clone() })],
            ),
            SyncCause::Update,
            Moment::simulated(12_000, 12_000),
            true,
        );
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Expanded);
        assert_eq!(log.trigger, CompanionWindowTrigger::Found);
        match action {
            WindowAction::Emit(payload) => {
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Expanded);
                assert!(payload.limit_reached);
                assert_eq!(payload.found.len(), 1);
                assert_eq!(payload.found[0].segment_id, 1);
            }
            _ => panic!("見つかった資料を表示して残すはず"),
        }

        // 帯へ畳んでも limit_reached が true のまま残る
        let (_, collapsed, _) = state.user_collapse(Moment::simulated(13_000, 13_000));
        let collapsed = collapsed.unwrap();
        assert_eq!(collapsed.mode, CompanionWindowDisplayMode::Pill);
        assert!(collapsed.limit_reached);

        // 一時停止で閉じたあと、再開しても回数上限のままなら再び開かない
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-2",
                13,
                None,
                vec![(1, Badge::Found { result: r1.clone() })],
            ),
            SyncCause::Pause,
            Moment::simulated(14_000, 14_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        assert_eq!(log.unwrap().trigger, CompanionWindowTrigger::Paused);
        state.closing = false;

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-2",
                14,
                Some(Listening::Limit),
                vec![(1, Badge::Found { result: r1 })],
            ),
            SyncCause::Resume,
            Moment::simulated(15_000, 15_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());
    }

    /// 回数上限のあとに閉じるボタンで閉じた場合、実行中の検索で見つからなかっただけでは出ず、
    /// 新着の資料が見つかると CMP-098 に従い新着の帯として再び開く。
    /// 設定のオフや API キーの削除で閉じたあとは、回数上限のままでは再び開かない。
    // [CMP-083][CMP-097][CMP-052][LOG-075][CMP-098]
    #[test]
    fn limit_after_user_close_reopens_as_pill_on_new_found_but_not_after_inactive_close() {
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-1", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        state.opening = false;

        let r1 = sample_result(1, "経費精算マニュアル_2026.docx");
        let _ = state.apply_snapshot(
            snapshot_of(
                "note-1",
                2,
                Some(Listening::Listening),
                vec![(1, Badge::Found { result: r1.clone() })],
            ),
            SyncCause::Update,
            Moment::simulated(2_000, 2_000),
            true,
        );

        // 実行中の検索を残したまま回数上限に達したあとに、利用者が閉じる操作を行う
        let _ = state.apply_snapshot(
            snapshot_of(
                "note-1",
                3,
                Some(Listening::Limit),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (
                        2,
                        Badge::Searching {
                            target: "交通費の上限".into(),
                        },
                    ),
                    (
                        3,
                        Badge::Searching {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Limit,
            Moment::simulated(3_000, 3_000),
            true,
        );
        let (action, log) = state.user_close(true);
        assert!(matches!(action, WindowAction::Close));
        assert_eq!(
            log.as_ref().unwrap().state,
            CompanionWindowStateKind::Hidden
        );
        assert_eq!(log.unwrap().trigger, CompanionWindowTrigger::UserClose);
        state.closing = false;

        // 実行中の検索の 1 件が見つからなかっただけではウィンドウを再表示しない
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                4,
                Some(Listening::Limit),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (
                        2,
                        Badge::Searching {
                            target: "交通費の上限".into(),
                        },
                    ),
                    (
                        3,
                        Badge::NotFound {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(4_000, 4_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        // もう 1 件の検索で新着の資料が見つかると、自動展開せず新着の帯として再び開く
        let r2 = sample_result(2, "交通費申請の手順.pdf");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                5,
                Some(Listening::Limit),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (2, Badge::Found { result: r2.clone() }),
                    (
                        3,
                        Badge::NotFound {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(5_000, 5_000),
            false,
        );
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Pill);
        assert_eq!(log.trigger, CompanionWindowTrigger::Found);
        assert_eq!(log.found_count, 2);
        match action {
            WindowAction::Open {
                payload, height, ..
            } => {
                assert_eq!(height, 40.0);
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
                assert!(payload.has_unread_new);
                assert!(payload.limit_reached);
                assert_eq!(payload.fresh_segment_id, Some(2));
                assert_eq!(payload.found.len(), 2);
                assert_eq!(payload.found[0].segment_id, 2);
            }
            _ => panic!("上限後に閉じた状態でも新着があれば帯として再表示されるはず"),
        }
        state.opening = false;

        // 設定のオフで閉じたあとは、オンに戻しても回数上限のままでは再び開かない
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                6,
                None,
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (2, Badge::Found { result: r2.clone() }),
                ],
            ),
            SyncCause::Disabled,
            Moment::simulated(6_000, 6_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        assert_eq!(log.unwrap().trigger, CompanionWindowTrigger::Disabled);
        state.closing = false;

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                7,
                Some(Listening::Limit),
                vec![
                    (1, Badge::Found { result: r1.clone() }),
                    (2, Badge::Found { result: r2.clone() }),
                ],
            ),
            SyncCause::Resume,
            Moment::simulated(7_000, 7_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        // API キーの削除で閉じたあとも、キーを再設定しても回数上限のままでは再び開かない
        let mut key_state = CompanionWindowState::default();
        let _ = key_state.apply_snapshot(
            snapshot_of("note-2", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(10_000, 10_000),
            false,
        );
        key_state.opening = false;
        let _ = key_state.apply_snapshot(
            snapshot_of(
                "note-2",
                2,
                Some(Listening::Limit),
                vec![(1, Badge::Found { result: r1.clone() })],
            ),
            SyncCause::Limit,
            Moment::simulated(11_000, 11_000),
            true,
        );
        let (action, log) = key_state.apply_snapshot(
            snapshot_of(
                "note-2",
                3,
                Some(Listening::ApiKey),
                vec![(1, Badge::Found { result: r1.clone() })],
            ),
            SyncCause::MissingApiKey,
            Moment::simulated(12_000, 12_000),
            true,
        );
        assert!(matches!(action, WindowAction::Close));
        assert_eq!(log.unwrap().trigger, CompanionWindowTrigger::MissingApiKey);
        key_state.closing = false;

        let (action, log) = key_state.apply_snapshot(
            snapshot_of(
                "note-2",
                4,
                Some(Listening::Limit),
                vec![(1, Badge::Found { result: r1 })],
            ),
            SyncCause::Resume,
            Moment::simulated(13_000, 13_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());
    }

    /// 帯で表示しているときは、調べている間も、資料が見つからなかったときも、ウィンドウの大きさを変えずに内容だけを更新する。
    // [CMP-088][CMP-089]
    #[test]
    fn searching_and_not_found_keep_the_size_of_the_pill() {
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-1", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        state.opening = false;
        let target = || "経費精算の手順".to_string();
        let badges = [
            Badge::Searching { target: target() },
            Badge::NotFound { target: target() },
        ];
        for (revision, badge) in (2..).zip(badges) {
            let at = i64::try_from(revision).unwrap() * 1_000;
            let (action, log) = state.apply_snapshot(
                snapshot_of(
                    "note-1",
                    revision,
                    Some(Listening::Listening),
                    vec![(1, badge)],
                ),
                SyncCause::Update,
                Moment::simulated(at, at),
                true,
            );
            assert!(log.is_none());
            let WindowAction::Emit(payload) = action else {
                panic!("大きさを変えずに、内容だけを更新するはず");
            };
            assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
            assert_eq!(payload.searching.is_some(), revision == 2);
            assert_eq!(payload.not_found.len(), usize::from(revision == 3));
        }
    }

    /// OS の閉じる操作で閉じたあとも、回数上限の前後を問わず、見つからなかっただけでは再表示せず、
    /// 新着の資料が見つかると自動展開せずに新着の帯として再び開く。
    // [CMP-083][CMP-097][CMP-052][LOG-075][CMP-098]
    #[test]
    fn external_close_reopens_as_pill_on_new_found_before_and_after_limit() {
        // 回数上限より前に OS の閉じる操作で閉じた場合
        let mut state = CompanionWindowState::default();
        let _ = state.apply_snapshot(
            snapshot_of("note-1", 1, Some(Listening::Listening), vec![]),
            SyncCause::Start,
            Moment::simulated(1_000, 1_000),
            false,
        );
        state.opening = false;

        let (reopen, log) = state.on_external_closed(false);
        assert!(!reopen);
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Hidden);
        assert_eq!(log.trigger, CompanionWindowTrigger::WindowClosed);

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                2,
                Some(Listening::Listening),
                vec![(
                    1,
                    Badge::NotFound {
                        target: "経費精算の手順".into(),
                    },
                )],
            ),
            SyncCause::Update,
            Moment::simulated(2_000, 2_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        let r1 = sample_result(2, "経費精算マニュアル_2026.docx");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                3,
                Some(Listening::Listening),
                vec![
                    (
                        1,
                        Badge::NotFound {
                            target: "経費精算の手順".into(),
                        },
                    ),
                    (2, Badge::Found { result: r1.clone() }),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(3_000, 3_000),
            false,
        );
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Pill);
        assert_eq!(log.trigger, CompanionWindowTrigger::Found);
        assert_eq!(log.found_count, 1);
        match action {
            WindowAction::Open {
                payload, height, ..
            } => {
                assert_eq!(height, 40.0);
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
                assert!(payload.has_unread_new);
                assert!(!payload.limit_reached);
                assert_eq!(payload.fresh_segment_id, Some(2));
                assert_eq!(payload.found.len(), 1);
            }
            _ => panic!("上限前に OS 操作で閉じた状態でも新着があれば帯として再表示されるはず"),
        }
        state.opening = false;

        // 回数上限に達したあとに OS の閉じる操作で閉じた場合
        let _ = state.apply_snapshot(
            snapshot_of(
                "note-1",
                4,
                Some(Listening::Limit),
                vec![
                    (2, Badge::Found { result: r1.clone() }),
                    (
                        3,
                        Badge::Searching {
                            target: "交通費の上限".into(),
                        },
                    ),
                    (
                        4,
                        Badge::Searching {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Limit,
            Moment::simulated(4_000, 4_000),
            true,
        );
        let (reopen, log) = state.on_external_closed(false);
        assert!(!reopen);
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Hidden);
        assert_eq!(log.trigger, CompanionWindowTrigger::WindowClosed);

        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                5,
                Some(Listening::Limit),
                vec![
                    (2, Badge::Found { result: r1.clone() }),
                    (
                        3,
                        Badge::Searching {
                            target: "交通費の上限".into(),
                        },
                    ),
                    (
                        4,
                        Badge::NotFound {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(5_000, 5_000),
            false,
        );
        assert!(matches!(action, WindowAction::None));
        assert!(log.is_none());

        let r2 = sample_result(3, "交通費申請の手順.pdf");
        let (action, log) = state.apply_snapshot(
            snapshot_of(
                "note-1",
                6,
                Some(Listening::Limit),
                vec![
                    (2, Badge::Found { result: r1 }),
                    (3, Badge::Found { result: r2 }),
                    (
                        4,
                        Badge::NotFound {
                            target: "出張の日当の規程".into(),
                        },
                    ),
                ],
            ),
            SyncCause::Update,
            Moment::simulated(6_000, 6_000),
            false,
        );
        let log = log.unwrap();
        assert_eq!(log.state, CompanionWindowStateKind::Pill);
        assert_eq!(log.trigger, CompanionWindowTrigger::Found);
        assert_eq!(log.found_count, 2);
        match action {
            WindowAction::Open {
                payload, height, ..
            } => {
                assert_eq!(height, 40.0);
                assert_eq!(payload.mode, CompanionWindowDisplayMode::Pill);
                assert!(payload.has_unread_new);
                assert!(payload.limit_reached);
                assert_eq!(payload.fresh_segment_id, Some(3));
                assert_eq!(payload.found.len(), 2);
                assert_eq!(payload.found[0].segment_id, 3);
            }
            _ => panic!("上限後に OS 操作で閉じた状態でも新着があれば帯として再表示されるはず"),
        }
    }
}
