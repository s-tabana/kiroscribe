//! 会議の自動検出 → ノート作成と自動録音 → 会議が終わったら自動停止。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{Local, NaiveDate};
use kiroscribe_core::browser_signals::{
    list_running_processes, BrowserSignalWatcher, ExtensionNotices,
};
use kiroscribe_core::debug_log::{
    AutoRecordSkipReason, AutoStopSkipReason, ConfirmIgnoreReason, ConfirmWithdrawReason,
    DeferCancelReason, LogEvent, MeetingCheckFields, MeetingCheckPayload, SafeNoteId,
    SlackLogFields,
};
use kiroscribe_core::error::ErrorDiagnostic;
use kiroscribe_core::meeting_record::{MeetingRecord, MeetingRecorder};
use kiroscribe_core::meeting_status::MeetingSignalStatus;
use kiroscribe_core::meetings::{
    active_capture_apps, diagnose, exe_name, observe_detailed, slack_mic_in_use, CaptureSignal,
    MeetingApp, MeetingEvent, MeetingTracker, Observation,
};
use kiroscribe_core::mic_store::{CaptureReport, ChangedMic, MicConsent, MicStore};
use kiroscribe_core::notes::{Note, NotePatch};
use kiroscribe_core::secrets::require_transcription_api_key;
use kiroscribe_core::settings::Settings;
use kiroscribe_core::slack_log::{self, SlackMode, SlackUpdate, SlackWatcher};
use kiroscribe_core::time::Moment;
use serde_json::Value;
use tauri::{Emitter, Manager};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::oneshot;

use crate::background::{show_popup, withdraw_confirm_start, BackgroundState, PopupPayload};
use crate::error::CmdResult;
use crate::meeting_signals::bundled_extension_version;
use crate::recording::{
    allows_deferred_start, finish_stop, start_for_note_detailed, AutoTake, RecorderState,
    RecordingActivity, StopReason,
};
use crate::runtime::AppHandle;
use crate::state::AppState;

pub const EVENT_NOTE_CREATED: &str = "note-created";
pub const EVENT_NOTE_DELETED: &str = "note-deleted";
pub const EVENT_MEETING_SIGNAL_STATUS: &str = "meeting-signal-status";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// 録音前の確認（POP-024）に答えが無いときに確認を取り下げるまでの時間（ミリ秒）。
pub(crate) const CONFIRM_TIMEOUT_MS: i64 = 60_000;

/// いま続いている会議（開始を確定してから、終了を確定するまで）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentMeeting {
    pub app: MeetingApp,
    /// 録音セッションだけを根拠にした検出か（録音前の確認が要る）。
    pub capture_only: bool,
}

/// 録音前の確認で、利用者の答えを待っている会議。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingStart {
    id: u64,
    app: MeetingApp,
    /// 確認を出した時刻
    asked_at: Moment,
}

impl PendingStart {
    fn is_expired(&self, now: Moment) -> bool {
        now.since(self.asked_at) >= CONFIRM_TIMEOUT_MS
    }
}

/// 前の録音の仕上げ中だったため開始判定を保留している会議。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeferredStart {
    app: MeetingApp,
    /// 確認ポップアップの「録音する」から来た場合は、`capture_only` でも確認を出し直さずに録音する。
    confirmed: bool,
    /// 保留した時点で進行していた仕上げの世代番号。
    finishing_generation: u64,
}

/// 継続中とみなしている録音セッション（終了の猶予未満の非 Active は継続とみなす）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveCapture {
    session_id: u64,
    since_active: Moment,
    /// 直前の観測で Active でなかったか（時刻が飛んだときに Active の継続と不在を区別する）。
    was_inactive: bool,
}

/// 確認の抑止 1 件分。対象セッション識別番号と、ログに書く見送り理由を保持する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SuppressionEntry {
    session_id: Option<u64>,
    reason: AutoRecordSkipReason,
}

/// 確認を断った・閉じた・時間切れで取り下げた・録音を止めた録音セッションだけの会議について、
/// その録音セッションが終了の猶予以上 Active でなくなるまで、別アプリへの切り替え後に確認を出し直さないための状態。
#[derive(Default)]
struct CaptureSuppression {
    /// `observe` 経由の観測を受けたことがあるか（`handle` だけを直接呼ぶ経路と区別する）。
    observing: bool,
    next_session_id: u64,
    live: HashMap<MeetingApp, LiveCapture>,
    /// 確認を抑止しているアプリと、その対象となる録音セッション・見送り理由。
    /// `session_id: None` は `observe` を通らない経路だけで使う。
    suppressed: HashMap<MeetingApp, SuppressionEntry>,
}

impl CaptureSuppression {
    /// 判定に使った録音セッションで継続中のセッションを更新し、
    /// 抑止中で終了の猶予以上 Active でなくなった組を返す。
    fn observe(
        &mut self,
        active_apps: &[MeetingApp],
        now: Moment,
        end_grace_ms: i64,
    ) -> Vec<(MeetingApp, u64)> {
        self.observing = true;
        let mut expired = Vec::new();
        let suppressed = &self.suppressed;
        self.live.retain(|&app, entry| {
            let is_active = active_apps.contains(&app);
            if (!is_active || entry.was_inactive) && now.since(entry.since_active) >= end_grace_ms {
                if suppressed
                    .get(&app)
                    .is_some_and(|saved| saved.session_id == Some(entry.session_id))
                {
                    expired.push((app, entry.session_id));
                }
                return false;
            }
            if is_active {
                entry.since_active = now;
                entry.was_inactive = false;
            } else {
                entry.was_inactive = true;
            }
            true
        });
        for &app in active_apps {
            if !self.live.contains_key(&app) {
                self.next_session_id = self.next_session_id.saturating_add(1);
                self.live.insert(
                    app,
                    LiveCapture {
                        session_id: self.next_session_id,
                        since_active: now,
                        was_inactive: false,
                    },
                );
            }
        }
        expired
    }

    fn suppress(
        &mut self,
        app: MeetingApp,
        allow_without_observe: bool,
        reason: AutoRecordSkipReason,
    ) {
        if self.observing {
            if let Some(entry) = self.live.get(&app) {
                self.suppressed.insert(
                    app,
                    SuppressionEntry {
                        session_id: Some(entry.session_id),
                        reason,
                    },
                );
            }
        } else if allow_without_observe {
            self.suppressed.insert(
                app,
                SuppressionEntry {
                    session_id: None,
                    reason,
                },
            );
        }
    }

    fn suppressed_reason(&self, app: MeetingApp) -> Option<AutoRecordSkipReason> {
        self.suppressed.get(&app).map(|entry| entry.reason)
    }

    fn expire(&mut self, app: MeetingApp, session_id: u64) {
        if self
            .suppressed
            .get(&app)
            .is_some_and(|saved| saved.session_id == Some(session_id))
        {
            self.suppressed.remove(&app);
        }
    }

    fn clear_unobserved(&mut self, app: MeetingApp) {
        if self
            .suppressed
            .get(&app)
            .is_some_and(|saved| saved.session_id.is_none())
        {
            self.suppressed.remove(&app);
        }
    }

    fn clear_for(&mut self, app: MeetingApp) {
        self.suppressed.remove(&app);
    }

    fn clear_suppressed(&mut self) {
        self.suppressed.clear();
    }

    fn clear_all(&mut self) {
        self.suppressed.clear();
        self.live.clear();
    }
}

/// 会議の検出の状態。
#[derive(Default)]
pub struct MeetingState {
    /// いま続いている会議（自動検出がオフのあいだに始まったものも含む）
    current: Mutex<Option<CurrentMeeting>>,
    /// 録音前の確認で答えを待っている会議
    pending_start: Mutex<Option<PendingStart>>,
    /// 前の録音の仕上げ中だったため開始判定を保留している会議
    deferred_start: Mutex<Option<DeferredStart>>,
    /// 断った・閉じた・時間切れで取り下げた・停止した録音セッションだけの会議について、確認の再表示を抑止する状態
    capture_suppression: Mutex<CaptureSuppression>,
    /// 録音前の確認の識別番号（1 から増やす）
    next_confirm_id: AtomicU64,
    /// 処理を 1 つずつ順に進めるための列
    queue: Mutex<Option<UnboundedSender<Job>>>,
    /// 検出の記録（メモリーの中だけ。利用者が「デバッグ用のログを保存」で書き出す）
    record: Mutex<MeetingRecorder>,
    /// 設定の画面に出す、信号の源ごとの状態。検出のスレッドが書き、コマンドが読む。
    signals: Mutex<MeetingSignalStatus>,
}

impl MeetingState {
    /// いま続いている会議（開始を確定してから、終了を確定するまで）。
    pub fn current_meeting(&self) -> Option<MeetingApp> {
        self.current.lock().unwrap().map(|meeting| meeting.app)
    }

    pub(crate) fn is_current_capture_only(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some_and(|meeting| meeting.capture_only)
    }

    fn is_current_capture_only_for(&self, app: MeetingApp) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some_and(|meeting| meeting.app == app && meeting.capture_only)
    }

    fn observe_capture_sessions(
        &self,
        shown: &Observation,
        own_exe: Option<&str>,
        now: Moment,
        end_grace_ms: i64,
    ) -> Vec<(MeetingApp, u64)> {
        let active_apps = active_capture_apps(shown, own_exe);
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .observe(&active_apps, now, end_grace_ms)
    }

    fn suppress_capture_confirm(
        &self,
        app: MeetingApp,
        allow_without_observe: bool,
        reason: AutoRecordSkipReason,
    ) {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .suppress(app, allow_without_observe, reason);
    }

    pub(crate) fn capture_confirm_suppression_reason(
        &self,
        app: MeetingApp,
    ) -> Option<AutoRecordSkipReason> {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .suppressed_reason(app)
    }

    fn expire_capture_suppression(&self, app: MeetingApp, session_id: u64) {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .expire(app, session_id);
    }

    fn clear_unobserved_capture_suppression(&self, app: MeetingApp) {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear_unobserved(app);
    }

    fn clear_capture_suppression_for(&self, app: MeetingApp) {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear_for(app);
    }

    fn clear_capture_suppressions(&self) {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear_suppressed();
    }

    fn clear_all_capture_state(&self) {
        self.capture_suppression
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear_all();
    }

    fn expired_pending_confirm_id(&self, now: Moment) -> Option<u64> {
        let mut slot = self
            .pending_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let pending = slot.as_mut()?;
        if pending.is_expired(now) {
            Some(pending.id)
        } else {
            None
        }
    }

    #[cfg(all(test, feature = "e2e"))]
    pub(crate) fn pending_confirm_asked_at(&self) -> Option<Moment> {
        self.pending_start
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .map(|pending| pending.asked_at)
    }

    fn set_deferred_start(&self, deferred: DeferredStart) {
        *self
            .deferred_start
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(deferred);
    }

    fn take_deferred_start(&self) -> Option<DeferredStart> {
        self.deferred_start
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
    }

    fn has_deferred_start(&self) -> bool {
        self.deferred_start
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some()
    }

    #[cfg(all(test, feature = "e2e"))]
    pub(crate) fn has_deferred_start_for_test(&self) -> bool {
        self.has_deferred_start()
    }

    /// 仕上げ完了直後に手動録音が割り込んだ競合をテストから再現する。
    #[cfg(all(test, feature = "e2e"))]
    pub(crate) fn defer_start_for_test(&self, app: MeetingApp, finishing_generation: u64) {
        *self.current.lock().unwrap() = Some(CurrentMeeting {
            app,
            capture_only: false,
        });
        self.set_deferred_start(DeferredStart {
            app,
            confirmed: false,
            finishing_generation,
        });
    }

    fn take_deferred_start_for(&self, app: MeetingApp) -> Option<DeferredStart> {
        let mut slot = self
            .deferred_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if slot.is_some_and(|item| item.app == app) {
            slot.take()
        } else {
            None
        }
    }

    /// 設定の画面が読む、信号の源ごとの状態。
    pub fn signal_status(&self) -> MeetingSignalStatus {
        self.signals
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// 様子が変わったときだけ、状態を入れ替えて画面へ送る。
    /// ロックを持ったまま送らない。番号は、画面が古い知らせを捨てるために増やす。
    pub fn publish_signals(&self, app: &AppHandle, next: MeetingSignalStatus) {
        let mut slot = self.signals.lock().unwrap_or_else(|err| err.into_inner());
        if slot.revision > 0 && slot.same_view(&next) {
            return;
        }
        let mut next = next;
        next.revision = slot.revision.saturating_add(1);
        *slot = next.clone();
        drop(slot);
        let _ = app.emit(EVENT_MEETING_SIGNAL_STATUS, &next);
    }
}

/// 順に処理すること。
enum Job {
    /// 会議の開始・終了が確定した
    Event(MeetingEvent),
    /// 設定の「会議の自動検出」がオフからオンに変わった
    AutoRecordEnabled,
    /// 設定の「会議の自動検出」がオンからオフに変わった
    AutoRecordDisabled,
    /// 録音前の確認に利用者が答えた
    AnswerConfirm {
        request_id: u64,
        record: bool,
        done: oneshot::Sender<()>,
    },
    /// 拡張機能が無いブラウザへの知らせ（見出し、本文）
    ExtensionNotice(String, String),
    /// 録音セッションが終了の猶予以上 Active でなくなり、確認の抑止を解除する
    ExpireCaptureSuppression { app: MeetingApp, session_id: u64 },
    /// 録音前の確認に 60 秒答えが無かったため、確認を取り下げる
    ExpirePendingConfirm { request_id: u64 },
    /// 前の録音の仕上げが終わり、仕上げ中に保留していた会議の開始判定をやり直す
    RecordingFinished,
}

/// 処理を列に入れる。前の処理（録音の停止と、残りの文字起こしの仕上げ）が終わってから、次の処理に進む。
/// 会議が終わってすぐ次の会議が始まったときに、前の録音の仕上げ中だからといって、次の会議の録音を取りこぼさない。
fn enqueue(app: &AppHandle, job: Job) {
    let state = app.state::<MeetingState>();
    let mut queue = state.queue.lock().unwrap();
    let sender = queue.get_or_insert_with(|| {
        let (sender, mut jobs) = unbounded_channel::<Job>();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(job) = jobs.recv().await {
                match job {
                    Job::Event(event) => handle(&app, event).await,
                    Job::AutoRecordEnabled => on_auto_record_enabled(&app).await,
                    Job::AutoRecordDisabled => {
                        let state = app.state::<MeetingState>();
                        state.clear_capture_suppressions();
                        cancel_deferred_start(&app, DeferCancelReason::AutoRecordOff);
                        cancel_pending_confirm(&app, ConfirmWithdrawReason::AutoRecordOff);
                    }
                    Job::AnswerConfirm {
                        request_id,
                        record,
                        done,
                    } => {
                        on_answer_confirm(&app, request_id, record).await;
                        let _ = done.send(());
                    }
                    Job::ExtensionNotice(label, message) => show_popup(
                        &app,
                        PopupPayload::Error {
                            app: label,
                            message,
                        },
                    ),
                    Job::ExpireCaptureSuppression {
                        app: meeting,
                        session_id,
                    } => {
                        app.state::<MeetingState>()
                            .expire_capture_suppression(meeting, session_id);
                    }
                    Job::ExpirePendingConfirm { request_id } => {
                        withdraw_expired_confirm(&app, request_id);
                    }
                    Job::RecordingFinished => on_recording_finished_job(&app).await,
                }
            }
        });
        sender
    });
    let _ = sender.send(job);
}

/// 確定した会議の開始・終了を、順番待ちの列に入れる。
pub fn submit(app: &AppHandle, event: MeetingEvent) {
    enqueue(app, Job::Event(event));
}

/// 設定が保存された。「会議の自動検出」がオフからオンに変わったら、いま続いている会議を処理する。
/// オンからオフに変わったら、答えを待っている録音前の確認を取り下げる。
pub fn settings_changed(app: &AppHandle, was_enabled: bool, settings: &Settings) {
    if !was_enabled && settings.auto_record_meetings {
        enqueue(app, Job::AutoRecordEnabled);
    } else if was_enabled && !settings.auto_record_meetings {
        enqueue(app, Job::AutoRecordDisabled);
    }
}

fn suppression_skip_reason(reason: ConfirmWithdrawReason) -> Option<AutoRecordSkipReason> {
    match reason {
        ConfirmWithdrawReason::Timeout => Some(AutoRecordSkipReason::ConfirmTimedOut),
        ConfirmWithdrawReason::PopupClosed
        | ConfirmWithdrawReason::WindowClosed
        | ConfirmWithdrawReason::WindowDestroyed => Some(AutoRecordSkipReason::ConfirmSuppressed),
        _ => None,
    }
}

fn finish_withdraw_confirm(
    app: &AppHandle,
    state: &MeetingState,
    pending: PendingStart,
    reason: ConfirmWithdrawReason,
) {
    if let Some(skip_reason) = suppression_skip_reason(reason) {
        state.suppress_capture_confirm(pending.app, true, skip_reason);
    }
    log_confirm_withdrawn(app, pending.id, reason);
    withdraw_confirm_start(app, pending.id);
}

/// 答えを待っている録音前の確認を取り下げ、ポップアップを閉じる。
pub fn cancel_pending_confirm(app: &AppHandle, reason: ConfirmWithdrawReason) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    let cleared = state
        .pending_start
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take();
    if let Some(pending) = cleared {
        finish_withdraw_confirm(app, &state, pending, reason);
    }
}

/// 録音前の確認の回答待ちが期限に達していれば、取り下げをキューへ積む。
/// 同じ回に検出した会議の終了や別根拠の追加が先に処理されるよう、`submit` のあとで呼ぶ。
pub(crate) fn expire_pending_confirm_queued(app: &AppHandle, now: Moment) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    if let Some(request_id) = state.expired_pending_confirm_id(now) {
        enqueue(app, Job::ExpirePendingConfirm { request_id });
    }
}

fn withdraw_expired_confirm(app: &AppHandle, request_id: u64) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    let expired = {
        let mut slot = state
            .pending_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if slot.is_some_and(|pending| pending.id == request_id) {
            slot.take()
        } else {
            None
        }
    };
    if let Some(pending) = expired {
        finish_withdraw_confirm(app, &state, pending, ConfirmWithdrawReason::Timeout);
    }
}

/// テスト用の同期更新（`handle_at` を直接呼ぶ結合テストで、キューを通さずに期限切れの確認を取り下げる）。
#[cfg(all(test, feature = "e2e"))]
pub(crate) fn expire_pending_confirm(app: &AppHandle, now: i64) -> bool {
    expire_pending_confirm_at(app, Moment::simulated(now, now))
}

#[cfg(all(test, feature = "e2e"))]
pub(crate) fn expire_pending_confirm_at(app: &AppHandle, now: Moment) -> bool {
    let Some(state) = app.try_state::<MeetingState>() else {
        return false;
    };
    let Some(request_id) = state.expired_pending_confirm_id(now) else {
        return false;
    };
    withdraw_expired_confirm(app, request_id);
    true
}

/// 判定に使った録音セッションで継続中のセッションを更新し、
/// 終了の猶予以上 Active でなくなった抑止の解除をキューへ積む。
pub(crate) fn sync_capture_sessions_queued(
    app: &AppHandle,
    shown: &Observation,
    own_exe: Option<&str>,
    now: Moment,
    end_grace_ms: i64,
) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    for (expired_app, session_id) in
        state.observe_capture_sessions(shown, own_exe, now, end_grace_ms)
    {
        enqueue(
            app,
            Job::ExpireCaptureSuppression {
                app: expired_app,
                session_id,
            },
        );
    }
}

/// テスト用の同期更新（`handle` を直接呼ぶ結合テストで、キューを通さずに同じ順序で抑止を解除する）。
#[cfg(all(test, feature = "e2e"))]
pub(crate) fn sync_capture_sessions(
    app: &AppHandle,
    shown: &Observation,
    own_exe: Option<&str>,
    now: i64,
    end_grace_ms: i64,
) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    for (expired_app, session_id) in
        state.observe_capture_sessions(shown, own_exe, Moment::simulated(now, now), end_grace_ms)
    {
        state.expire_capture_suppression(expired_app, session_id);
    }
}

/// 自動検出で始めた録音が会議の終了以外で止まったときに呼ぶ。
/// 同じアプリの録音セッションが続いているあいだは、別アプリへの切り替え後に確認を出し直さない。
pub(crate) fn on_auto_recording_stopped(app: &AppHandle, meeting: MeetingApp, reason: StopReason) {
    if matches!(reason, StopReason::MeetingEnded | StopReason::AppQuit) {
        return;
    }
    #[cfg(test)]
    if reason == StopReason::TestHarness {
        return;
    }
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    let current = *state.current.lock().unwrap_or_else(|err| err.into_inner());
    let Some(active) = current.filter(|active| active.app == meeting) else {
        return;
    };
    state.suppress_capture_confirm(
        meeting,
        active.capture_only,
        AutoRecordSkipReason::ConfirmSuppressed,
    );
}

/// 仕上げ中に保留していた会議の開始判定を取り消し、取り消したことをログに書く。
pub(crate) fn cancel_deferred_start(app: &AppHandle, reason: DeferCancelReason) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    if let Some(deferred) = state.take_deferred_start() {
        log_defer_cancelled(app, deferred.app, reason);
    }
}

/// 指定した会議について保留中の開始判定だけを取り消し、取り消したことをログに書く。
fn cancel_deferred_start_for(app: &AppHandle, meeting: MeetingApp, reason: DeferCancelReason) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    if let Some(deferred) = state.take_deferred_start_for(meeting) {
        log_defer_cancelled(app, deferred.app, reason);
    }
}

/// 録音の仕上げが終わったときに呼ぶ。
/// アプリの終了や API キーの誤りによる停止では保留を取り消し、
/// それ以外の停止では、仕上げ中に保留した会議があれば開始判定をキューへ積む。
pub(crate) fn on_recording_finished(app: &AppHandle, reason: StopReason) {
    let Some(state) = app.try_state::<MeetingState>() else {
        return;
    };
    let is_quitting = app
        .try_state::<BackgroundState>()
        .is_some_and(|background| background.is_quitting());
    if is_quitting || !allows_deferred_start(reason) {
        let cancel_reason = if is_quitting || reason == StopReason::AppQuit {
            Some(DeferCancelReason::AppQuit)
        } else if reason == StopReason::AuthError {
            Some(DeferCancelReason::AuthError)
        } else {
            None
        };
        match cancel_reason {
            Some(cancel_reason) => cancel_deferred_start(app, cancel_reason),
            None => {
                let _ = state.take_deferred_start();
            }
        }
        return;
    }
    if state.has_deferred_start() {
        enqueue(app, Job::RecordingFinished);
    }
}

/// アプリの終了時に、確認の抑止と録音セッションの追跡状態・保留中の開始判定を片づける。
pub(crate) fn shutdown(app: &AppHandle) {
    if let Some(state) = app.try_state::<MeetingState>() {
        state.clear_all_capture_state();
    }
    cancel_deferred_start(app, DeferCancelReason::AppQuit);
}

/// 自動検出でいま録音中の会議アプリを `tracker` へ伝え、その値を返す。
/// 録音セッションだけを根拠にした会議の 5 分の終了猶予は、「録音する」で録音している間だけ当てはめる。
/// 録音していない間（未回答・拒否・閉じる・取り下げ・停止後）は通常の 20 秒の猶予にする。
pub(crate) fn sync_recording_grace(
    app: &AppHandle,
    tracker: &mut MeetingTracker,
) -> Option<MeetingApp> {
    let recording_app = match app.try_state::<RecorderState>() {
        Some(recorder) => {
            tauri::async_runtime::block_on(recorder.auto_recording()).map(|(_, meeting)| meeting)
        }
        None => None,
    };
    tracker.set_recording_app(recording_app);
    recording_app
}

/// 録音前の確認に答える。`request_id` は確認の識別番号、`record` が真なら録音を始め、偽なら録音せず閉じる。
/// もう出していない確認への答えは、録音にもポップアップにも触れない。
#[tauri::command]
pub async fn answer_meeting_confirm(
    app: AppHandle,
    request_id: u64,
    record: bool,
) -> CmdResult<()> {
    let (done, wait) = oneshot::channel();
    enqueue(
        &app,
        Job::AnswerConfirm {
            request_id,
            record,
            done,
        },
    );
    let _ = wait.await;
    Ok(())
}

/// 会議の検出で、調査の繰り返しをまたいで持つ値。
pub(crate) struct Detector {
    pub(crate) tracker: MeetingTracker,
    slack: SlackWatcher,
    browser_signals: BrowserSignalWatcher,
    notices: ExtensionNotices,
    /// 判定の様子を、変わったときと、一定の間隔ごとに書く
    check_log: CheckLog,
    /// この起動で最初に読めたマイクの記録を基準に、その後の Start と Stop の変化を覚える
    mic_changes: kiroscribe_core::mic_store::MicChanges,
    own_exe: Option<String>,
    version: String,
}

impl Detector {
    pub(crate) fn new(own_exe: Option<String>, version: String) -> Self {
        #[allow(unused_mut)]
        let mut tracker = MeetingTracker::default();
        // E2E テスト用のビルドでだけ、待ち時間を縮め、実際の検出の代わりにテストが決めた状態を使う（src/e2e.rs）
        #[cfg(feature = "e2e")]
        crate::e2e::tune_tracker(&mut tracker);
        Self {
            tracker,
            slack: slack_watcher(),
            browser_signals: browser_signal_watcher(),
            notices: ExtensionNotices::default(),
            check_log: CheckLog::default(),
            mic_changes: kiroscribe_core::mic_store::MicChanges::default(),
            own_exe,
            version,
        }
    }
}

/// 検出を続けるスレッドを起動する。
pub fn spawn(app: AppHandle) {
    let own_exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    let version = bundled_extension_version(&app);
    app.state::<MeetingState>().publish_signals(
        &app,
        MeetingSignalStatus::from_signals(&Observation::default(), &version),
    );
    let spawned = std::thread::Builder::new()
        .name("kiroscribe-meetings".into())
        .spawn(move || {
            let mut detector = Detector::new(own_exe, version);
            loop {
                std::thread::sleep(poll_interval());
                poll_once(&app, &mut detector, Moment::now());
            }
        });
    if let Err(err) = spawned {
        eprintln!("会議の検出を開始できませんでした: {err}");
    }
}

/// 会議の検出の 1 回分。信号を調べて開始・終了を判定し、出来事と確認の時間切れをキューへ積む。
pub(crate) fn poll_once(app: &AppHandle, detector: &mut Detector, now: Moment) {
    let Detector {
        tracker,
        slack,
        browser_signals,
        notices,
        check_log,
        mic_changes,
        own_exe,
        version,
    } = detector;
    crate::debug::checkpoint_verbose(app);
    #[cfg(feature = "e2e")]
    let simulated = crate::e2e::simulated_detection(tracker.active());
    #[cfg(not(feature = "e2e"))]
    let simulated: Option<(Option<kiroscribe_core::meetings::Detection>, bool)> = None;
    let event = match simulated {
        Some((detected, continuing)) => {
            sync_recording_grace(app, tracker);
            tracker.tick_live(detected, continuing, now)
        }
        None => {
            let (mut observation, store) = observe_detailed();
            let reading = current_reading();
            let capture = reading.as_ref().map(|(signal, _)| signal);
            let update = slack.poll_snapshot(
                now,
                slack_mic_in_use(&observation, own_exe.as_deref()),
                slack_processes().as_deref(),
                tracker.slack_capture_active_live(capture, now),
                Moment::now,
            );
            record_slack_update(app, &update);
            observation.slack = Some(update.view);
            let running = list_running_processes();
            let browser = browser_signals.poll(now.wall_ms, &running);
            let mic_exes = mic_exe_names(&observation);
            if let Some(notice) =
                notices.next(&mic_exes, &browser, || extension_notice_allowed(app))
            {
                enqueue(
                    app,
                    Job::ExtensionNotice(notice.label.to_string(), notice.message),
                );
            }
            observation.browser = Some(browser);
            observation.at_ms = now.wall_ms;
            observation.capture = reading.as_ref().map(|(signal, _)| signal.clone());
            let recording_app = sync_recording_grace(app, tracker);
            let event = tracker.observe_live(&observation, own_exe.as_deref(), now);
            // 読めなかった回は、直前に読めたセッションで画面を出す。
            let shown = tracker.judged(&observation);
            sync_capture_sessions_queued(
                app,
                shown.as_ref(),
                own_exe.as_deref(),
                now,
                tracker.end_grace_ms,
            );
            publish_observed(app, shown.as_ref(), version);
            app.state::<MeetingState>()
                .record
                .lock()
                .unwrap()
                .record_parts(
                    now.wall_ms,
                    &observation,
                    shown.as_ref(),
                    event,
                    store.as_ref(),
                    recording_app,
                );
            if let Some(store) = store.as_ref() {
                mic_changes.observe(store);
            }
            let (changed_total, changed) = store
                .as_ref()
                .map(|store| mic_changes.changed_entries(store))
                .unwrap_or((0, Vec::new()));
            let consent = current_consent();
            let capture = reading.as_ref().map(|(_, report)| report);
            let check = Check {
                observation: &observation,
                store: store.as_ref(),
                own_exe: own_exe.as_deref(),
                tracker,
                verbose: crate::debug::verbose(app),
                consent: consent.as_ref(),
                capture,
                changed: &changed,
                changed_total,
            };
            if let Some(payload) = check_log.next(&check, now) {
                crate::debug::record(app, LogEvent::MeetingCheck(payload));
            }
            event
        }
    };
    if let Some(event) = event {
        submit(app, event);
    }
    expire_pending_confirm_queued(app, now);
}

/// Slack の判定方法の切り替えと理由、判定の様子に出すログの場所の変更を、デバッグ用のログに書く。
pub(crate) fn record_slack_update(app: &AppHandle, update: &SlackUpdate) {
    if let Some(reason) = update.switched_to_microphone {
        crate::debug::record(
            app,
            LogEvent::MeetingSlackSwitched {
                mode: SlackMode::Microphone,
                reason: Some(reason),
            },
        );
    }
    if update.returned_to_log {
        crate::debug::record(
            app,
            LogEvent::MeetingSlackSwitched {
                mode: SlackMode::Log,
                reason: None,
            },
        );
    }
    if let Some(location) = update.switched_log_location {
        crate::debug::record(app, LogEvent::MeetingSlackLogSwitched { location });
    }
}

/// 実際に調べた様子を、設定の画面へ出す。
/// E2E の模擬の検出では出さない（この機械の状態で、見本が変わらないようにする）。
fn publish_observed(app: &AppHandle, observation: &Observation, version: &str) {
    if !publishes_observed_signals() {
        return;
    }
    app.state::<MeetingState>()
        .publish_signals(app, MeetingSignalStatus::from_signals(observation, version));
}

fn current_consent() -> Option<MicConsent> {
    #[cfg(windows)]
    {
        Some(kiroscribe_core::meetings::windows_observer::read_mic_consent())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn current_reading() -> Option<(CaptureSignal, CaptureReport)> {
    #[cfg(windows)]
    {
        Some(kiroscribe_core::capture_sessions::read_signal_and_report())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn publishes_observed_signals() -> bool {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::uses_real_meeting_detection()
    }
    #[cfg(not(feature = "e2e"))]
    {
        true
    }
}

/// 判定の様子を変わらなくても書き直す間隔（ふだん・「詳しい記録」のとき）。
/// 記録の時刻が止まったまま会議が始まったとき（様子が変わらない）にも、その間の様子が残るようにする。
const CHECK_HEARTBEAT_MS: i64 = 60_000;
const CHECK_HEARTBEAT_VERBOSE_MS: i64 = 15_000;

/// 1 回分の判定の材料。
pub(crate) struct Check<'a> {
    pub observation: &'a Observation,
    /// マイクの使用状況の記録の生の値（Windows 以外では `None`）
    pub store: Option<&'a MicStore>,
    pub own_exe: Option<&'a str>,
    pub tracker: &'a MeetingTracker,
    pub verbose: bool,
    /// マイクの許可。Windows 以外では `None`
    pub consent: Option<&'a MicConsent>,
    /// 入力デバイスの録音セッション（ログの形）。Windows 以外では `None`
    pub capture: Option<&'a CaptureReport>,
    /// この起動の間に Start か Stop が変わった記録
    pub changed: &'a [ChangedMic],
    pub changed_total: usize,
}

/// 会議の検出の判定の様子を、型付きの [`MeetingCheckPayload`] にする。
/// 窓やタブの題、対象外のアプリ名・未知のブラウザ名、Zoom の個別サブドメインは入れない。
pub(crate) fn check_payload(check: &Check<'_>, now: Option<Moment>) -> MeetingCheckPayload {
    let judged = check.tracker.judged(check.observation);
    let diagnosis = diagnose(judged.as_ref(), check.own_exe);
    let phase = check.tracker.phase();
    let confirming_ms = now.and_then(|at| check.tracker.confirming_ms(at));
    let slack = check
        .observation
        .slack
        .as_ref()
        .map(|slack| SlackLogFields {
            mode: slack.mode_name(),
            reason: slack.reason_name(),
            line_kind: slack.last_line.as_ref().map(|line| line.kind.name()),
            line_at: slack
                .last_line
                .as_ref()
                .and_then(|line| line.at_text.clone()),
            huddle_state: slack.huddle_state.clone(),
            room: slack.room.as_ref().map(|line| line.kind.name()),
            slack_running_before_join: slack.slack_running_before_join,
        });
    MeetingCheckFields {
        mic_in_use: diagnosis.mic_in_use,
        verdict: diagnosis.verdict,
        app: diagnosis.app,
        phase: phase.name(),
        phase_app: phase.app(),
        confirming_ms,
        store: check.store,
        now_ms: now.map(|at| at.wall_ms),
        changed_mics: check.changed,
        changed_total: check.changed_total,
        consent: check.consent,
        capture: check.capture,
        browser: check.observation.browser.as_ref(),
        slack,
        changed: false,
    }
    .prepare()
}

#[cfg(test)]
pub(crate) fn check_fields(check: &Check<'_>, now: Option<i64>) -> Value {
    check_payload(check, now.map(|ms| Moment::simulated(ms, ms))).as_value()
}

fn mic_exe_names(observation: &Observation) -> Vec<String> {
    observation
        .mic_users
        .iter()
        .filter(|user| user.in_use)
        .map(|user| exe_name(&user.id))
        .collect()
}

fn browser_signal_watcher() -> BrowserSignalWatcher {
    BrowserSignalWatcher::system()
}

/// 拡張機能が無いことの知らせを出してよいか。出せないあいだは、1 回に数えない。
pub(crate) fn extension_notice_allowed(app: &AppHandle) -> bool {
    let enabled = crate::debug::load_settings(app, &app.state::<AppState>().db())
        .map(|settings| settings.auto_record_meetings)
        .unwrap_or(false);
    if !enabled {
        return false;
    }
    let busy = tauri::async_runtime::block_on(app.state::<RecorderState>().busy_note_id());
    if busy.is_some() {
        return false;
    }
    !app.state::<BackgroundState>().confirming_meeting()
}

/// E2E の作業フォルダがあるときは、その中のログだけを読む。配布するビルドには、この分岐は入らない。
fn slack_watcher() -> SlackWatcher {
    #[cfg(feature = "e2e")]
    if let Some(dir) = kiroscribe_core::e2e::dir().ok().flatten() {
        return SlackWatcher::override_dir(dir.join("slack-logs"));
    }
    SlackWatcher::system()
}

/// 動いている slack.exe のインストール先と起動時刻。E2E では作業フォルダの値で差し替える。
fn slack_processes() -> Option<Vec<slack_log::SlackProcess>> {
    #[cfg(feature = "e2e")]
    if let Some(started) = e2e_slack_started_ms() {
        return Some(vec![slack_log::SlackProcess::simulated(started)]);
    }
    slack_log::running_slack_processes()
}

#[cfg(feature = "e2e")]
fn e2e_slack_started_ms() -> Option<i64> {
    let path = kiroscribe_core::e2e::file("slack-logs/slack-running.txt")?;
    if !path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    text.parse().ok()
}

/// 判定の様子を書くかどうかを決める: ログに残る値（経過秒と通知の時刻、最上位の `changed` を除く）が変わったときと、
/// 前に書いてから一定の時間（[`CHECK_HEARTBEAT_MS`]）がたったとき。
/// `micStore.changed` が変わったときも、その時点で書く。
/// 日付が変わったときと、「詳しい記録」を始めたときも、その時点で書く。
/// `micStore.entries` は、この起動の最初、日付が変わってから最初、「詳しい記録」を始めた直後、
/// 一覧の中身（経過秒を除く）が変わったときだけ残す。比べる値には、行に書かないときも一覧の中身を含める。
#[derive(Default)]
pub(crate) struct CheckLog {
    last_key: Option<Value>,
    since_write: Option<Moment>,
    last_written_day: Option<NaiveDate>,
    /// いまオンになっている「詳しい記録」のあいだに、一覧を書いたか
    verbose_listed: bool,
}

fn local_day(now_ms: i64) -> NaiveDate {
    let millis = u64::try_from(now_ms).unwrap_or(0);
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis);
    chrono::DateTime::<Local>::from(time).date_naive()
}

fn mic_entries(value: &Value) -> Option<&Vec<Value>> {
    value.pointer("/micStore/entries").and_then(Value::as_array)
}

impl CheckLog {
    /// 書くなら、ログに残る形にした [`MeetingCheckPayload`] を返す。
    /// 変わったかは、一覧を行に残す前の値で決める。上限で落ちる欄の変化では、変わったことにしない。
    /// 一覧を書いた次の行で一覧が無いことだけでは、変わったことにしない。
    pub(crate) fn next(&mut self, check: &Check<'_>, now: Moment) -> Option<MeetingCheckPayload> {
        if !check.verbose {
            self.verbose_listed = false;
        }
        let heartbeat = if check.verbose {
            CHECK_HEARTBEAT_VERBOSE_MS
        } else {
            CHECK_HEARTBEAT_MS
        };
        let mut payload = check_payload(check, Some(now));
        let key = kiroscribe_core::debug_log::stable_fields(&payload.as_value());
        let changed = self.last_key.as_ref() != Some(&key);
        let day = local_day(now.wall_ms);
        let day_changed = self.last_written_day.is_some_and(|written| written != day);
        let verbose_start = check.verbose && !self.verbose_listed;
        let heartbeat_due = self
            .since_write
            .as_mut()
            .is_some_and(|timer| now.since(*timer) >= heartbeat);
        if !changed && !day_changed && !verbose_start && !heartbeat_due {
            return None;
        }
        let include_list = self.last_key.is_none()
            || day_changed
            || verbose_start
            || self
                .last_key
                .as_ref()
                .is_some_and(|previous| mic_entries(previous) != mic_entries(&key));
        if !include_list {
            payload.omit_mic_entries();
        }
        payload.set_changed(changed);
        self.last_key = Some(key);
        self.since_write = Some(now);
        self.last_written_day = Some(day);
        if check.verbose && include_list {
            self.verbose_listed = true;
        }
        Some(payload)
    }

    #[cfg(test)]
    pub(crate) fn next_value(&mut self, check: &Check<'_>, now: i64) -> Option<Value> {
        self.next(check, Moment::simulated(now, now))
            .map(|payload| payload.as_value())
    }
}

/// 確定した会議の開始・根拠の変化・終了を書く。
fn log_event(app: &AppHandle, event: MeetingEvent) {
    match event {
        MeetingEvent::Started {
            app: meeting,
            capture_only,
        } => crate::debug::record(
            app,
            LogEvent::MeetingStarted {
                app: meeting,
                capture_only,
            },
        ),
        MeetingEvent::CaptureOnlyCleared(meeting) => {
            crate::debug::record(app, LogEvent::MeetingCaptureOnlyCleared { app: meeting })
        }
        MeetingEvent::Ended(meeting) => {
            crate::debug::record(app, LogEvent::MeetingEnded { app: meeting })
        }
    }
}

/// 会議の開始を受けて、自動で録音を始めなかった理由を書く。
fn log_skipped(
    app: &AppHandle,
    meeting: MeetingApp,
    reason: AutoRecordSkipReason,
    diagnostic: Option<ErrorDiagnostic>,
) {
    crate::debug::record(
        app,
        LogEvent::MeetingAutoRecordSkipped {
            app: meeting,
            reason,
            diagnostic,
        },
    );
}

/// 前の録音の仕上げ中のため、会議の開始判定を保留したことを書く。
fn log_deferred(app: &AppHandle, meeting: MeetingApp) {
    crate::debug::record(app, LogEvent::MeetingAutoRecordDeferred { app: meeting });
}

/// 仕上げ中に保留していた会議の開始判定を取り消したことを書く（会議アプリと理由だけ）。
fn log_defer_cancelled(app: &AppHandle, meeting: MeetingApp, reason: DeferCancelReason) {
    crate::debug::record(
        app,
        LogEvent::MeetingAutoRecordDeferCancelled {
            app: meeting,
            reason,
        },
    );
}

/// 録音前の確認を取り下げたことを書く（確認の ID と理由だけ）。
fn log_confirm_withdrawn(app: &AppHandle, request_id: u64, reason: ConfirmWithdrawReason) {
    crate::debug::record(
        app,
        LogEvent::MeetingAutoRecordConfirmWithdrawn { request_id, reason },
    );
}

/// もう出していない確認や、会議が変わったあとの答えを捨てたことを書く（確認の ID と理由だけ）。
fn log_confirm_ignored(app: &AppHandle, request_id: u64, reason: ConfirmIgnoreReason) {
    crate::debug::record(
        app,
        LogEvent::MeetingAutoRecordConfirmIgnored { request_id, reason },
    );
}

/// 検出を調べる間隔。
pub(crate) fn poll_interval() -> Duration {
    #[cfg(feature = "e2e")]
    if let Some(interval) = crate::e2e::meeting_poll_interval() {
        return interval;
    }
    POLL_INTERVAL
}

/// 例: 「Google Meet 11/20 15:04」
pub fn note_title(meeting: MeetingApp) -> String {
    format!(
        "{} {}",
        meeting.label(),
        Local::now().format("%-m/%-d %H:%M")
    )
}

fn create_meeting_note(
    app: &AppHandle,
    meeting: MeetingApp,
) -> Result<Note, (String, ErrorDiagnostic)> {
    let state = app.state::<AppState>();
    let db = state.db();
    let note = db
        .create_note()
        .map_err(|e| (e.to_string(), ErrorDiagnostic::from_core(&e)))?;
    db.update_note(
        &note.id,
        &NotePatch {
            title: Some(note_title(meeting)),
            ..Default::default()
        },
    )
    .map_err(|e| (e.to_string(), ErrorDiagnostic::from_core(&e)))
}

/// 確定した会議の開始・終了を処理する。
pub(crate) async fn handle(app: &AppHandle, event: MeetingEvent) {
    handle_at(app, event, Moment::now()).await;
}

/// 時刻 `now` を指定して、確定した会議の開始・終了を処理する。
pub(crate) async fn handle_at(app: &AppHandle, event: MeetingEvent, now: Moment) {
    log_event(app, event);
    match event {
        MeetingEvent::Started {
            app: meeting,
            capture_only,
        } => {
            let current = CurrentMeeting {
                app: meeting,
                capture_only,
            };
            {
                let state = app.state::<MeetingState>();
                *state.current.lock().unwrap() = Some(current);
                if !capture_only {
                    state.clear_capture_suppression_for(meeting);
                }
            }
            cancel_deferred_start(app, DeferCancelReason::MeetingStarted);
            cancel_pending_confirm(app, ConfirmWithdrawReason::MeetingStarted);
            on_started(app, current, None, false, None, now).await;
        }
        MeetingEvent::CaptureOnlyCleared(meeting) => {
            let updated = {
                let state = app.state::<MeetingState>();
                let mut current = state.current.lock().unwrap();
                match current.as_mut() {
                    Some(active) if active.app == meeting && active.capture_only => {
                        active.capture_only = false;
                        Some(*active)
                    }
                    _ => None,
                }
            };
            let Some(updated) = updated else {
                return;
            };
            crate::background::clear_popup_capture_only(app, meeting.label());
            let pending = {
                let state = app.state::<MeetingState>();
                let mut slot = state.pending_start.lock().unwrap();
                if slot.is_some_and(|item| item.app == meeting) {
                    slot.take()
                } else {
                    None
                }
            };
            if let Some(pending) = pending {
                log_confirm_withdrawn(app, pending.id, ConfirmWithdrawReason::CaptureOnlyCleared);
                on_started(app, updated, Some(pending.id), true, None, now).await;
            }
        }
        MeetingEvent::Ended(meeting) => {
            {
                let state = app.state::<MeetingState>();
                let mut current = state.current.lock().unwrap();
                if current.is_some_and(|active| active.app == meeting) {
                    *current = None;
                }
                drop(current);
                state.clear_unobserved_capture_suppression(meeting);
            }
            cancel_deferred_start_for(app, meeting, DeferCancelReason::MeetingEnded);
            let cleared = {
                let state = app.state::<MeetingState>();
                let mut pending = state.pending_start.lock().unwrap();
                if pending.is_some_and(|item| item.app == meeting) {
                    pending.take()
                } else {
                    None
                }
            };
            if let Some(pending) = cleared {
                log_confirm_withdrawn(app, pending.id, ConfirmWithdrawReason::MeetingEnded);
                withdraw_confirm_start(app, pending.id);
            }
            on_ended(app, meeting).await;
        }
    }
}

/// 「会議の自動検出」をオンにした時点で会議中なら、その会議の録音を始める（録音セッションだけを根拠にした会議なら確認を出す）。
/// 録音を始める・確認を出すのは、会議の開始を検出したときと、このときだけ。利用者が録音を止めたあと、
/// または確認で「録音しない」を選んだ・閉じた・時間切れで取り下げたあとに、続いている会議を勝手に録音し直すことはしない。
async fn on_auto_record_enabled(app: &AppHandle) {
    let current = {
        let state = app.state::<MeetingState>();
        state.clear_capture_suppressions();
        let current = state.current.lock().unwrap();
        *current
    };
    crate::debug::record(
        app,
        LogEvent::MeetingAutoRecordEnabled {
            current_meeting: current.map(|meeting| meeting.app),
            capture_only: current.map(|meeting| meeting.capture_only),
        },
    );
    if let Some(meeting) = current {
        cancel_deferred_start(app, DeferCancelReason::AutoRecordEnabled);
        cancel_pending_confirm(app, ConfirmWithdrawReason::AutoRecordEnabled);
        on_started(app, meeting, None, false, None, Moment::now()).await;
    }
}

/// 前の録音の仕上げが終わったときに、仕上げ中へ保留していた会議がいまも続いていれば開始判定をやり直す。
async fn on_recording_finished_job(app: &AppHandle) {
    if app
        .try_state::<BackgroundState>()
        .is_some_and(|background| background.is_quitting())
    {
        cancel_deferred_start(app, DeferCancelReason::AppQuit);
        return;
    }
    let (target, cancelled) = {
        let state = app.state::<MeetingState>();
        let deferred = state.take_deferred_start();
        let current = *state.current.lock().unwrap_or_else(|err| err.into_inner());
        match (deferred, current) {
            (Some(deferred), Some(current)) if current.app == deferred.app => {
                let current = if deferred.confirmed {
                    CurrentMeeting {
                        app: current.app,
                        capture_only: false,
                    }
                } else {
                    current
                };
                (
                    Some((
                        current,
                        deferred.confirmed,
                        deferred.finishing_generation.wrapping_add(1),
                    )),
                    None,
                )
            }
            (Some(deferred), None) => (None, Some((deferred.app, DeferCancelReason::MeetingEnded))),
            (Some(deferred), Some(_)) => (
                None,
                Some((deferred.app, DeferCancelReason::MeetingStarted)),
            ),
            (None, _) => (None, None),
        }
    };
    if let Some((meeting, reason)) = cancelled {
        log_defer_cancelled(app, meeting, reason);
    }
    if let Some((current, confirmed, expected_generation)) = target {
        on_started(
            app,
            current,
            None,
            confirmed,
            Some(expected_generation),
            Moment::now(),
        )
        .await;
    }
}

async fn on_started(
    app: &AppHandle,
    current: CurrentMeeting,
    withdrawn_confirm: Option<u64>,
    confirmed: bool,
    expected_idle_generation: Option<u64>,
    now: Moment,
) {
    let meeting = current.app;
    let state = app.state::<AppState>();
    let enabled = crate::debug::load_settings(app, &state.db())
        .map(|s| s.auto_record_meetings)
        .unwrap_or(false);
    if !enabled {
        log_skipped(app, meeting, AutoRecordSkipReason::AutoRecordOff, None);
        if let Some(request_id) = withdrawn_confirm {
            withdraw_confirm_start(app, request_id);
        }
        return;
    }
    if app
        .try_state::<BackgroundState>()
        .is_some_and(|background| background.is_quitting())
    {
        log_skipped(app, meeting, AutoRecordSkipReason::AppQuit, None);
        if let Some(request_id) = withdrawn_confirm {
            withdraw_confirm_start(app, request_id);
        }
        return;
    }
    match app.state::<RecorderState>().activity().await {
        // 録音中・一時停止中（手動の録音を含む）は何もしない（MTG-013）
        RecordingActivity::Active
        | RecordingActivity::Finishing {
            allows_deferred_start: false,
            ..
        } => {
            log_skipped(app, meeting, AutoRecordSkipReason::AlreadyRecording, None);
            if let Some(request_id) = withdrawn_confirm {
                withdraw_confirm_start(app, request_id);
            }
            return;
        }
        // 保留した仕上げが終わったあとに別の録音が始まっていたときは、見送る（MTG-013・MTG-076）
        RecordingActivity::Finishing { .. } if expected_idle_generation.is_some() => {
            log_skipped(app, meeting, AutoRecordSkipReason::AlreadyRecording, None);
            if let Some(request_id) = withdrawn_confirm {
                withdraw_confirm_start(app, request_id);
            }
            return;
        }
        RecordingActivity::Idle { generation }
            if expected_idle_generation.is_some_and(|expected| expected != generation) =>
        {
            log_skipped(app, meeting, AutoRecordSkipReason::AlreadyRecording, None);
            if let Some(request_id) = withdrawn_confirm {
                withdraw_confirm_start(app, request_id);
            }
            return;
        }
        // 停止後の仕上げ中は、仕上げが終わってから開始の判定をやり直す（MTG-069・MTG-013）
        RecordingActivity::Finishing {
            generation,
            allows_deferred_start: true,
        } => {
            if let Some(request_id) = withdrawn_confirm {
                withdraw_confirm_start(app, request_id);
            }
            let meeting_state = app.state::<MeetingState>();
            if current.capture_only && !confirmed {
                if let Some(reason) = meeting_state.capture_confirm_suppression_reason(meeting) {
                    log_skipped(app, meeting, reason, None);
                    return;
                }
            }
            cancel_deferred_start(app, DeferCancelReason::MeetingStarted);
            log_deferred(app, meeting);
            meeting_state.set_deferred_start(DeferredStart {
                app: meeting,
                confirmed,
                finishing_generation: generation,
            });
            // 保留を書き込む直前に同じ世代の仕上げが終わっていたときは、取りこぼさないよう再判定を積む
            if !app
                .state::<RecorderState>()
                .is_finishing_generation(generation)
            {
                enqueue(app, Job::RecordingFinished);
            }
            return;
        }
        RecordingActivity::Idle { .. } => {}
    }
    if current.capture_only && !confirmed {
        if let Some(reason) = app
            .state::<MeetingState>()
            .capture_confirm_suppression_reason(meeting)
        {
            log_skipped(app, meeting, reason, None);
            return;
        }
    }
    let loaded = crate::debug::load_settings(app, &state.db());
    let settings = match loaded {
        Ok(settings) => settings,
        Err(err) => {
            log_skipped(
                app,
                meeting,
                AutoRecordSkipReason::StartFailed,
                Some(ErrorDiagnostic::from_core(&err)),
            );
            show_popup(
                app,
                PopupPayload::Error {
                    app: meeting.label().into(),
                    message: err.to_string(),
                },
            );
            return;
        }
    };
    if let Err(err) = settings.validate_transcription_target() {
        log_skipped(
            app,
            meeting,
            AutoRecordSkipReason::InvalidTranscriptionSettings,
            Some(ErrorDiagnostic::from_core(&err)),
        );
        show_popup(
            app,
            PopupPayload::Error {
                app: meeting.label().into(),
                message: format!(
                    "{} の設定を確認してください（{err}）",
                    settings.transcription_provider.label()
                ),
            },
        );
        return;
    }
    if let Err(err) = require_transcription_api_key(state.secrets.as_ref(), &settings) {
        log_skipped(
            app,
            meeting,
            AutoRecordSkipReason::NoApiKey,
            Some(ErrorDiagnostic::from_core(&err)),
        );
        show_popup(
            app,
            PopupPayload::Error {
                app: meeting.label().into(),
                message: format!(
                    "{} の API キーが設定されていないため、自動で録音できませんでした",
                    settings.transcription_provider.label()
                ),
            },
        );
        return;
    }

    if current.capture_only && !confirmed {
        ask_start_confirmation(app, meeting, now);
        return;
    }

    start_meeting_recording(app, meeting, withdrawn_confirm).await;
}

fn ask_start_confirmation(app: &AppHandle, meeting: MeetingApp, now: Moment) {
    let meeting_state = app.state::<MeetingState>();
    let request_id = meeting_state
        .next_confirm_id
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    *meeting_state.pending_start.lock().unwrap() = Some(PendingStart {
        id: request_id,
        app: meeting,
        asked_at: now,
    });
    crate::debug::record(
        app,
        LogEvent::MeetingAutoRecordConfirming {
            app: meeting,
            request_id,
        },
    );
    show_popup(
        app,
        PopupPayload::ConfirmStart {
            app: meeting.label().into(),
            request_id,
        },
    );
}

async fn on_answer_confirm(app: &AppHandle, request_id: u64, record: bool) {
    let pending = {
        let state = app.state::<MeetingState>();
        let mut slot = state.pending_start.lock().unwrap();
        if slot.is_some_and(|item| item.id == request_id) {
            slot.take()
        } else {
            None
        }
    };
    let Some(pending) = pending else {
        log_confirm_ignored(app, request_id, ConfirmIgnoreReason::StaleRequest);
        return;
    };
    if !record {
        app.state::<MeetingState>().suppress_capture_confirm(
            pending.app,
            true,
            AutoRecordSkipReason::ConfirmSuppressed,
        );
        log_skipped(app, pending.app, AutoRecordSkipReason::UserDeclined, None);
        withdraw_confirm_start(app, request_id);
        return;
    }
    if app.state::<MeetingState>().current_meeting() != Some(pending.app) {
        log_confirm_ignored(app, request_id, ConfirmIgnoreReason::MeetingChanged);
        withdraw_confirm_start(app, request_id);
        return;
    }
    on_started(
        app,
        CurrentMeeting {
            app: pending.app,
            capture_only: false,
        },
        Some(request_id),
        true,
        None,
        Moment::now(),
    )
    .await;
}

async fn start_meeting_recording(app: &AppHandle, meeting: MeetingApp, confirm_id: Option<u64>) {
    let state = app.state::<AppState>();
    let note = match create_meeting_note(app, meeting) {
        Ok(note) => note,
        Err((message, diagnostic)) => {
            log_skipped(
                app,
                meeting,
                AutoRecordSkipReason::NoteFailed,
                Some(diagnostic),
            );
            show_popup(
                app,
                PopupPayload::Error {
                    app: meeting.label().into(),
                    message,
                },
            );
            return;
        }
    };

    match start_for_note_detailed(app, note.id.clone(), Some(meeting)).await {
        Ok(_) => {
            crate::debug::record(
                app,
                LogEvent::MeetingAutoRecordStarted {
                    app: meeting,
                    note_id: SafeNoteId::from_raw(&note.id),
                },
            );
            // 画面の一覧には、録音を始められてから加える
            let _ = app.emit(EVENT_NOTE_CREATED, &note);
            let capture_only = app
                .state::<MeetingState>()
                .is_current_capture_only_for(meeting);
            show_popup(
                app,
                PopupPayload::Recording {
                    app: meeting.label().into(),
                    note_id: note.id,
                    title: note.title,
                    capture_only,
                },
            );
        }
        Err(failure) => {
            log_skipped(
                app,
                meeting,
                AutoRecordSkipReason::StartFailed,
                Some(failure.diagnostic),
            );
            // 録音できなかった会議の、タイトルだけの空のノートは残さない
            let deleted = state.db().delete_note(&note.id);
            match deleted {
                // 作ってから消すまでに、過去のノートの索引に入っていても、検索から外して消す
                Ok(()) => {
                    let _ = app.emit(EVENT_NOTE_DELETED, &note.id);
                    crate::companion::note_deleted(app, &note.id);
                }
                Err(delete_err) => eprintln!("空のノートを消せませんでした: {delete_err}"),
            }
            if app.state::<RecorderState>().busy_note_id().await.is_some() {
                if let Some(request_id) = confirm_id {
                    withdraw_confirm_start(app, request_id);
                }
                return;
            }
            show_popup(
                app,
                PopupPayload::Error {
                    app: meeting.label().into(),
                    message: failure.command.0,
                },
            );
        }
    }
}

async fn on_ended(app: &AppHandle, meeting: MeetingApp) {
    // 自動で始めた録音が続いているときだけ止める（手動で止めた・手動の録音は触らない）
    let taken = match app
        .state::<RecorderState>()
        .take_auto_for_meeting(meeting)
        .await
    {
        AutoTake::Taken(taken) => taken,
        AutoTake::NoAutoRecording => {
            crate::debug::record(
                app,
                LogEvent::MeetingAutoStopSkipped {
                    app: meeting,
                    reason: AutoStopSkipReason::NoAutoRecording,
                    recording: None,
                },
            );
            return;
        }
        AutoTake::OtherMeeting(auto) => {
            crate::debug::record(
                app,
                LogEvent::MeetingAutoStopSkipped {
                    app: meeting,
                    reason: AutoStopSkipReason::OtherMeeting,
                    recording: Some(auto),
                },
            );
            return;
        }
    };
    let note_id = taken.note_id().to_string();
    crate::debug::record(
        app,
        LogEvent::MeetingAutoStop {
            app: meeting,
            note_id: SafeNoteId::from_raw(&note_id),
        },
    );
    let title = app
        .state::<AppState>()
        .db()
        .get_note(&note_id)
        .map(|n| n.title)
        .unwrap_or_default();
    show_popup(
        app,
        PopupPayload::Finishing {
            app: meeting.label().into(),
            note_id: note_id.clone(),
            title: title.clone(),
        },
    );
    finish_stop(app, taken, StopReason::MeetingEnded, |stopped| {
        show_popup(
            app,
            PopupPayload::Stopped {
                app: meeting.label().into(),
                note_id: stopped.note_id.clone(),
                title: title.clone(),
            },
        );
    })
    .await;
}

/// 会議の検出の記録（デバッグ用のログの書き出しに入れる）。
pub fn export_record(app: &AppHandle) -> MeetingRecord {
    let own_exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    app.state::<MeetingState>()
        .record
        .lock()
        .unwrap()
        .export(&app.package_info().version.to_string(), own_exe.as_deref())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use kiroscribe_core::browser_signals::BrowserView;
    use kiroscribe_core::meetings::MicUser;
    use kiroscribe_core::mic_store;
    use serde_json::json;

    use super::*;

    fn at(ms: i64) -> Moment {
        Moment::simulated(ms, ms)
    }

    fn observation() -> Observation {
        Observation {
            mic_users: vec![MicUser {
                id: r"C:\Users\山田 太郎\AppData\Local\Google\Chrome\Application\chrome.exe".into(),
                in_use: true,
            }],
            ..Observation::default()
        }
    }

    fn store() -> MicStore {
        MicStore {
            opened: true,
            entries: vec![kiroscribe_core::mic_store::MicEntry {
                id: r"C:\Users\山田 太郎\AppData\Local\slack\app-4.53.292\slack.exe".into(),
                last_start: 134_402_000_000_000_000,
                last_stop: Some(134_402_100_000_000_000),
            }],
        }
    }

    /// マイクの許可の値は、ログに書くだけで、判定と理由には使わない。
    // [SEC-018]
    #[test]
    fn mic_consent_is_recorded_without_changing_the_judgement() {
        use kiroscribe_core::mic_store::ConsentToken;

        let observation = observation();
        let store = store();
        let tracker = MeetingTracker::default();
        let fields = |token: ConsentToken| {
            let consent = MicConsent {
                hkcu: token,
                hkcu_non_packaged: token,
                hklm: token,
                hklm_non_packaged: token,
            };
            let check = Check {
                observation: &observation,
                store: Some(&store),
                own_exe: None,
                tracker: &tracker,
                verbose: false,
                consent: Some(&consent),
                capture: None,
                changed: &[],
                changed_total: 0,
            };
            let mut fields = check_fields(&check, None);
            let written = fields.as_object_mut().unwrap().remove("micConsent");
            (fields, written.unwrap()["hkcu"].clone())
        };
        let (allowed, allow) = fields(ConsentToken::Allow);
        let (denied, deny) = fields(ConsentToken::Deny);
        assert_eq!((allow, deny), (json!("Allow"), json!("Deny")));
        assert_eq!(allowed["verdict"], "noMeetingTab");
        assert_eq!(allowed, denied);
    }

    /// ログに書く判定の様子: マイクを使っているアプリの名前、拡張機能の通知、判定と理由、段階、
    /// マイクの使用状況の記録（開けたか、会議アプリに見える記録の Stop の値と経過秒、名前の分類、置き場所の区分）、
    /// 開始の確定を待ち始めてからのミリ秒。窓やタブの題は入れない。
    /// 利用者の名前を含むフルパスは入れない。
    // [LOG-025][LOG-027][LOG-028][LOG-029][LOG-030][LOG-031]
    #[test]
    fn check_fields_tell_why_without_window_titles() {
        let observation = observation();
        let store = store();
        let tracker = MeetingTracker::default();
        let check = |verbose| Check {
            observation: &observation,
            store: Some(&store),
            own_exe: None,
            tracker: &tracker,
            verbose,
            consent: None,
            capture: None,
            changed: &[],
            changed_total: 0,
        };
        let normal = check_fields(
            &check(false),
            Some(kiroscribe_core::mic_store::filetime_to_unix_ms(
                134_402_160_000_000_000,
            )),
        );
        assert_eq!(normal["micInUse"], json!(["chrome.exe"]));
        assert_eq!(normal["browser"], Value::Null);
        assert_eq!(normal["verdict"], "noMeetingTab");
        assert_eq!(
            normal["why"],
            "ブラウザがマイクを使っているが、拡張機能の会議のタブが無い"
        );
        assert_eq!(normal["app"], Value::Null);
        assert_eq!(normal["phase"], "idle");
        assert_eq!(normal["micStore"]["opened"], true);
        assert_eq!(normal["micStore"]["entryCount"], 1);
        assert_eq!(normal["micStore"]["total"], 1);
        let slack = &normal["micStore"]["entries"][0];
        assert_eq!(slack["name"], "slack.exe");
        assert_eq!(
            (&slack["nameKind"], &slack["location"]),
            (&json!("exe"), &json!("AppDataLocal"))
        );
        assert_eq!(slack["stop"], "134402100000000000");
        assert_eq!(slack["sinceStopSec"], 6_000);
        assert_eq!(slack["inUse"], false);
        let text = normal.to_string();
        assert!(!text.contains("山田") && !text.contains("Gmail"), "{text}");

        let verbose = check_fields(&check(true), None);
        assert!(verbose.get("browserTitles").is_none(), "{verbose}");
        assert!(!verbose.to_string().contains("Gmail"), "{verbose}");
        assert!(verbose["micStore"]["entries"][0]
            .get("sinceStopSec")
            .is_none());
    }

    /// 開始の確定を待っている間は、待ち始めてからのミリ秒を書く。
    // [LOG-028]
    #[test]
    fn confirming_time_is_logged() {
        let meeting = Observation {
            mic_users: vec![MicUser {
                id: r"C:\x\zoom.exe".into(),
                in_use: true,
            }],
            ..Observation::default()
        };
        let mut tracker = MeetingTracker::default();
        tracker.observe(&meeting, None, 10_000);
        let check = Check {
            observation: &meeting,
            store: None,
            own_exe: None,
            tracker: &tracker,
            verbose: false,
            consent: None,
            capture: None,
            changed: &[],
            changed_total: 0,
        };
        let fields = check_fields(&check, Some(12_000));
        assert_eq!(
            (&fields["phase"], &fields["confirmingMs"]),
            (&json!("confirming"), &json!(2_000))
        );
        assert_eq!(
            fields["micStore"],
            Value::Null,
            "Windows 以外では、記録はない"
        );
        assert_eq!(fields["micConsent"], Value::Null);
        assert_eq!(fields["captureSessions"], Value::Null);
    }

    /// 判定の様子は、変わったときと、変わらなくても 60 秒（詳しい記録のときは 15 秒）ごとに書く。
    /// 調べるたびに変わる値（経過秒）だけが変わっても、書き直さない。
    // [LOG-005][LOG-032][LOG-042]
    #[test]
    fn check_log_writes_on_change_and_at_a_heartbeat() {
        let observation = observation();
        let store = store();
        let tracker = MeetingTracker::default();
        let check = |verbose| Check {
            observation: &observation,
            store: Some(&store),
            own_exe: None,
            tracker: &tracker,
            verbose,
            consent: None,
            capture: None,
            changed: &[],
            changed_total: 0,
        };
        let mut log = CheckLog::default();
        let first = log
            .next_value(&check(false), 1_000_000)
            .expect("最初は書く");
        assert_eq!(first["changed"], true);
        assert!(
            first["micStore"]["entries"].is_array(),
            "起動の最初は一覧を書く"
        );
        assert!(
            log.next_value(&check(false), 1_002_000).is_none(),
            "様子が同じなら書かない"
        );
        assert!(log.next_value(&check(false), 1_059_999).is_none());
        let beat = log
            .next_value(&check(false), 1_060_000)
            .expect("60 秒たったら書く");
        assert_eq!(beat["changed"], false);
        assert!(
            beat["micStore"].get("entries").is_none(),
            "中身が同じ定期の行には一覧を書かない"
        );
        assert_eq!(
            beat["micStore"]["entryCount"],
            first["micStore"]["entryCount"]
        );
        assert_eq!(beat["verdict"], first["verdict"]);

        let changed = Observation::default();
        let check2 = Check {
            observation: &changed,
            store: Some(&store),
            own_exe: None,
            tracker: &tracker,
            verbose: false,
            consent: None,
            capture: None,
            changed: &[],
            changed_total: 0,
        };
        let changed_line = log.next_value(&check2, 1_062_000).unwrap();
        assert_eq!(changed_line["changed"], true, "変わったらすぐ書く");
        assert!(
            changed_line["micStore"].get("entries").is_none(),
            "一覧の中身が同じなら、ほかの変化では一覧を書かない"
        );

        let mut verbose_log = CheckLog::default();
        verbose_log.next_value(&check(true), 0);
        assert!(verbose_log.next_value(&check(true), 14_999).is_none());
        assert!(
            verbose_log.next_value(&check(true), 15_000).is_some(),
            "詳しい記録のときは 15 秒ごと"
        );
    }

    /// 会議アプリに見える記録が多くても、ログのファイルに書いた行には、判定・理由・段階と、
    /// 記録を開けたか・記録の件数と、記録の名前と時刻が残る。
    // [LOG-030]
    #[test]
    fn a_check_with_many_entries_keeps_the_verdict_in_the_log_file() {
        use kiroscribe_core::debug_log::DebugLog;
        use kiroscribe_core::mic_store::MicEntry;

        let names = [
            "slack.exe",
            "ms-teams.exe",
            "zoom.exe",
            "discord.exe",
            "webexmta.exe",
            "chrome.exe",
            "msedge.exe",
        ];
        let mut entries: Vec<MicEntry> = (0..12)
            .map(|i| MicEntry {
                id: format!(
                    r"C:\Users\山田 太郎\AppData\Local\app{i}\{}",
                    names[i % names.len()]
                ),
                last_start: 134_402_000_000_000_000 + i as u64,
                last_stop: Some(134_402_100_000_000_000),
            })
            .collect();
        // 会議アプリに見えない記録も、件数には入る
        entries.push(MicEntry {
            id: r"C:\Program Files\Recorder\rec.exe".into(),
            last_start: 1,
            last_stop: Some(2),
        });
        let store = MicStore {
            opened: true,
            entries,
        };
        let observation = Observation {
            mic_users: vec![MicUser {
                id: r"C:\x\chrome.exe".into(),
                in_use: true,
            }],
            ..Observation::default()
        };
        let tracker = MeetingTracker::default();
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        for verbose in [false, true] {
            let check = Check {
                observation: &observation,
                store: Some(&store),
                own_exe: None,
                tracker: &tracker,
                verbose,
                consent: None,
                capture: None,
                changed: &[],
                changed_total: 0,
            };
            let payload = check_payload(
                &check,
                Some(at(kiroscribe_core::mic_store::filetime_to_unix_ms(
                    134_402_160_000_000_000,
                ))),
            );
            let fields = payload.as_value();
            assert!(
                fields["micStore"]["entries"].as_array().unwrap().len() >= 10,
                "{fields}"
            );
            log.record(LogEvent::MeetingCheck(payload));
        }

        let text = std::fs::read_to_string(&log.files()[0]).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        for line in &lines {
            let fields = &line["fields"];
            assert_eq!(fields["verdict"], "noMeetingTab", "{line}");
            assert_eq!(
                fields["why"],
                "ブラウザがマイクを使っているが、拡張機能の会議のタブが無い"
            );
            assert_eq!(fields["phase"], "idle");
            assert_eq!(fields["micStore"]["opened"], true);
            assert_eq!(fields["micStore"]["total"], 13);
            let entries = fields["micStore"]["entries"].as_array().unwrap();
            assert!(
                entries
                    .iter()
                    .any(|entry| entry["name"] == "discord.exe" && entry["start"].is_string()),
                "{}",
                fields["micStore"]["entries"]
            );
        }
        assert!(!text.contains("山田"), "{text}");
    }

    /// 差し替えた ConsentStore と録音中のプロセスは、meeting.check に出る。
    /// 判定は変えない。許可とセッションが同じあいだは、行を足さない。
    // [LOG-036][LOG-037]
    #[test]
    fn substituted_mic_usage_is_logged_without_changing_the_verdict() {
        use kiroscribe_core::mic_store::{
            capture_report, CaptureSample, ConsentToken, MicChanges, MicConsent, MicEntry, UsageLog,
        };

        let observation = observation();
        let voice = r"C:\Users\山田 太郎\AppData\Local\VoiceHost\voicehost.exe";
        let baseline = MicStore {
            opened: true,
            entries: vec![MicEntry {
                id: voice.into(),
                last_start: 1,
                last_stop: Some(2),
            }],
        };
        let current = MicStore {
            opened: true,
            entries: vec![MicEntry {
                id: voice.into(),
                last_start: 3,
                last_stop: Some(0),
            }],
        };
        let mut changes = MicChanges::default();
        changes.observe(&baseline);
        changes.observe(&current);
        let (changed_total, changed) = changes.changed_entries(&current);
        let consent = MicConsent {
            hkcu: ConsentToken::Allow,
            hkcu_non_packaged: ConsentToken::Deny,
            hklm: ConsentToken::Absent,
            hklm_non_packaged: ConsentToken::Unreadable,
        };
        let capture = capture_report(
            &[CaptureSample {
                process: r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe".into(),
                pid: Some(9),
                state: 1,
            }],
            false,
            false,
        );
        let tracker = MeetingTracker::default();
        let check = Check {
            observation: &observation,
            store: Some(&current),
            own_exe: None,
            tracker: &tracker,
            verbose: false,
            consent: Some(&consent),
            capture: Some(&capture),
            changed: &changed,
            changed_total,
        };
        let fields = check_fields(&check, None);
        assert_eq!(fields["verdict"], "noMeetingTab");
        assert_eq!(fields["micInUse"], json!(["chrome.exe"]));
        let usage = mic_store::usage_fields(UsageLog {
            store: Some(&current),
            now_ms: None,
            changed: &changed,
            changed_total,
            consent: Some(&consent),
            capture: Some(&capture),
        });
        assert_eq!(fields["micStore"], usage["micStore"]);
        assert_eq!(fields["micConsent"], usage["micConsent"]);
        assert_eq!(fields["captureSessions"], usage["captureSessions"]);
        assert_eq!(fields["micStore"]["changed"][0]["name"], "other");
        assert!(!fields.to_string().contains("voicehost"));
        assert_eq!(
            fields["captureSessions"]["sessions"][0]["name"],
            "discord.exe"
        );
        assert_eq!(fields["captureSessions"]["sessions"][0]["state"], "active");
        assert!(!fields.to_string().contains("山田"));

        let mut log = CheckLog::default();
        assert!(log.next_value(&check, 0).is_some());
        assert!(
            log.next_value(&check, 1_000).is_none(),
            "同じ許可とセッションでは行を足さない"
        );
        let capture_off = capture_report(
            &[CaptureSample {
                process: "Discord.exe".into(),
                pid: Some(9),
                state: 0,
            }],
            false,
            false,
        );
        let changed_capture = Check {
            capture: Some(&capture_off),
            ..check
        };
        assert_eq!(
            log.next_value(&changed_capture, 2_000).unwrap()["changed"],
            true,
            "セッションの状態が変わったときは書く"
        );
    }

    /// 読めなかった回と読み残した回は、直前に読み切れた結果で判定し、
    /// `captureSessions` にはその回に読んだ結果を書く。
    // [LOG-039]
    #[test]
    fn a_held_verdict_still_logs_the_current_capture_read() {
        use kiroscribe_core::meetings::{CaptureSignal, CaptureSnap};
        use kiroscribe_core::mic_store::{capture_report, capture_unavailable, CaptureSample};

        fn observed(signal: CaptureSignal) -> Observation {
            Observation {
                capture: Some(signal),
                ..Observation::default()
            }
        }
        fn check<'a>(
            observation: &'a Observation,
            tracker: &'a MeetingTracker,
            capture: &'a CaptureReport,
        ) -> Check<'a> {
            Check {
                observation,
                store: None,
                own_exe: None,
                tracker,
                verbose: false,
                consent: None,
                capture: Some(capture),
                changed: &[],
                changed_total: 0,
            }
        }

        let complete = observed(CaptureSignal {
            opened: true,
            complete: true,
            sessions: vec![CaptureSnap {
                name: "discord.exe".into(),
                state: "active".into(),
            }],
        });
        let complete_report = capture_report(
            &[CaptureSample {
                process: "Discord.exe".into(),
                pid: Some(9),
                state: 1,
            }],
            false,
            false,
        );
        let failed = (
            observed(CaptureSignal::failed()),
            capture_unavailable("com"),
        );
        let incomplete = (
            observed(CaptureSignal {
                opened: true,
                complete: false,
                sessions: Vec::new(),
            }),
            capture_report(&[], false, true),
        );

        for (observation, report) in [failed, incomplete] {
            let mut tracker = MeetingTracker::default();
            tracker.observe(&complete, None, 0);
            tracker.observe(&complete, None, 4_000);
            let mut log = CheckLog::default();
            let first = log
                .next_value(&check(&complete, &tracker, &complete_report), 4_000)
                .expect("最初は書く");
            assert_eq!(
                (&first["verdict"], &first["app"]),
                (&json!("captureSession"), &json!("discord"))
            );

            tracker.observe(&observation, None, 6_000);
            let line = log
                .next_value(&check(&observation, &tracker, &report), 6_000)
                .expect("読んだ結果が変わったら書く");
            assert_eq!(
                (&line["verdict"], &line["app"]),
                (&first["verdict"], &first["app"])
            );
            assert_eq!(
                line["captureSessions"],
                serde_json::to_value(&report).unwrap()
            );
            assert_ne!(line["captureSessions"], first["captureSessions"]);
        }
    }

    /// マイクの許可の値が変わったときは、次の定期の行を待たずに書く。判定は変わらない。
    // [LOG-036]
    #[test]
    fn a_changed_microphone_consent_is_logged_when_it_happens() {
        use kiroscribe_core::mic_store::{ConsentToken, MicConsent};

        let observation = observation();
        let tracker = MeetingTracker::default();
        let allowed = MicConsent {
            hkcu: ConsentToken::Allow,
            hkcu_non_packaged: ConsentToken::Allow,
            hklm: ConsentToken::Allow,
            hklm_non_packaged: ConsentToken::Allow,
        };
        let denied = MicConsent {
            hkcu: ConsentToken::Deny,
            hkcu_non_packaged: ConsentToken::Allow,
            hklm: ConsentToken::Allow,
            hklm_non_packaged: ConsentToken::Allow,
        };
        let check = Check {
            observation: &observation,
            store: None,
            own_exe: None,
            tracker: &tracker,
            verbose: false,
            consent: Some(&allowed),
            capture: None,
            changed: &[],
            changed_total: 0,
        };
        let mut log = CheckLog::default();
        let first = log.next_value(&check, 0).expect("最初は書く");
        assert!(log.next_value(&check, 2_000).is_none());
        let revoked = Check {
            consent: Some(&denied),
            ..check
        };
        let line = log
            .next_value(&revoked, 4_000)
            .expect("許可の値が変わったら書く");
        assert_eq!(line["changed"], true);
        assert_ne!(line["micConsent"], first["micConsent"]);
        assert_eq!(line["verdict"], first["verdict"]);
        assert!(log.next_value(&revoked, 6_000).is_none());
    }

    /// 会議アプリに見えない記録の Start・Stop が、件数を変えずに再び変わったとき、
    /// その時点で行を書く。同じ値のあいだは、次の定期の行まで行を足さない。
    /// 会議の検出の判定は変えない。
    // [LOG-034][LOG-043]
    #[test]
    fn a_later_non_meeting_mic_change_is_logged_when_it_happens() {
        use kiroscribe_core::mic_store::{MicChanges, MicEntry};

        fn voice_store(start: u64, stop: u64) -> MicStore {
            MicStore {
                opened: true,
                entries: vec![MicEntry {
                    id: r"C:\Program Files\VoiceHost\voicehost.exe".into(),
                    last_start: start,
                    last_stop: Some(stop),
                }],
            }
        }
        fn check<'a>(
            observation: &'a Observation,
            tracker: &'a MeetingTracker,
            store: &'a MicStore,
            changed: &'a [ChangedMic],
            total: usize,
        ) -> Check<'a> {
            Check {
                observation,
                store: Some(store),
                own_exe: None,
                tracker,
                verbose: false,
                consent: None,
                capture: None,
                changed,
                changed_total: total,
            }
        }

        let baseline = voice_store(10, 20);
        let once = voice_store(30, 40);
        let twice = voice_store(50, 0);
        let mut changes = MicChanges::default();
        changes.observe(&baseline);
        let (total0, changed0) = changes.changed_entries(&baseline);
        assert_eq!(total0, 0, "最初に読んだ記録は、変化にしない");

        let observation = observation();
        let tracker = MeetingTracker::default();
        let mut log = CheckLog::default();
        let first = log
            .next_value(
                &check(&observation, &tracker, &baseline, &changed0, total0),
                1_000,
            )
            .expect("最初は書く");
        assert_eq!(first["changed"], true);
        assert_eq!(first["verdict"], "noMeetingTab");
        assert!(first["micStore"].get("changed").is_none());
        assert!(
            log.next_value(
                &check(&observation, &tracker, &baseline, &changed0, total0),
                3_000,
            )
            .is_none(),
            "変化が無いときは行を足さない"
        );

        changes.observe(&once);
        let (total1, changed1) = changes.changed_entries(&once);
        assert_eq!(total1, 1);
        let opened = log
            .next_value(
                &check(&observation, &tracker, &once, &changed1, total1),
                5_000,
            )
            .expect("最初の変化は書く");
        assert_eq!(opened["changed"], true);
        assert_eq!(opened["micStore"]["changed"][0]["name"], "voicehost.exe");
        assert_eq!(opened["micStore"]["changed"][0]["start"], "30");
        assert!(
            log.next_value(
                &check(&observation, &tracker, &once, &changed1, total1),
                7_000,
            )
            .is_none(),
            "同じ一覧のあいだは行を足さない"
        );

        changes.observe(&twice);
        let (total2, changed2) = changes.changed_entries(&twice);
        assert_eq!(total2, 1, "2 回目も件数は 1 のまま");
        let again = log
            .next_value(
                &check(&observation, &tracker, &twice, &changed2, total2),
                9_000,
            )
            .expect("2 回目の変化は、その時点で書く");
        assert_eq!(again["changed"], true);
        assert_eq!(again["micStore"]["changed"][0]["start"], "50");
        assert_eq!(again["micStore"]["changed"][0]["stop"], "0");
        assert_eq!(again["micStore"]["changedTotal"], 1);
        assert_eq!(again["verdict"], first["verdict"]);
        assert_eq!(again["micInUse"], first["micInUse"]);
        assert!(
            log.next_value(
                &check(&observation, &tracker, &twice, &changed2, total2),
                11_000,
            )
            .is_none(),
            "同じ値のあいだは行を足さない"
        );

        // Start だけ、Stop だけが変わったときも書く
        for (at_ms, store) in [(13_000, voice_store(60, 0)), (15_000, voice_store(60, 70))] {
            changes.observe(&store);
            let (total, changed) = changes.changed_entries(&store);
            let line = log
                .next_value(
                    &check(&observation, &tracker, &store, &changed, total),
                    at_ms,
                )
                .expect("片方の値の変化も、その時点で書く");
            assert_eq!(line["changed"], true);
        }
    }

    fn local_millis(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> i64 {
        chrono::Local
            .with_ymd_and_hms(year, month, day, hour, min, sec)
            .single()
            .expect("ローカルの時刻")
            .timestamp_millis()
    }

    /// 一覧は、起動の最初・日付の変わり目・詳しい記録の開始・中身の変化のときだけ書く。
    /// 経過秒だけが進んでも書かない。判定の欄は、一覧の有無で変わらない。
    // [LOG-031][LOG-032][LOG-033]
    #[test]
    fn the_mic_list_is_written_only_when_it_is_needed() {
        fn check<'a>(
            verbose: bool,
            current: &'a MicStore,
            observation: &'a Observation,
            tracker: &'a MeetingTracker,
        ) -> Check<'a> {
            Check {
                observation,
                store: Some(current),
                own_exe: None,
                tracker,
                verbose,
                consent: None,
                capture: None,
                changed: &[],
                changed_total: 0,
            }
        }
        let observation = observation();
        let store = store();
        let tracker = MeetingTracker::default();
        let evening = local_millis(2026, 12, 3, 23, 59, 50);
        let mut log = CheckLog::default();
        let first = log
            .next_value(&check(false, &store, &observation, &tracker), evening)
            .expect("起動の最初");
        assert!(first["micStore"]["entries"].is_array());
        let entry = &first["micStore"]["entries"][0];
        assert_eq!(
            (&entry["name"], &entry["nameKind"], &entry["location"]),
            (&json!("slack.exe"), &json!("exe"), &json!("AppDataLocal"))
        );
        assert_eq!(
            (&entry["app"], &entry["browser"], &entry["inUse"]),
            (&json!("slackHuddle"), &json!(false), &json!(false))
        );
        assert_eq!(
            (&entry["start"], &entry["stop"]),
            (&json!("134402000000000000"), &json!("134402100000000000"))
        );
        assert_eq!(first["changed"], true);
        assert!(
            log.next_value(
                &check(false, &store, &observation, &tracker),
                evening + 5_000
            )
            .is_none(),
            "経過秒だけでは書かない"
        );

        let midnight = local_millis(2026, 12, 4, 0, 0, 10);
        assert!(
            midnight - evening < CHECK_HEARTBEAT_MS,
            "定期の間隔より短いこと"
        );
        let dated = log
            .next_value(&check(false, &store, &observation, &tracker), midnight)
            .expect("日付が変わったら書く");
        assert_eq!(dated["changed"], false);
        assert!(
            dated["micStore"]["entries"].is_array(),
            "日付の変わり目は一覧を書く"
        );
        assert_eq!(dated["verdict"], first["verdict"]);
        assert_eq!(dated["phase"], first["phase"]);

        let started = log
            .next_value(
                &check(true, &store, &observation, &tracker),
                midnight + 5_000,
            )
            .expect("詳しい記録を始めたら書く");
        assert_eq!(started["changed"], false);
        assert!(started["micStore"]["entries"].is_array());
        assert!(
            log.next_value(
                &check(true, &store, &observation, &tracker),
                midnight + 10_000
            )
            .is_none(),
            "詳しい記録の開始のあと、中身が同じなら足さない"
        );
        let verbose_at = midnight + 5_000;
        let verbose_beat = log
            .next_value(
                &check(true, &store, &observation, &tracker),
                verbose_at + CHECK_HEARTBEAT_VERBOSE_MS,
            )
            .expect("詳しい記録の定期");
        assert!(verbose_beat["micStore"].get("entries").is_none());

        let after_beat = verbose_at + CHECK_HEARTBEAT_VERBOSE_MS;
        assert!(
            log.next_value(
                &check(false, &store, &observation, &tracker),
                after_beat + 1_000
            )
            .is_none(),
            "詳しい記録を切っても、中身が同じならその場では書かない"
        );
        let again = log
            .next_value(
                &check(true, &store, &observation, &tracker),
                after_beat + 2_000,
            )
            .expect("詳しい記録を再び始めたら書く");
        assert!(again["micStore"]["entries"].is_array());

        let mut moved = store.clone();
        moved.entries[0].last_stop = Some(1);
        let edited = log
            .next_value(
                &check(true, &moved, &observation, &tracker),
                after_beat + 3_000,
            )
            .expect("一覧の中身が変わったら書く");
        assert_eq!(edited["changed"], true);
        assert!(edited["micStore"]["entries"].is_array());
        assert_eq!(edited["micStore"]["entries"][0]["stop"], "1");
        assert_eq!(edited["verdict"], first["verdict"]);
    }

    /// 一覧を省いても、会議の判定とその記録は変わらない。
    #[test]
    fn omitting_the_mic_list_does_not_change_the_meeting_verdict() {
        let observation = observation();
        let store = store();
        let run = |log_between: bool| {
            let mut tracker = MeetingTracker::default();
            let first = tracker.observe(&observation, None, 10_000);
            if log_between {
                let check = Check {
                    observation: &observation,
                    store: Some(&store),
                    own_exe: None,
                    tracker: &tracker,
                    verbose: false,
                    consent: None,
                    capture: None,
                    changed: &[],
                    changed_total: 0,
                };
                let mut log = CheckLog::default();
                let phase = tracker.phase();
                let line = log.next_value(&check, 10_000).expect("最初は書く");
                let full = check_fields(&check, Some(10_000));
                assert_eq!(line["verdict"], full["verdict"]);
                assert_eq!(line["why"], full["why"]);
                assert_eq!(line["phase"], full["phase"]);
                assert_eq!(line["micInUse"], full["micInUse"]);
                assert_eq!(tracker.phase(), phase);
            }
            (
                first,
                tracker.observe(&observation, None, 12_000),
                tracker.phase(),
            )
        };
        assert_eq!(run(false), run(true));
    }

    /// 一覧の記録の名前・置き場所・Start のいずれかが変わったときは、一覧を書く。
    // [LOG-033]
    #[test]
    fn the_mic_list_is_written_when_a_name_location_or_start_changes() {
        fn check<'a>(
            current: &'a MicStore,
            observation: &'a Observation,
            tracker: &'a MeetingTracker,
        ) -> Check<'a> {
            Check {
                observation,
                store: Some(current),
                own_exe: None,
                tracker,
                verbose: false,
                consent: None,
                capture: None,
                changed: &[],
                changed_total: 0,
            }
        }
        let observation = observation();
        let tracker = MeetingTracker::default();
        let mut current = store();
        let mut log = CheckLog::default();
        log.next_value(&check(&current, &observation, &tracker), 0)
            .expect("起動の最初");

        current.entries[0].id =
            r"C:\Users\山田 太郎\AppData\Local\slack\app-4.53.292\zoom.exe".into();
        let renamed = log
            .next_value(&check(&current, &observation, &tracker), 1_000)
            .expect("名前が変わったら書く");
        assert_eq!(renamed["micStore"]["entries"][0]["name"], "zoom.exe");

        current.entries[0].id = r"C:\Program Files\Zoom\zoom.exe".into();
        let moved = log
            .next_value(&check(&current, &observation, &tracker), 2_000)
            .expect("置き場所の区分が変わったら書く");
        assert_eq!(moved["micStore"]["entries"][0]["location"], "ProgramFiles");

        current.entries[0].last_start += 1;
        let restarted = log
            .next_value(&check(&current, &observation, &tracker), 3_000)
            .expect("Start が変わったら書く");
        assert_eq!(
            restarted["micStore"]["entries"][0]["start"],
            "134402000000000001"
        );
    }

    /// 値数の上限で行に残らない記録だけが変わっても、様子が変わったことにしない。
    // [LOG-042][LOG-063]
    #[test]
    fn a_change_in_a_value_dropped_by_the_budget_is_not_a_change() {
        use kiroscribe_core::mic_store::MicEntry;

        fn check<'a>(
            current: &'a MicStore,
            observation: &'a Observation,
            tracker: &'a MeetingTracker,
        ) -> Check<'a> {
            Check {
                observation,
                store: Some(current),
                own_exe: None,
                tracker,
                verbose: false,
                consent: None,
                capture: None,
                changed: &[],
                changed_total: 0,
            }
        }
        let observation = observation();
        let tracker = MeetingTracker::default();
        let mut current = MicStore {
            opened: true,
            entries: (0..200)
                .map(|i| MicEntry {
                    id: format!(r"C:\Program Files\Zoom\zoom-{i:03}.exe"),
                    last_start: 134_402_000_000_000_000,
                    last_stop: Some(134_402_100_000_000_000),
                })
                .collect(),
        };
        let mut log = CheckLog::default();
        let first = log
            .next_value(&check(&current, &observation, &tracker), 0)
            .expect("起動の最初");
        let kept = first["micStore"]["entries"].as_array().unwrap().len();
        assert!((1..200).contains(&kept), "上限で一部の記録が落ちる: {kept}");

        current.entries[199].last_stop = Some(1);
        assert!(
            log.next_value(&check(&current, &observation, &tracker), 1_000)
                .is_none(),
            "行に残らない記録の変化では書かない"
        );

        current.entries[0].last_stop = Some(1);
        let edited = log
            .next_value(&check(&current, &observation, &tracker), 2_000)
            .expect("行に残る記録が変わったら書く");
        assert_eq!(edited["changed"], true);
    }

    /// 一覧を除いた 1 行は、一覧を入れた行より小さく、2 KiB を超えない。
    // [LOG-030][LOG-031][LOG-032]
    #[test]
    fn a_line_without_the_mic_list_stays_small() {
        use kiroscribe_core::browser_signals::{
            BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView,
        };
        use kiroscribe_core::debug_log::DebugLog;
        use kiroscribe_core::mic_store::{
            capture_report, CaptureSample, ConsentToken, MicConsent, MicEntry,
        };
        use kiroscribe_core::slack_log::{SlackLineKind, SlackView};

        let names = [
            "slack.exe",
            "discord.exe",
            "zoom.exe",
            "chrome.exe",
            "ms-teams.exe",
        ];
        let mut entries: Vec<MicEntry> = (0..24)
            .map(|index| MicEntry {
                id: format!(
                    r"C:\Program Files\App{index}\{}",
                    names[index % names.len()]
                ),
                last_start: 134_402_000_000_000_000 + index as u64,
                last_stop: Some(134_402_100_000_000_000),
            })
            .collect();
        entries.push(MicEntry {
            id: r"C:\Program Files\VoiceHost\voicehost.exe".into(),
            last_start: 1,
            last_stop: Some(2),
        });
        let store = MicStore {
            opened: true,
            entries,
        };
        let mut observation = Observation {
            mic_users: vec![MicUser {
                id: r"C:\Program Files\Discord\Discord.exe".into(),
                in_use: true,
            }],
            slack: Some(
                SlackView::log_room(SlackLineKind::Join, "2026-12-04T00:00:00.000Z", true)
                    .with_huddle_state("STARTED"),
            ),
            browser: Some(BrowserView {
                processes: vec![BrowserProcessSnap {
                    exe: "chrome.exe".into(),
                    pid: 100,
                    started_at: "2026-12-04T00:00:00.000Z".into(),
                    ended: false,
                    hello_version: Some("0.5.6".into()),
                    tabs: vec![BrowserTabSnap {
                        tab_id: 1,
                        frames: vec![BrowserFrameSnap {
                            frame_id: 0,
                            host: "meet.google.com".into(),
                            mic_count: 1,
                            connection_count: 1,
                            notified_at_ms: 1_700_000_000_000,
                        }],
                    }],
                }],
            }),
            ..Observation::default()
        };
        observation.at_ms = 1_700_000_000_000;
        let consent = MicConsent {
            hkcu: ConsentToken::Allow,
            hkcu_non_packaged: ConsentToken::Deny,
            hklm: ConsentToken::Absent,
            hklm_non_packaged: ConsentToken::Unreadable,
        };
        let capture = capture_report(
            &[
                CaptureSample {
                    process: r"C:\Program Files\Discord\Discord.exe".into(),
                    pid: Some(9),
                    state: 1,
                },
                CaptureSample {
                    process: "audacity.exe".into(),
                    pid: Some(3),
                    state: 0,
                },
            ],
            false,
            false,
        );
        let tracker = MeetingTracker::default();
        let check = Check {
            observation: &observation,
            store: Some(&store),
            own_exe: None,
            tracker: &tracker,
            verbose: true,
            consent: Some(&consent),
            capture: Some(&capture),
            changed: &[],
            changed_total: 0,
        };
        let mut log = CheckLog::default();
        let now = local_millis(2026, 12, 4, 12, 0, 0);
        let full_payload = log.next(&check, at(now)).expect("起動の最初は一覧がある");
        let full = full_payload.as_value();
        assert!(full["micStore"]["entries"].as_array().unwrap().len() >= 24);
        assert_eq!(full["micStore"]["entryCount"], 24);
        assert_eq!(full["micStore"]["total"], 25);
        let summary_payload = log
            .next(&check, at(now + CHECK_HEARTBEAT_VERBOSE_MS))
            .expect("詳しい記録の定期");
        let summary = summary_payload.as_value();
        assert!(summary["micStore"].get("entries").is_none());
        assert_eq!(summary["micStore"]["entryCount"], 24);
        assert_eq!(summary["verdict"], full["verdict"]);
        assert_eq!(summary["phase"], full["phase"]);

        let line_len = |payload: &MeetingCheckPayload| {
            let dir = tempfile::tempdir().unwrap();
            let written = DebugLog::open(dir.path()).unwrap();
            written.record(LogEvent::MeetingCheck(payload.clone()));
            let text = std::fs::read_to_string(written.files()[0].clone()).unwrap();
            text.lines().next().unwrap().len()
        };
        let full_bytes = line_len(&full_payload);
        let summary_bytes = line_len(&summary_payload);
        assert!(
            summary_bytes < 2 * 1024,
            "一覧を除いた行は {summary_bytes} バイト（一覧ありは {full_bytes} バイト）"
        );
        assert!(
            full_bytes > summary_bytes + 2 * 1024,
            "一覧が行の大半であること（要約 {summary_bytes}、一覧あり {full_bytes}）"
        );
    }

    /// ブラウザの会議のあいだ、拡張機能の通知の時刻だけが進んでも、変化の行は続かない。
    /// 通知の時刻は行には残る。ホストが変わったときは、その時点で書く。
    // [LOG-026][LOG-042]
    #[test]
    fn a_browser_notification_time_does_not_keep_writing_changed_lines() {
        use kiroscribe_core::browser_signals::{
            BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap,
        };

        fn meeting(notified_at_ms: i64) -> Observation {
            Observation {
                at_ms: notified_at_ms,
                mic_users: vec![MicUser {
                    id: r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(),
                    in_use: true,
                }],
                browser: Some(BrowserView {
                    processes: vec![BrowserProcessSnap {
                        exe: "chrome.exe".into(),
                        pid: 100,
                        started_at: "2026-12-04T00:00:00.000Z".into(),
                        ended: false,
                        hello_version: Some("0.5.6".into()),
                        tabs: vec![BrowserTabSnap {
                            tab_id: 1,
                            frames: vec![BrowserFrameSnap {
                                frame_id: 0,
                                host: "meet.google.com".into(),
                                mic_count: 1,
                                connection_count: 1,
                                notified_at_ms,
                            }],
                        }],
                    }],
                }),
                ..Observation::default()
            }
        }
        fn check<'a>(observation: &'a Observation, tracker: &'a MeetingTracker) -> Check<'a> {
            Check {
                observation,
                store: None,
                own_exe: None,
                tracker,
                verbose: false,
                consent: None,
                capture: None,
                changed: &[],
                changed_total: 0,
            }
        }

        let tracker = MeetingTracker::default();
        let mut log = CheckLog::default();
        let start = 1_700_000_000_000;
        let first_obs = meeting(start);
        let first = log
            .next_value(&check(&first_obs, &tracker), start)
            .expect("起動の最初");
        assert_eq!(first["changed"], true);
        assert_eq!(
            first["browser"]["processes"][0]["tabs"][0]["frames"][0]["notifiedAtMs"],
            start
        );

        let later = start + 5_000;
        let later_obs = meeting(later);
        assert!(
            log.next_value(&check(&later_obs, &tracker), later)
                .is_none(),
            "通知の時刻だけでは書かない"
        );

        let beat_at = start + CHECK_HEARTBEAT_MS;
        let beat_obs = meeting(beat_at);
        let beat = log
            .next_value(&check(&beat_obs, &tracker), beat_at)
            .expect("60 秒の定期");
        assert_eq!(beat["changed"], false);
        assert_eq!(
            beat["browser"]["processes"][0]["tabs"][0]["frames"][0]["notifiedAtMs"],
            beat_at
        );

        let mut moved = meeting(beat_at);
        moved.browser.as_mut().unwrap().processes[0].tabs[0].frames[0].host =
            "teams.microsoft.com".into();
        let edited = log
            .next_value(&check(&moved, &tracker), beat_at + 1_000)
            .expect("ホストが変わったら書く");
        assert_eq!(edited["changed"], true);
    }

    /// 録音セッション確認の抑止は、20 秒未満の非 Active や時刻の飛び（Active 継続）で維持され、
    /// 20 秒以上の非 Active・自動検出オフ・終了処理で片づく。
    // [MTG-078]
    #[test]
    fn capture_suppression_tracks_grace_timeout_and_cleanup() {
        let mut sup = CaptureSuppression::default();
        // 観測で Discord が Active → 抑止
        assert!(sup
            .observe(&[MeetingApp::Discord], at(0), 20_000)
            .is_empty());
        assert!(sup
            .observe(&[MeetingApp::Discord], at(4_000), 20_000)
            .is_empty());
        sup.suppress(
            MeetingApp::Discord,
            true,
            AutoRecordSkipReason::ConfirmSuppressed,
        );
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_some());
        assert_eq!(
            sup.suppressed_reason(MeetingApp::Discord),
            Some(AutoRecordSkipReason::ConfirmSuppressed)
        );

        // Active のまま時刻が 20 秒以上飛んでも抑止は維持される
        assert!(sup
            .observe(&[MeetingApp::Discord], at(40_000), 20_000)
            .is_empty());
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_some());

        // 20 秒未満の非 Active で Active に戻れば同一セッションのまま維持される
        assert!(sup.observe(&[], at(42_000), 20_000).is_empty());
        assert!(sup
            .observe(&[MeetingApp::Discord], at(58_000), 20_000)
            .is_empty());
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_some());

        // 非 Active が 20 秒以上続いたら抑止の解除対象を返す（別アプリには影響しない）
        assert!(sup
            .observe(&[MeetingApp::Teams], at(60_000), 20_000)
            .is_empty());
        assert!(sup.suppressed_reason(MeetingApp::Teams).is_none());
        let expired = sup.observe(&[MeetingApp::Teams], at(78_000), 20_000);
        assert_eq!(expired, vec![(MeetingApp::Discord, 1)]);
        sup.expire(MeetingApp::Discord, 1);
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_none());

        // 再び Discord が Active になっても新しいセッション番号になり、古い解除では消えない
        assert!(sup
            .observe(&[MeetingApp::Discord], at(80_000), 20_000)
            .is_empty());
        sup.suppress(
            MeetingApp::Discord,
            true,
            AutoRecordSkipReason::ConfirmTimedOut,
        );
        sup.expire(MeetingApp::Discord, 1);
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_some());
        assert_eq!(
            sup.suppressed_reason(MeetingApp::Discord),
            Some(AutoRecordSkipReason::ConfirmTimedOut)
        );

        // 自動検出オフは抑止だけを片づけ、進行中の live セッションは残す
        sup.clear_suppressed();
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_none());
        sup.suppress(
            MeetingApp::Discord,
            true,
            AutoRecordSkipReason::ConfirmSuppressed,
        );
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_some());

        // 終了処理は抑止と live セッションの両方を片づける
        sup.clear_all();
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_none());
        sup.suppress(
            MeetingApp::Discord,
            true,
            AutoRecordSkipReason::ConfirmSuppressed,
        );
        assert!(sup.suppressed_reason(MeetingApp::Discord).is_none());
    }

    /// 録音前の確認は、確認を出してから 60 秒たった時点で期限切れになり、
    /// 時計が戻っても確認を出した時点を基準にする。
    /// 60 秒の時間切れによる取り下げは、ポップアップの閉鎖と同じく同じ会議の再確認を抑止する対象に含める。
    // [POP-024][POP-029][MTG-074][MTG-078]
    #[test]
    fn pending_start_expires_at_sixty_seconds_and_suppresses_reconfirm() {
        let pending = PendingStart {
            id: 1,
            app: MeetingApp::Discord,
            asked_at: at(10_000),
        };
        assert!(!pending.is_expired(at(10_000)));
        assert!(!pending.is_expired(at(10_000 + CONFIRM_TIMEOUT_MS - 1)));
        assert!(pending.is_expired(at(10_000 + CONFIRM_TIMEOUT_MS)));
        assert!(pending.is_expired(at(10_000 + CONFIRM_TIMEOUT_MS + 5_000)));

        // 確認を出した直後に時計が 91 秒戻る。
        let state = MeetingState::default();
        *state.pending_start.lock().unwrap() = Some(PendingStart {
            id: 2,
            app: MeetingApp::Discord,
            asked_at: at(100_000),
        });
        assert_eq!(
            state.expired_pending_confirm_id(Moment::simulated(9_000, 100_000)),
            None,
            "時刻の巻き戻り直後は期限切れにしない"
        );
        assert_eq!(
            state
                .pending_start
                .lock()
                .unwrap()
                .map(|p| p.asked_at.wall_ms),
            Some(100_000)
        );
        assert_eq!(
            state.expired_pending_confirm_id(Moment::simulated(
                9_000 + CONFIRM_TIMEOUT_MS - 1,
                100_000 + CONFIRM_TIMEOUT_MS - 1
            )),
            None
        );
        assert_eq!(
            state.expired_pending_confirm_id(Moment::simulated(
                9_000 + CONFIRM_TIMEOUT_MS,
                100_000 + CONFIRM_TIMEOUT_MS
            )),
            Some(2)
        );

        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::Timeout),
            Some(AutoRecordSkipReason::ConfirmTimedOut)
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::PopupClosed),
            Some(AutoRecordSkipReason::ConfirmSuppressed)
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::WindowClosed),
            Some(AutoRecordSkipReason::ConfirmSuppressed)
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::WindowDestroyed),
            Some(AutoRecordSkipReason::ConfirmSuppressed)
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::MeetingEnded),
            None
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::AutoRecordOff),
            None
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::CaptureOnlyCleared),
            None
        );
        assert_eq!(
            suppression_skip_reason(ConfirmWithdrawReason::ManualRecordingStarted),
            None
        );
    }

    // [MTG-078][MTG-080]
    #[test]
    fn rollback_allows_the_next_discord_call() {
        let app = MeetingApp::Discord;
        for (rollback, next) in [(30_000, 140_000), (600_000, 300_000)] {
            let mut sup = CaptureSuppression::default();
            sup.observe(&[app], at(100_000), 20_000);
            sup.suppress(app, true, AutoRecordSkipReason::ConfirmSuppressed);
            assert!(sup.observe(&[], at(101_000), 20_000).is_empty());
            assert!(sup
                .observe(&[], Moment::simulated(101_000 - rollback, 101_000), 20_000)
                .is_empty());
            let expired = sup.observe(&[], Moment::simulated(120_000 - rollback, 120_000), 20_000);
            assert_eq!(expired, vec![(app, 1)]);
            sup.expire(app, 1);
            sup.observe(&[app], Moment::simulated(next - rollback, next), 20_000);
            assert!(sup.suppressed_reason(app).is_none());
        }
    }

    // [MTG-078]
    #[test]
    fn capture_returning_at_the_grace_limit_expires_suppression() {
        let app = MeetingApp::Discord;
        let mut sup = CaptureSuppression::default();
        sup.observe(&[app], at(100_000), 20_000);
        sup.suppress(app, true, AutoRecordSkipReason::ConfirmSuppressed);
        assert!(sup.observe(&[], at(118_000), 20_000).is_empty());
        assert_eq!(sup.observe(&[app], at(120_000), 20_000), vec![(app, 1)]);
        sup.expire(app, 1);
        assert!(sup.suppressed_reason(app).is_none());
    }

    // [MTG-080]
    #[test]
    fn rollback_keeps_a_declined_call_suppressed() {
        let app = MeetingApp::Discord;
        let mut sup = CaptureSuppression::default();
        sup.observe(&[app], at(100_000), 20_000);
        sup.suppress(app, true, AutoRecordSkipReason::ConfirmSuppressed);
        for (now, elapsed) in [(110_000, 110_000), (80_000, 110_000), (120_000, 150_000)] {
            assert!(sup
                .observe(&[app], Moment::simulated(now, elapsed), 20_000)
                .is_empty());
            assert!(sup.suppressed_reason(app).is_some());
        }
        assert!(sup
            .observe(&[], Moment::simulated(135_000, 165_000), 20_000)
            .is_empty());
        assert!(sup
            .observe(&[], Moment::simulated(130_000, 165_000), 20_000)
            .is_empty());
        assert!(sup
            .observe(&[app], Moment::simulated(134_999, 169_999), 20_000)
            .is_empty());
        assert!(sup.suppressed_reason(app).is_some());
    }

    // [LOG-005]
    #[test]
    fn rollback_preserves_the_log_interval() {
        let observation = observation();
        let tracker = MeetingTracker::default();
        for (verbose, interval) in [(false, 60_000), (true, 15_000)] {
            let check = Check {
                observation: &observation,
                store: None,
                own_exe: None,
                tracker: &tracker,
                verbose,
                consent: None,
                capture: None,
                changed: &[],
                changed_total: 0,
            };
            let mut log = CheckLog::default();
            let start = local_millis(2026, 12, 4, 12, 0, 0);
            assert!(log.next(&check, at(start)).is_some());
            assert!(log.next(&check, at(start + 10_000)).is_none());
            let shifted = start - 600_000;
            assert!(log
                .next(&check, Moment::simulated(shifted + 10_000, start + 10_000))
                .is_none());
            assert!(log
                .next(
                    &check,
                    Moment::simulated(shifted + interval - 1, start + interval - 1)
                )
                .is_none());
            assert!(log
                .next(
                    &check,
                    Moment::simulated(shifted + interval, start + interval)
                )
                .is_some());
        }
    }
}
