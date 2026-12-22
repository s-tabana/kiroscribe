//! 録音の状態管理と、画面へのイベント通知。

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use kiroscribe_core::audio::capture::{self, AudioDevice};
use kiroscribe_core::debug_log::{
    safe_language, safe_transcription_model_for, ActiveWorkKind, ConfirmWithdrawReason,
    DeferCancelReason, LogEvent, RecordingStartOp, SafeNoteId, StopReasonKind, StreamRebuildReason,
};
use kiroscribe_core::error::{AudioErrorKind, ErrorDiagnostic, ErrorKind};
use kiroscribe_core::meetings::MeetingApp;
use kiroscribe_core::recorder::{
    RecorderSink, RecordingErrorKind, RecordingErrorReport, TranscriptObservation,
    TranscriptionAttemptFailure, TranscriptionAttemptSuccess,
};
use kiroscribe_core::recording_check::{
    CheckAction, RecordingCheck, RecordingTime, Signals, Silence,
};
use kiroscribe_core::secrets::{require_api_key, require_transcription_api_key, Provider};
use kiroscribe_core::session::{RecordingSession, SessionOptions};
use kiroscribe_core::time::{now_ms, Moment};
use kiroscribe_core::transcribe::OpenAiTranscriber;
use kiroscribe_core::transcript::{Segment, Speaker, TranscriptBreak};
use serde::Serialize;
use tauri::{Emitter, Manager, State};

use crate::background::{
    popup_recording_stopped, recording_changed, show_popup, BackgroundState, PopupPayload,
    MAIN_LABEL, POPUP_LABEL,
};
use crate::companion::live::LiveCompanion;
use crate::error::{CmdResult, CommandError};
use crate::runtime::{AppHandle, Runtime};
use crate::state::AppState;

pub const EVENT_STATUS: &str = "recording-status";
pub const EVENT_SEGMENT: &str = "transcript-segment";
pub const EVENT_LEVEL: &str = "audio-level";
pub const EVENT_ERROR: &str = "recording-error";
pub const EVENT_BREAK: &str = "transcript-break";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordingState {
    Idle,
    Recording,
    Paused,
    /// 停止後、残りの文字起こしを待っている
    Finishing,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingStatus {
    pub note_id: Option<String>,
    pub state: RecordingState,
    /// 一時停止を除いた録音時間のうち、`running_since` より前の分
    pub elapsed_ms: i64,
    /// 現在録音中ならその区間の開始時刻。画面側で経過時間を足す
    pub running_since: Option<i64>,
    pub sources: Vec<Speaker>,
}

impl RecordingStatus {
    fn idle() -> Self {
        Self {
            note_id: None,
            state: RecordingState::Idle,
            elapsed_ms: 0,
            running_since: None,
            sources: Vec::new(),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct LevelEvent {
    speaker: Speaker,
    level: f32,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorEvent {
    note_id: String,
    message: String,
}

struct ActiveRecording {
    note_id: String,
    session: RecordingSession,
    time: RecordingTime,
    /// 全ウィンドウに最後に通知した録音の起点。個別の状態取得では変更しない。
    notified_since: Option<i64>,
    /// 会議の自動検出で始めた録音なら、その会議アプリ
    auto: Option<MeetingApp>,
    /// 最後の発話からの経過時間（録音の開始・再開も発話として数える）
    silence: Arc<Mutex<Silence>>,
    /// 長い録音で、会議が続いているかを確かめる状態
    check: RecordingCheck,
    /// 文字起こしの回数と時間（デバッグ用のログに書く）
    stats: Arc<TranscriptionStats>,
    /// 文字起こしのあるノートで始めた録音なら、そのときに足した区切りの ID
    resumed_break: Option<i64>,
    /// 録音中・仕上げ中に API キーの誤り（HTTP 401・403）が起きたときの通知文
    auth_error: Arc<Mutex<Option<String>>>,
    companion: Arc<LiveCompanion>,
    /// 録音中の区分をパニック記録用に保持するガード
    work_guard: Option<crate::lifecycle::ActiveWorkGuard>,
    /// マイクを開き直せなかった経路を、テストから同じ受け口で起こす
    #[cfg(all(test, feature = "e2e"))]
    sink: Arc<TauriSink>,
}

impl ActiveRecording {
    /// `note_id` の録音で、照合用の期限が `deadline` の確認を、いま出しているか。
    fn asks(&self, note_id: &str, deadline: i64) -> bool {
        self.note_id == note_id && self.check.deadline() == Some(deadline)
    }

    fn status(&mut self) -> RecordingStatus {
        self.snapshot(Moment::now())
    }

    fn status_for_event(&mut self, now: Moment) -> RecordingStatus {
        let status = self.snapshot(now);
        self.notified_since = status.running_since;
        status
    }

    // 時計の読み取りと丸めによる差だけなら、直近の通知と同じ起点を使う。
    fn running_since(&self, now: Moment) -> Option<i64> {
        let since = self.time.running_since(now)?;
        Some(
            self.notified_since
                .filter(|old| old.abs_diff(since) <= 16)
                .unwrap_or(since),
        )
    }

    fn snapshot(&self, now: Moment) -> RecordingStatus {
        RecordingStatus {
            note_id: Some(self.note_id.clone()),
            state: if self.session.is_paused() {
                RecordingState::Paused
            } else {
                RecordingState::Recording
            },
            elapsed_ms: self.time.elapsed_before_ms,
            running_since: self.running_since(now),
            sources: self.session.sources().to_vec(),
        }
    }
}

/// 仕上げ中の録音。
struct FinishingRecording {
    note_id: String,
    /// この停止の仕上げが終わったあと、仕上げ中に保留した会議の開始判定を行ってよいか。
    allows_deferred_start: bool,
    /// 仕上げ中の録音と `TauriSink` を一意に結びつける共有枠（同じノートの別録音と取り違えない）。
    auth_error: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct FinishingState {
    current: Option<FinishingRecording>,
    /// 録音の開始・仕上げ完了のたびに 1 増やす世代番号（開始判定の保留と完了通知・新規録音の競合を防ぐ）。
    generation: u64,
}

/// 録音の現在の活動状態（会議の自動検出が、見送りか仕上げ待ちかを決めるために使う）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordingActivity {
    Idle {
        generation: u64,
    },
    /// 録音中または一時停止中
    Active,
    /// 停止後の文字起こしを仕上げ中
    Finishing {
        generation: u64,
        allows_deferred_start: bool,
    },
}

/// 同時に録音できるのは 1 ノートだけ。
pub struct RecorderState {
    #[cfg(all(test, feature = "e2e"))]
    pub(crate) status_time: Mutex<Option<Moment>>,
    active: tokio::sync::Mutex<Option<ActiveRecording>>,
    finishing: Mutex<FinishingState>,
    /// 仕上げ中かどうかを通知するチャネル（`true` が仕上げ中、`false` が完了済み）。
    finishing_tx: tokio::sync::watch::Sender<bool>,
}

impl Default for RecorderState {
    fn default() -> Self {
        let (finishing_tx, _) = tokio::sync::watch::channel(false);
        Self {
            #[cfg(all(test, feature = "e2e"))]
            status_time: Mutex::new(None),
            active: tokio::sync::Mutex::new(None),
            finishing: Mutex::new(FinishingState::default()),
            finishing_tx,
        }
    }
}

/// 確かめた結果（[`RecorderState::check`]）。
pub struct CheckStep {
    pub note_id: String,
    pub auto: Option<MeetingApp>,
    pub action: CheckAction,
    /// 回答の照合にだけ使う期限。現在の PC の時刻から残り時間を求めない。
    pub deadline: Option<i64>,
}

/// 確認への答えを受け付けた結果（[`RecorderState::keep`]・[`RecorderState::take_for_answer`]）。
pub enum Answer<T> {
    /// その確認を出している録音に、答えを当てはめた
    Applied(T),
    /// その確認はもう有効でない。`note_busy` は、そのノートがいまも録音中・仕上げ中か
    Stale { note_busy: bool },
}

impl RecorderState {
    pub(crate) async fn with_companion<T>(&self, f: impl FnOnce(Option<&LiveCompanion>) -> T) -> T {
        let active = self.active.lock().await;
        f(active
            .as_ref()
            .map(|recording| recording.companion.as_ref()))
    }

    /// 録音中（または仕上げ中）のノート ID。
    pub async fn busy_note_id(&self) -> Option<String> {
        let active = self.active.lock().await;
        if let Some(active) = active.as_ref() {
            return Some(active.note_id.clone());
        }
        self.finishing
            .lock()
            .unwrap()
            .current
            .as_ref()
            .map(|finishing| finishing.note_id.clone())
    }

    /// 録音の現在の活動状態（録音・一時停止中、仕上げ中、待機中）と世代番号。
    pub(crate) async fn activity(&self) -> RecordingActivity {
        let active = self.active.lock().await;
        if active.is_some() {
            return RecordingActivity::Active;
        }
        let finishing = self.finishing.lock().unwrap();
        match finishing.current.as_ref() {
            Some(current) => RecordingActivity::Finishing {
                generation: finishing.generation,
                allows_deferred_start: current.allows_deferred_start,
            },
            None => RecordingActivity::Idle {
                generation: finishing.generation,
            },
        }
    }

    /// いまも世代 `generation` の仕上げが続いているか。
    pub(crate) fn is_finishing_generation(&self, generation: u64) -> bool {
        let finishing = self.finishing.lock().unwrap();
        finishing.current.is_some() && finishing.generation == generation
    }

    /// 仕上げ中なら、完了するまで待つ。仕上げ中でなければすぐ戻る。
    pub(crate) async fn wait_until_finished(&self) {
        let mut rx = self.finishing_tx.subscribe();
        let _ = rx.wait_for(|&finishing| !finishing).await;
    }

    /// 長い録音で、会議が続いているかを確かめる（数秒ごとに呼ぶ）。確認を出す・止める・取り下げるときだけ、
    /// 録音のロックを持ったまま `on_step` を呼ぶ（その間に、録音が止まったり、答えが届いたりしないように）。
    /// 止めるときは、同じロックの中で録音を取り出して返す（仕上げは [`finish_stop`] で行う）。
    pub(crate) async fn check(
        &self,
        meeting_detected: bool,
        clock: impl FnOnce() -> Moment,
        on_step: impl FnOnce(&CheckStep),
        app: &AppHandle,
    ) -> Option<(CheckStep, Option<TakenRecording>)> {
        let (step, mut taken) = {
            let mut active = self.active.lock().await;
            let recording = active.as_mut()?;
            // 発話や一時停止の更新後に、録音と無音の判定に使う時刻を一度だけ取得する。
            let (now_ms, quiet_ms) = {
                let silence = recording.silence.lock().unwrap();
                let now = clock();
                (now, silence.quiet_ms(now))
            };
            let signals = Signals {
                elapsed_ms: recording.time.elapsed_ms(now_ms),
                paused: recording.session.is_paused(),
                meeting_detected,
                quiet_ms,
            };
            let action = recording.check.tick(&signals, now_ms);
            let status = (!signals.paused
                && !matches!(action, Some(CheckAction::Stop(_)))
                && recording.running_since(now_ms) != recording.notified_since)
                .then(|| recording.status_for_event(now_ms));
            let step = action.map(|action| CheckStep {
                note_id: recording.note_id.clone(),
                auto: recording.auto,
                action,
                deadline: recording.check.deadline(),
            });
            let taken = matches!(action, Some(CheckAction::Stop(_)))
                .then(|| self.take(&mut active, StopReason::CheckUnanswered))
                .flatten();
            if let Some(step) = &step {
                on_step(step);
            }
            if let Some(status) = status {
                emit_status_event(app, &status);
            }
            (step, taken)
        };
        let step = step?;
        if let Some(taken) = taken.as_mut() {
            taken.sync_companion_window();
        }
        Some((step, taken))
    }

    /// 確認に「続ける」と答えた。`deadline` は、回答の照合用の期限。
    /// その確認をいま出している録音なら、30 分後まで確かめないようにし、録音のロックを持ったまま `on_kept` を呼ぶ。
    pub(crate) async fn keep(
        &self,
        note_id: &str,
        deadline: i64,
        on_kept: impl FnOnce(Option<MeetingApp>),
    ) -> Answer<()> {
        let mut active = self.active.lock().await;
        match active
            .as_mut()
            .filter(|recording| recording.asks(note_id, deadline))
        {
            Some(recording) => {
                let elapsed = recording.time.elapsed_ms(Moment::now());
                recording.check.keep(elapsed);
                on_kept(recording.auto);
                Answer::Applied(())
            }
            None => Answer::Stale {
                note_busy: self.busy_with(&active, note_id),
            },
        }
    }

    /// 確認に「止める」と答えた。その確認をいま出している録音なら、取り出して返す（仕上げは [`finish_stop`] で行う）。
    pub(crate) async fn take_for_answer(
        &self,
        note_id: &str,
        deadline: i64,
    ) -> Answer<TakenRecording> {
        let mut answer = {
            let mut active = self.active.lock().await;
            if active
                .as_ref()
                .is_some_and(|recording| recording.asks(note_id, deadline))
            {
                if let Some(taken) = self.take(&mut active, StopReason::CheckStop) {
                    Answer::Applied(taken)
                } else {
                    Answer::Stale {
                        note_busy: self.busy_with(&active, note_id),
                    }
                }
            } else {
                Answer::Stale {
                    note_busy: self.busy_with(&active, note_id),
                }
            }
        };
        if let Answer::Applied(taken) = &mut answer {
            taken.sync_companion_window();
        }
        answer
    }

    /// 指定した会議アプリの自動録音が続いていれば、録音のロックの中で取り出して仕上げ中にする（仕上げは [`finish_stop`] で行う）。
    pub(crate) async fn take_auto_for_meeting(&self, meeting: MeetingApp) -> AutoTake {
        let mut result = {
            let mut active = self.active.lock().await;
            match active.as_ref().and_then(|recording| recording.auto) {
                None => AutoTake::NoAutoRecording,
                Some(auto) if auto != meeting => AutoTake::OtherMeeting(auto),
                Some(_) => match self.take(&mut active, StopReason::MeetingEnded) {
                    Some(taken) => AutoTake::Taken(taken),
                    None => AutoTake::NoAutoRecording,
                },
            }
        };
        if let AutoTake::Taken(taken) = &mut result {
            taken.sync_companion_window();
        }
        result
    }

    /// 録音を取り出し、仕上げ中にする（録音のロックを持ったまま呼ぶ。録音中でも仕上げ中でもない間ができないように）。
    /// 相棒のウィンドウの同期は、呼び出し側でロックを外したあとに [`TakenRecording::sync_companion_window`] で行う。
    fn take(
        &self,
        active: &mut Option<ActiveRecording>,
        reason: StopReason,
    ) -> Option<TakenRecording> {
        let recording = active.take()?;
        let companion_stop = Some(recording.companion.stop_locked());
        let mut finishing = self.finishing.lock().unwrap();
        let auth_failed = recording
            .auth_error
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some();
        finishing.current = Some(FinishingRecording {
            note_id: recording.note_id.clone(),
            allows_deferred_start: !auth_failed && allows_deferred_start(reason),
            auth_error: Arc::clone(&recording.auth_error),
        });
        self.finishing_tx.send_replace(true);
        Some(TakenRecording {
            recording,
            companion_stop,
        })
    }

    fn busy_with(&self, active: &Option<ActiveRecording>, note_id: &str) -> bool {
        active
            .as_ref()
            .is_some_and(|recording| recording.note_id == note_id)
            || self
                .finishing
                .lock()
                .unwrap()
                .current
                .as_ref()
                .is_some_and(|finishing| finishing.note_id == note_id)
    }

    #[cfg(all(test, feature = "e2e"))]
    fn active_locked_for_test(&self) -> bool {
        self.active.try_lock().is_err()
    }

    /// 録音を `ms` だけ前に始めたことにする（長い録音を確かめるテスト用。話した時刻は動かさない）。
    #[cfg(all(test, feature = "e2e"))]
    pub async fn backdate(&self, ms: i64) {
        if let Some(recording) = self.active.lock().await.as_mut() {
            recording.time.elapsed_before_ms += ms;
        }
    }

    /// 最後に話した時刻を `at_ms` にする（長い録音を確かめるテスト用。先の時刻なら、話し声が戻ったことになる）。
    #[cfg(all(test, feature = "e2e"))]
    pub async fn set_last_speech(&self, at_ms: i64) {
        if let Some(recording) = self.active.lock().await.as_ref() {
            *recording.silence.lock().unwrap() = Silence::new(Moment::simulated(at_ms, at_ms));
        }
    }

    /// 自動検出で始めた録音が続いていれば、そのノートと会議アプリ。
    pub async fn auto_recording(&self) -> Option<(String, MeetingApp)> {
        let active = self.active.lock().await;
        let recording = active.as_ref()?;
        Some((recording.note_id.clone(), recording.auto?))
    }

    pub async fn status(&self) -> RecordingStatus {
        let mut active = self.active.lock().await;
        if let Some(active) = active.as_mut() {
            #[cfg(all(test, feature = "e2e"))]
            if let Some(now) = self.status_time.lock().unwrap().take() {
                return active.snapshot(now);
            }
            return active.status();
        }
        match self.finishing.lock().unwrap().current.as_ref() {
            Some(finishing) => RecordingStatus {
                note_id: Some(finishing.note_id.clone()),
                state: RecordingState::Finishing,
                ..RecordingStatus::idle()
            },
            None => RecordingStatus::idle(),
        }
    }
}

/// 1 回の録音の、文字起こしの回数と時間（デバッグ用のログに書く）。
#[derive(Default)]
struct TranscriptionStats {
    /// 文字起こしに成功した区間数
    ok: AtomicI64,
    /// 再試行を含め最終的に失敗した区間数
    failed: AtomicI64,
    /// 一時的なエラーで再試行した回数
    retried: AtomicI64,
    total_ms: AtomicI64,
    max_ms: AtomicI64,
}

/// パイプラインからの結果を DB に保存し、画面に通知する。
struct TauriSink {
    app: AppHandle,
    note_id: String,
    stats: Arc<TranscriptionStats>,
    silence: Arc<Mutex<Silence>>,
    auth_error: Arc<Mutex<Option<String>>>,
    companion: Arc<LiveCompanion>,
}

impl RecorderSink for TauriSink {
    fn on_transcription_attempt_started(&self, bytes: usize) {
        crate::debug::record(
            &self.app,
            LogEvent::TranscriptionStarted {
                note_id: SafeNoteId::from_raw(&self.note_id),
                bytes,
            },
        );
    }

    fn on_transcription_attempt_succeeded(&self, event: TranscriptionAttemptSuccess) {
        self.stats.total_ms.fetch_add(event.ms, Ordering::SeqCst);
        self.stats.max_ms.fetch_max(event.ms, Ordering::SeqCst);
        self.stats.ok.fetch_add(1, Ordering::SeqCst);
        let note_id = SafeNoteId::from_raw(&self.note_id);
        crate::debug::record(
            &self.app,
            LogEvent::TranscriptionFinished {
                note_id: note_id.clone(),
                ms: event.ms,
                chars: event.chars,
            },
        );
        if event.attempt >= 2 {
            crate::debug::record(
                &self.app,
                LogEvent::TranscriptionRecovered {
                    note_id,
                    attempt: event.attempt,
                    ms: event.ms,
                    bytes: event.bytes,
                },
            );
        }
    }

    fn on_transcription_attempt_failed(&self, event: TranscriptionAttemptFailure) {
        self.stats.total_ms.fetch_add(event.ms, Ordering::SeqCst);
        self.stats.max_ms.fetch_max(event.ms, Ordering::SeqCst);
        if event.will_retry {
            self.stats.retried.fetch_add(1, Ordering::SeqCst);
        } else {
            self.stats.failed.fetch_add(1, Ordering::SeqCst);
        }
        crate::debug::record(
            &self.app,
            LogEvent::TranscriptionFailed {
                note_id: SafeNoteId::from_raw(&self.note_id),
                ms: event.ms,
                bytes: event.bytes,
                attempt: event.attempt,
                max_attempts: event.max_attempts,
                will_retry: event.will_retry,
                diagnostic: event.diagnostic,
            },
        );
    }

    fn on_transcript_observed(&self, observation: TranscriptObservation) {
        crate::debug::record(
            &self.app,
            LogEvent::TranscriptionResult {
                note_id: SafeNoteId::from_raw(&self.note_id),
                speaker: observation.speaker,
                started_at: observation.started_at,
                ended_at: observation.ended_at,
                chars: observation.chars,
                prompt_chars: observation.prompt_chars,
                dropped: observation.dropped,
            },
        );
    }

    fn on_transcript(&self, speaker: Speaker, started_at: i64, ended_at: i64, text: String) {
        let state = self.app.state::<AppState>();
        let saved = self.companion.save_segment(|| {
            let segment =
                state
                    .db()
                    .add_segment(&self.note_id, speaker, started_at, ended_at, &text)?;
            let _ = self.app.emit(EVENT_SEGMENT, &segment);
            Ok(segment)
        });
        if let Err(err) = saved {
            let report = RecordingErrorReport::from_diagnostic(
                RecordingErrorKind::TranscriptSaveFailed,
                Some(speaker),
                ErrorDiagnostic::from_core(&err),
            );
            self.on_error_reported(format!("文字起こしを保存できませんでした: {err}"), report);
        }
    }

    fn on_speech(&self, _speaker: Speaker, ended_at: Moment) {
        self.silence.lock().unwrap().speech(ended_at);
    }

    fn on_level(&self, speaker: Speaker, level: f32) {
        let _ = self.app.emit(EVENT_LEVEL, LevelEvent { speaker, level });
    }

    fn on_error(&self, message: String) {
        self.on_error_reported(
            message,
            RecordingErrorReport::new(RecordingErrorKind::Other),
        );
    }

    fn on_error_reported(&self, message: String, report: RecordingErrorReport) {
        crate::debug::record(
            &self.app,
            LogEvent::RecordingError {
                note_id: SafeNoteId::from_raw(&self.note_id),
                report,
            },
        );
        let _ = self.app.emit(
            EVENT_ERROR,
            ErrorEvent {
                note_id: self.note_id.clone(),
                message,
            },
        );
    }

    fn on_stream_rebuilt(
        &self,
        speaker: Speaker,
        reason: &str,
        restored: bool,
        audio_error_kind: Option<AudioErrorKind>,
        os_error: Option<i32>,
    ) {
        let reason = StreamRebuildReason::parse(reason).unwrap_or(StreamRebuildReason::StreamError);
        crate::debug::record(
            &self.app,
            LogEvent::RecordingStreamRebuilt {
                note_id: SafeNoteId::from_raw(&self.note_id),
                speaker,
                reason,
                ok: restored,
                audio_error_kind,
                os_error,
            },
        );
    }

    fn on_source_lost(&self, speaker: Speaker) {
        if speaker != Speaker::Them {
            return;
        }
        let app = self.app.clone();
        let note_id = self.note_id.clone();
        tauri::async_runtime::spawn(async move {
            let recorder = app.state::<RecorderState>();
            let mut active = recorder.active.lock().await;
            let Some(recording) = active.as_mut() else {
                return;
            };
            if recording.note_id != note_id {
                return;
            }
            recording.session.drop_source(Speaker::Them);
            let status = recording.status_for_event(Moment::now());
            emit_status_event(&app, &status);
        });
    }

    /// マイクを開き直せないときは、録音を止める。知らせは `on_error_reported` で 1 回出す。
    /// 停止は別のタスクに任せる（この呼び出しは取り込みスレッドから来る。ここで待つと停止と待ち合う）。
    fn on_capture_failed(&self, message: String) {
        self.on_capture_failed_reported(
            message,
            RecordingErrorReport::new(RecordingErrorKind::MicLost),
        );
    }

    fn on_capture_failed_reported(&self, message: String, report: RecordingErrorReport) {
        self.on_error_reported(message, report);
        let app = self.app.clone();
        let note_id = self.note_id.clone();
        tauri::async_runtime::spawn(async move {
            stop_active_with(&app, Some(&note_id), StopReason::DeviceLost, |stopped| {
                // ポップアップが録音中のままだと、止まったあとも録音が続いているように見える。
                popup_recording_stopped(&app, &stopped.note_id);
            })
            .await;
        });
    }

    /// API キーの誤りでは、このあとの発話も文字起こしできないので、録音そのものを止める
    /// （「録音中」のまま、何も記録されない時間が続かないように）。知らせは、ここで 1 回だけ出す。
    fn on_auth_error(&self, message: String) {
        self.on_auth_error_reported(
            message,
            RecordingErrorReport::new(RecordingErrorKind::AuthError),
        );
    }

    fn on_auth_error_reported(&self, message: String, report: RecordingErrorReport) {
        self.on_error_reported(message.clone(), report);
        {
            let mut slot = self
                .auth_error
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            slot.get_or_insert(message);
        }
        let app = self.app.clone();
        let auth_error = Arc::clone(&self.auth_error);
        // すでに仕上げ中だった録音で認証エラーが起きたときは、保留中の開始判定も取り消す
        let cancelled_finishing = self
            .app
            .try_state::<RecorderState>()
            .is_some_and(|recorder| {
                let mut finishing = recorder.finishing.lock().unwrap();
                match finishing.current.as_mut() {
                    Some(current) if Arc::ptr_eq(&current.auth_error, &self.auth_error) => {
                        current.allows_deferred_start = false;
                        true
                    }
                    _ => false,
                }
            });
        if cancelled_finishing {
            crate::meeting_watch::cancel_deferred_start(&self.app, DeferCancelReason::AuthError);
        }
        // ここは文字起こしの処理の中なので、止めるのは別のタスクに任せる（停止は、この処理が終わるのを待つ）
        tauri::async_runtime::spawn(async move {
            stop_active_matching(
                &app,
                |current| Arc::ptr_eq(&current.auth_error, &auth_error),
                StopReason::AuthError,
                |stopped| {
                    // 手動の録音で、会議が終わったかの確認を出していたら、停止の表示にする（答えられない確認を残さない）
                    popup_recording_stopped(&app, &stopped.note_id);
                },
            )
            .await;
        });
    }
}

/// 録音なしの状態を知らせる（止める処理の知らせが遅れて届いたときを確かめるテスト用）。
#[cfg(test)]
pub fn emit_status_for_test(app: &AppHandle) {
    emit_status(app, &RecordingStatus::idle());
}

fn emit_status(app: &AppHandle, status: &RecordingStatus) {
    recording_changed(app, status.state);
    emit_status_event(app, status);
}

#[cfg(all(test, feature = "e2e"))]
pub(crate) struct StatusLockProbe(pub std::sync::mpsc::Sender<bool>);

/// 録音状態が変わらない起点や音源の更新では、トレイを操作せず録音のロック内で通知する。
fn emit_status_event(app: &AppHandle, status: &RecordingStatus) {
    let _ = app.emit(EVENT_STATUS, status.clone());
    // イベントの受信処理が遅れても、送信時点でのロックの保持を検査する。
    #[cfg(all(test, feature = "e2e"))]
    if let Some(probe) = app.try_state::<StatusLockProbe>() {
        let _ = probe
            .inner()
            .0
            .send(app.state::<RecorderState>().active_locked_for_test());
    }
}

pub(crate) fn list_audio_devices_with(
    app: &AppHandle,
    fetch: impl FnOnce() -> kiroscribe_core::error::Result<Vec<AudioDevice>>,
) -> CmdResult<Vec<AudioDevice>> {
    fetch().map_err(|err| {
        crate::debug::record(
            app,
            LogEvent::RecordingDevicesFailed {
                diagnostic: ErrorDiagnostic::from_core(&err),
            },
        );
        err.into()
    })
}

#[tauri::command(async)]
pub fn list_audio_devices(app: AppHandle) -> CmdResult<Vec<AudioDevice>> {
    list_audio_devices_with(&app, capture::list_input_devices)
}

#[tauri::command]
pub fn list_segments(state: State<'_, AppState>, note_id: String) -> CmdResult<Vec<Segment>> {
    Ok(state.db().list_segments(&note_id)?)
}

#[tauri::command]
pub fn list_transcript_breaks(
    state: State<'_, AppState>,
    note_id: String,
) -> CmdResult<Vec<TranscriptBreak>> {
    Ok(state.db().list_breaks(&note_id)?)
}

#[tauri::command]
pub async fn get_recording_status(
    recorder: State<'_, RecorderState>,
) -> CmdResult<RecordingStatus> {
    Ok(recorder.status().await)
}

/// 確認の通知から窓が開くまでの時間も、回答を待つ時間に含める。
#[tauri::command]
pub async fn get_recording_check_remaining(
    recorder: State<'_, RecorderState>,
    note_id: String,
    deadline: i64,
) -> CmdResult<Option<i64>> {
    let mut active = recorder.active.lock().await;
    Ok(active
        .as_mut()
        .filter(|recording| recording.asks(&note_id, deadline))
        .and_then(|recording| recording.check.remaining_ms(Moment::now())))
}

/// 録音開始に失敗したときの、利用者向けエラーと構造化された診断情報。
pub(crate) struct StartFailure {
    pub command: CommandError,
    pub op: RecordingStartOp,
    pub diagnostic: ErrorDiagnostic,
}

/// 録音を始める（画面からの操作と、会議の自動検出の両方から呼ばれる）。
pub async fn start_for_note(
    app: &AppHandle,
    note_id: String,
    auto: Option<MeetingApp>,
) -> CmdResult<RecordingStatus> {
    start_for_note_detailed(app, note_id, auto)
        .await
        .map_err(|failure| failure.command)
}

pub(crate) async fn start_for_note_detailed(
    app: &AppHandle,
    note_id: String,
    auto: Option<MeetingApp>,
) -> Result<RecordingStatus, StartFailure> {
    let result = start_inner(app, note_id.clone(), auto).await;
    if let Err(failure) = &result {
        crate::debug::record(
            app,
            LogEvent::RecordingStartFailed {
                note_id: SafeNoteId::from_raw(&note_id),
                auto,
                op: failure.op,
                diagnostic: failure.diagnostic,
            },
        );
    }
    result
}

async fn start_inner(
    app: &AppHandle,
    note_id: String,
    auto: Option<MeetingApp>,
) -> Result<RecordingStatus, StartFailure> {
    let state = app.state::<AppState>();
    let recorder = app.state::<RecorderState>();
    let mut active = recorder.active.lock().await;
    if app
        .try_state::<BackgroundState>()
        .is_some_and(|background| background.is_quitting())
    {
        return Err(StartFailure {
            command: CommandError("アプリを終了しています".into()),
            op: RecordingStartOp::CheckState,
            diagnostic: ErrorDiagnostic::only(ErrorKind::Other),
        });
    }
    if let Some(current) = active.as_mut() {
        if current.note_id == note_id {
            return Ok(current.status());
        }
        return Err(StartFailure {
            command: CommandError(
                "別のノートで録音中です。先にそちらの録音を停止してください".into(),
            ),
            op: RecordingStartOp::CheckState,
            diagnostic: ErrorDiagnostic::only(ErrorKind::AlreadyRecording),
        });
    }
    if recorder.finishing.lock().unwrap().current.is_some() {
        return Err(StartFailure {
            command: CommandError(
                "前の録音の文字起こしを仕上げています。少し待ってから開始してください".into(),
            ),
            op: RecordingStartOp::CheckState,
            diagnostic: ErrorDiagnostic::only(ErrorKind::Finishing),
        });
    }

    let settings = {
        let db = state.db();
        db.get_note(&note_id).map_err(|err| StartFailure {
            diagnostic: ErrorDiagnostic::from_core(&err),
            command: err.into(),
            op: RecordingStartOp::LoadNote,
        })?;
        crate::debug::load_settings(app, &db).map_err(|err| StartFailure {
            diagnostic: ErrorDiagnostic::from_core(&err),
            command: err.into(),
            op: RecordingStartOp::LoadSettings,
        })?
    };
    settings
        .validate_transcription_target()
        .map_err(|err| StartFailure {
            diagnostic: ErrorDiagnostic::from_core(&err),
            command: err.into(),
            op: RecordingStartOp::LoadSettings,
        })?;
    let api_key =
        require_transcription_api_key(state.secrets.as_ref(), &settings).map_err(|err| {
            StartFailure {
                diagnostic: ErrorDiagnostic::from_core(&err),
                command: err.into(),
                op: RecordingStartOp::LoadApiKey,
            }
        })?;
    let transcriber = Arc::new(
        OpenAiTranscriber::from_settings(&settings, &api_key).map_err(|err| StartFailure {
            diagnostic: ErrorDiagnostic::from_core(&err),
            command: err.into(),
            op: RecordingStartOp::LoadSettings,
        })?,
    );
    let stats = Arc::new(TranscriptionStats::default());
    let silence = Arc::new(Mutex::new(Silence::new(Moment::now())));
    let auth_error = Arc::new(Mutex::new(None));
    let companion = Arc::new(LiveCompanion::new(
        app.clone(),
        note_id.clone(),
        &settings,
        require_api_key(state.secrets.as_ref(), Provider::Anthropic).ok(),
    ));
    let sink = Arc::new(TauriSink {
        app: app.clone(),
        note_id: note_id.clone(),
        stats: Arc::clone(&stats),
        silence: silence.clone(),
        auth_error: Arc::clone(&auth_error),
        companion: companion.clone(),
    });
    #[cfg(all(test, feature = "e2e"))]
    let sink_for_test = Arc::clone(&sink);
    // 文字起こしのあるノートで始めるときは、始める位置に区切りを付ける（新しい発話は、この時刻より後に始まる）
    let resumed_break = state
        .db()
        .add_break_if_resumed(&note_id, now_ms())
        .map_err(|err| StartFailure {
            diagnostic: ErrorDiagnostic::from_core(&err),
            command: err.into(),
            op: RecordingStartOp::AddBreak,
        })?;
    let session = match RecordingSession::start(
        SessionOptions {
            mic_device_id: settings.input_device_id.clone(),
            capture_system_audio: settings.capture_system_audio,
        },
        transcriber,
        sink,
        &tokio::runtime::Handle::current(),
    ) {
        Ok(session) => session,
        Err(err) => {
            // 録音を始められなかったときは、区切りを残さない
            if let Some(added) = &resumed_break {
                let _ = state.db().remove_break_if_empty(added.id);
            }
            return Err(StartFailure {
                diagnostic: ErrorDiagnostic::from_core(&err),
                command: err.into(),
                op: RecordingStartOp::StartSession,
            });
        }
    };
    if let Some(added) = &resumed_break {
        let _ = app.emit(EVENT_BREAK, added);
    }

    crate::debug::record(
        app,
        LogEvent::RecordingStarted {
            note_id: SafeNoteId::from_raw(&note_id),
            auto,
            mic_selected: settings.input_device_id.is_some(),
            system_audio: settings.capture_system_audio,
            sources: session.sources().to_vec(),
            transcription_provider: settings.transcription_provider,
            transcription_model: safe_transcription_model_for(
                settings.transcription_provider,
                &settings.transcription_model,
            ),
            language: safe_language(&settings.language),
        },
    );
    let started = Moment::now();
    let mut recording = ActiveRecording {
        note_id,
        session,
        time: RecordingTime::start(started),
        notified_since: None,
        auto,
        silence,
        check: RecordingCheck::default(),
        stats,
        resumed_break: resumed_break.map(|added| added.id),
        auth_error,
        companion,
        work_guard: crate::lifecycle::track_work(app, ActiveWorkKind::Recording),
        #[cfg(all(test, feature = "e2e"))]
        sink: sink_for_test,
    };
    let status = recording.status_for_event(started);
    // 録音のロックの中で、録音を始めたノートを検索から外す（前の録音を止める処理の知らせと前後しないように）
    crate::companion::recording_started(app, &recording.note_id);
    let companion_handle = Arc::clone(&recording.companion);
    let companion_snapshot = recording.companion.resume_locked();
    {
        let mut finishing = recorder.finishing.lock().unwrap();
        finishing.generation = finishing.generation.wrapping_add(1);
    }
    if auto.is_none() {
        crate::meeting_watch::cancel_deferred_start(app, DeferCancelReason::ManualRecordingStarted);
    }
    *active = Some(recording);
    emit_status(app, &status);
    drop(active);
    if let Some(snapshot) = companion_snapshot {
        companion_handle.sync_window(snapshot, crate::companion::window::SyncCause::Start);
    }
    Ok(status)
}

#[tauri::command]
pub async fn start_recording(app: AppHandle, note_id: String) -> CmdResult<RecordingStatus> {
    let status = start_for_note(&app, note_id, None).await?;
    crate::meeting_watch::cancel_pending_confirm(
        &app,
        ConfirmWithdrawReason::ManualRecordingStarted,
    );
    Ok(status)
}

#[tauri::command]
pub async fn pause_recording(
    app: AppHandle,
    recorder: State<'_, RecorderState>,
) -> CmdResult<RecordingStatus> {
    let mut active = recorder.active.lock().await;
    let recording = active
        .as_mut()
        .ok_or_else(|| CommandError("録音していません".into()))?;
    recording.time.pause(Moment::now());
    let companion_handle = Arc::clone(&recording.companion);
    let companion_snapshot = recording.companion.pause_locked();
    recording.session.pause();
    crate::debug::record(
        &app,
        LogEvent::RecordingPaused {
            note_id: SafeNoteId::from_raw(&recording.note_id),
        },
    );
    let status = recording.status_for_event(Moment::now());
    emit_status(&app, &status);
    drop(active);
    companion_handle.sync_window(
        companion_snapshot,
        crate::companion::window::SyncCause::Pause,
    );
    Ok(status)
}

#[tauri::command]
pub async fn resume_recording(
    app: AppHandle,
    recorder: State<'_, RecorderState>,
) -> CmdResult<RecordingStatus> {
    let mut active = recorder.active.lock().await;
    let recording = active
        .as_mut()
        .ok_or_else(|| CommandError("録音していません".into()))?;
    let now = Moment::now();
    if recording.time.running_since(now).is_none() {
        recording.time.resume(now);
        // 一時停止していた間は話せないので、再開した時点を、話したものとして数える
        *recording.silence.lock().unwrap() = Silence::new(now);
    }
    recording.session.resume();
    let companion_handle = Arc::clone(&recording.companion);
    let companion_snapshot = recording.companion.resume_locked();
    crate::debug::record(
        &app,
        LogEvent::RecordingResumed {
            note_id: SafeNoteId::from_raw(&recording.note_id),
        },
    );
    let status = recording.status_for_event(now);
    emit_status(&app, &status);
    drop(active);
    if let Some(snapshot) = companion_snapshot {
        companion_handle.sync_window(snapshot, crate::companion::window::SyncCause::Resume);
    }
    Ok(status)
}

/// 録音を止めた理由。`recording.stopping` の `reason` に書く。止め方は理由で変えない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// メイン画面の「停止」
    UserMain,
    /// トレイの「録音を停止」
    UserTray,
    /// ポップアップの「停止」
    UserPopup,
    /// メイン画面でもポップアップでもない画面からの停止
    UserOther,
    /// 会議の終了を検出した自動停止
    MeetingEnded,
    /// 1 時間を超えた確認で「止める」と答えた
    CheckStop,
    /// 1 時間を超えた確認に答えがなかった
    CheckUnanswered,
    /// API キーの誤りで文字起こしを続けられない
    AuthError,
    /// マイクのストリームを開き直せなかった
    DeviceLost,
    /// アプリの終了
    AppQuit,
    /// テストの後始末。製品の停止ではない
    #[cfg(test)]
    TestHarness,
}

impl StopReason {
    #[cfg(test)]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::UserMain => "userMain",
            Self::UserTray => "userTray",
            Self::UserPopup => "userPopup",
            Self::UserOther => "userOther",
            Self::MeetingEnded => "meetingEnded",
            Self::CheckStop => "checkStop",
            Self::CheckUnanswered => "checkUnanswered",
            Self::AuthError => "authError",
            Self::DeviceLost => "deviceLost",
            Self::AppQuit => "appQuit",
            #[cfg(test)]
            Self::TestHarness => "testHarness",
        }
    }

    pub(crate) const fn to_log_kind(self) -> StopReasonKind {
        match self {
            Self::UserMain => StopReasonKind::UserMain,
            Self::UserTray => StopReasonKind::UserTray,
            Self::UserPopup => StopReasonKind::UserPopup,
            Self::UserOther => StopReasonKind::UserOther,
            Self::MeetingEnded => StopReasonKind::MeetingEnded,
            Self::CheckStop => StopReasonKind::CheckStop,
            Self::CheckUnanswered => StopReasonKind::CheckUnanswered,
            Self::AuthError => StopReasonKind::AuthError,
            Self::DeviceLost => StopReasonKind::DeviceLost,
            Self::AppQuit => StopReasonKind::AppQuit,
            #[cfg(test)]
            Self::TestHarness => StopReasonKind::TestHarness,
        }
    }

    /// `stop_recording` を呼んだ画面から、利用者の停止の理由を決める。
    pub(crate) fn from_label(label: &str) -> Self {
        match label {
            MAIN_LABEL => Self::UserMain,
            POPUP_LABEL => Self::UserPopup,
            _ => Self::UserOther,
        }
    }
}

/// 止めた録音。
pub struct Stopped {
    pub note_id: String,
    /// 会議の自動検出で始めた録音なら、その会議アプリ
    pub auto: Option<MeetingApp>,
}

/// 止めるために取り出した録音（録音のロックの中で取り出し、仕上げ中にしてある）。
pub(crate) struct TakenRecording {
    recording: ActiveRecording,
    companion_stop: Option<crate::companion::live::LiveSnapshot>,
}

impl TakenRecording {
    pub(crate) fn note_id(&self) -> &str {
        &self.recording.note_id
    }

    /// 録音のロックを外したあとに、相棒のウィンドウを閉じる同期を行う。
    pub(crate) fn sync_companion_window(&mut self) {
        if let Some(snapshot) = self.companion_stop.take() {
            self.recording
                .companion
                .sync_window(snapshot, crate::companion::window::SyncCause::Stop);
        }
    }
}

/// 会議の終了で自動録音を止めるときに取り出した結果（[`RecorderState::take_auto_for_meeting`]）。
pub(crate) enum AutoTake {
    Taken(TakenRecording),
    NoAutoRecording,
    OtherMeeting(MeetingApp),
}

/// この停止理由の仕上げ完了後に、仕上げ中に保留した会議の開始判定を行ってよいか。
/// アプリの終了と API キーの誤りによる停止では、終了の妨げやエラーの繰り返しを防ぐため行わない。
pub(crate) fn allows_deferred_start(reason: StopReason) -> bool {
    if matches!(reason, StopReason::AppQuit | StopReason::AuthError) {
        return false;
    }
    #[cfg(test)]
    if reason == StopReason::TestHarness {
        return false;
    }
    true
}

/// 自動で始めた録音の認証エラーをポップアップで知らせてよいか（アプリの終了中は出さない）。
fn should_show_auth_error_popup(app: &AppHandle, reason: StopReason) -> bool {
    if reason == StopReason::AppQuit {
        return false;
    }
    #[cfg(test)]
    if reason == StopReason::TestHarness {
        return false;
    }
    !app.try_state::<BackgroundState>()
        .is_some_and(|background| background.is_quitting())
}

/// 録音を止め、残りの文字起こしが終わるまで待つ。録音していなければ `None`。
/// `only_note` を渡したときは、そのノートの録音だけを止める（その間に始まった別のノートの録音には触れない）。
/// `reason` は `recording.stopping` に書く。止め方は理由で変えない。
pub async fn stop_active(
    app: &AppHandle,
    only_note: Option<&str>,
    reason: StopReason,
) -> Option<Stopped> {
    stop_active_with(app, only_note, reason, |_| {}).await
}

async fn stop_active_with(
    app: &AppHandle,
    only_note: Option<&str>,
    reason: StopReason,
    on_stopped: impl FnOnce(&Stopped),
) -> Option<Stopped> {
    stop_active_matching(
        app,
        |current| only_note.is_none_or(|note_id| note_id == current.note_id),
        reason,
        on_stopped,
    )
    .await
}

async fn stop_active_matching(
    app: &AppHandle,
    matches: impl FnOnce(&ActiveRecording) -> bool,
    reason: StopReason,
    on_stopped: impl FnOnce(&Stopped),
) -> Option<Stopped> {
    let recorder = app.state::<RecorderState>();
    let mut taken = {
        let mut active = recorder.active.lock().await;
        if active.as_ref().is_some_and(matches) {
            recorder.take(&mut active, reason)
        } else {
            None
        }
    }?;
    taken.sync_companion_window();
    Some(finish_stop(app, taken, reason, on_stopped).await)
}

/// `finish_stop` が途中で中断・パニックしても、仕上げ中の状態と完了待ちの通知を片づける。
struct FinishingGuard<'a> {
    recorder: &'a RecorderState,
    armed: bool,
}

impl<'a> FinishingGuard<'a> {
    fn new(recorder: &'a RecorderState) -> Self {
        Self {
            recorder,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FinishingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut finishing = self
                .recorder
                .finishing
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            finishing.current = None;
            finishing.generation = finishing.generation.wrapping_add(1);
            self.recorder.finishing_tx.send_replace(false);
        }
    }
}

/// 終了時の録音停止待機の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    /// 録音中・仕上げ中ではなかった
    Idle,
    /// 録音の停止と残りの文字起こしの保存が時間内に完了した
    Completed,
    /// 待機上限に達したため、保存できた文字起こしまでで打ち切った
    TimedOut,
}

/// 取り出した録音を止め、残りの文字起こしが終わるまで待つ。
/// `on_stopped` は、仕上げ中を解除して次の会議の自動録音が始まり得る状態に戻す直前に呼ぶ
/// （停止のポップアップ更新が、次の会議のポップアップと前後しないようにする）。
/// `reason` は `recording.stopping` に書く。止め方は理由で変えない。
pub(crate) async fn finish_stop(
    app: &AppHandle,
    taken: TakenRecording,
    reason: StopReason,
    on_stopped: impl FnOnce(&Stopped),
) -> Stopped {
    finish_stop_with_deadline(app, taken, reason, None, on_stopped)
        .await
        .0
}

/// [`finish_stop`] と同じ。`deadline` を指定したときは、その時刻を過ぎたら残りの文字起こし待ちを打ち切り、
/// `recording.stopped` を書かずに後始末（空の再開区切りの削除・状態の復帰）を行って `(_, false)` を返す。
async fn finish_stop_with_deadline(
    app: &AppHandle,
    taken: TakenRecording,
    reason: StopReason,
    deadline: Option<tokio::time::Instant>,
    on_stopped: impl FnOnce(&Stopped),
) -> (Stopped, bool) {
    let recorder = app.state::<RecorderState>();
    let _finishing_work = crate::lifecycle::track_work(app, ActiveWorkKind::RecordingFinishing);
    let mut finishing_guard = FinishingGuard::new(&recorder);
    let mut taken = taken;
    taken.sync_companion_window();
    let TakenRecording { mut recording, .. } = taken;
    recording.work_guard = None;
    if let Some(meeting) = recording.auto {
        crate::meeting_watch::on_auto_recording_stopped(app, meeting, reason);
    }
    emit_status(app, &recorder.status().await);

    let stopped = Stopped {
        note_id: recording.note_id.clone(),
        auto: recording.auto,
    };
    let elapsed_ms = recording.time.elapsed_ms(Moment::now());
    crate::debug::record(
        app,
        LogEvent::RecordingStopping {
            note_id: SafeNoteId::from_raw(&recording.note_id),
            auto: recording.auto,
            elapsed_ms,
            reason: reason.to_log_kind(),
        },
    );
    let finishing_since = std::time::Instant::now();
    let stats = recording.stats.clone();
    let timeout = deadline.map(|at| at.saturating_duration_since(tokio::time::Instant::now()));
    let completed = recording.session.stop_with_timeout(timeout).await;
    if completed {
        crate::debug::record(
            app,
            LogEvent::RecordingStopped {
                note_id: SafeNoteId::from_raw(&stopped.note_id),
                finish_ms: finishing_since.elapsed().as_millis() as i64,
                transcribed: stats.ok.load(Ordering::SeqCst),
                transcription_failed: stats.failed.load(Ordering::SeqCst),
                transcription_retried: stats.retried.load(Ordering::SeqCst),
                transcription_total_ms: stats.total_ms.load(Ordering::SeqCst),
                transcription_max_ms: stats.max_ms.load(Ordering::SeqCst),
            },
        );
    }
    // 何も話さないまま止めた回の区切りは残さない
    if let Some(break_id) = recording.resumed_break {
        if let Err(err) = app.state::<AppState>().db().remove_break_if_empty(break_id) {
            eprintln!("空の区切りを消せませんでした: {err}");
        }
    }

    // 止めたノートを、残りの文字起こしまで含めて過去のノートの索引に入れ直す。仕上げ中のうちに行う
    // （仕上げ中は次の録音を始められないので、同じノートの録音をすぐに始め直しても、そちらを検索に戻さない）
    crate::companion::recording_stopped(app, &stopped.note_id);
    let auth_error = recording
        .auth_error
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    // 停止のポップアップ更新を仕上げ中のうちに行い、次の会議の自動録音が始まってポップアップを上書きするのと前後しないようにする
    // 自動で始めた録音で仕上げ中を含め API キーの誤り（HTTP 401・403）が起きたときは、
    // ポップアップにも同じ文と「設定を開く」を表示する（TRN-014・POP-006）
    if let (Some(meeting), Some(message)) = (stopped.auto, auth_error.as_ref()) {
        if should_show_auth_error_popup(app, reason) {
            show_popup(
                app,
                PopupPayload::Error {
                    app: meeting.label().into(),
                    message: message.clone(),
                },
            );
        }
    } else {
        on_stopped(&stopped);
    }
    let effective_reason = {
        // 録音のロックの中で仕上げ中を解除して Idle を通知する（直後に始まる次の録音の通知と前後しないように）
        let _active = recorder.active.lock().await;
        let effective_reason = {
            let mut finishing = recorder.finishing.lock().unwrap();
            let disallowed = finishing
                .current
                .as_ref()
                .is_some_and(|current| !current.allows_deferred_start);
            finishing.current = None;
            finishing.generation = finishing.generation.wrapping_add(1);
            if (disallowed || auth_error.is_some()) && allows_deferred_start(reason) {
                StopReason::AuthError
            } else {
                reason
            }
        };
        emit_status(app, &RecordingStatus::idle());
        finishing_guard.disarm();
        recorder.finishing_tx.send_replace(false);
        effective_reason
    };
    crate::meeting_watch::on_recording_finished(app, effective_reason);
    (stopped, completed)
}

/// 録音中なら止めて、残りの文字起こしが終わるまで待つ。すでに仕上げ中のときも完了を待ってから、いまの状態を返す。
/// `reason` は `recording.stopping` に書く。止め方は理由で変えない。
pub async fn stop_now(app: &AppHandle, reason: StopReason) -> RecordingStatus {
    if stop_active(app, None, reason).await.is_none() {
        app.state::<RecorderState>().wait_until_finished().await;
    }
    app.state::<RecorderState>().status().await
}

/// 録音中なら止めて残りの文字起こしを待ち、すでに仕上げ中ならその完了を `timeout` まで待つ。
/// 起動失敗などで録音状態が未登録のとき、および録音していないときは即座に [`StopOutcome::Idle`] を返す。
pub(crate) async fn stop_now_with_timeout(
    app: &AppHandle,
    reason: StopReason,
    timeout: std::time::Duration,
) -> StopOutcome {
    let Some(recorder) = app.try_state::<RecorderState>() else {
        return StopOutcome::Idle;
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let state = {
        let Ok(mut active) = tokio::time::timeout_at(deadline, recorder.active.lock()).await else {
            return StopOutcome::TimedOut;
        };
        if active.is_some() {
            Ok(recorder.take(&mut active, reason))
        } else {
            let is_finishing = recorder.finishing.lock().unwrap().current.is_some();
            Err(is_finishing)
        }
    };
    match state {
        Ok(Some(mut taken)) => {
            taken.sync_companion_window();
            let (_, completed) =
                finish_stop_with_deadline(app, taken, reason, Some(deadline), |_| {}).await;
            if completed {
                StopOutcome::Completed
            } else {
                StopOutcome::TimedOut
            }
        }
        Ok(None) | Err(false) => StopOutcome::Idle,
        Err(true) => {
            match tokio::time::timeout_at(deadline, recorder.wait_until_finished()).await {
                Ok(()) => StopOutcome::Completed,
                Err(_) => StopOutcome::TimedOut,
            }
        }
    }
}

/// 利用者が録音を止めた（メイン画面の「停止」、トレイの「録音を停止」、ポップアップの「停止」）。
/// `reason` は `recording.stopping` に書く。止め方は理由で変えない。
/// ポップアップがその録音を知らせていたら（自動で始めた録音・会議が終わったかの確認）、停止の表示にする。
pub async fn stop_by_user(app: &AppHandle, reason: StopReason) -> RecordingStatus {
    stop_active_with(app, None, reason, |stopped| {
        popup_recording_stopped(app, &stopped.note_id);
    })
    .await;
    app.state::<RecorderState>().status().await
}

#[tauri::command]
pub async fn stop_recording(
    app: AppHandle,
    webview: tauri::Webview<Runtime>,
) -> CmdResult<RecordingStatus> {
    Ok(stop_by_user(&app, StopReason::from_label(webview.label())).await)
}

/// 文字起こしが返ったときと同じ受け口で、指定した発言を保存する。
#[cfg(all(test, feature = "e2e"))]
pub async fn transcript_for_test(app: &AppHandle, speaker: Speaker, text: &str) {
    let recorder = app.state::<RecorderState>();
    let sink = recorder.active.lock().await.as_ref().unwrap().sink.clone();
    let at = now_ms();
    sink.on_transcript(speaker, at, at, text.to_string());
}

#[cfg(all(test, feature = "e2e"))]
pub async fn lose_system_audio_for_test(app: &AppHandle) {
    let recorder = app.state::<RecorderState>();
    let sink = recorder.active.lock().await.as_ref().unwrap().sink.clone();
    sink.on_source_lost(Speaker::Them);
}

/// マイクを開き直せなかったときと同じ受け口で、録音を止める。
#[cfg(all(test, feature = "e2e"))]
pub async fn lose_microphone_for_test(app: &AppHandle) {
    let sink = {
        let recorder = app.state::<RecorderState>();
        let active = recorder.active.lock().await;
        Arc::clone(&active.as_ref().expect("録音中").sink)
    };
    sink.on_capture_failed(
        "自分の音声デバイスを開き直せなかったため、録音を停止しました: 開き直せません".into(),
    );
}

/// API キーの誤りで止まるときと同じ受け口で、録音を止める。
#[cfg(all(test, feature = "e2e"))]
pub async fn fail_auth_for_test(app: &AppHandle) {
    let sink = {
        let recorder = app.state::<RecorderState>();
        let active = recorder.active.lock().await;
        Arc::clone(&active.as_ref().expect("録音中").sink)
    };
    sink.on_auth_error("文字起こしを停止しました。API キーを確認してください（HTTP 401）".into());
}

#[cfg(test)]
mod tests {
    use super::StopReason;
    use crate::background::{MAIN_LABEL, POPUP_LABEL};

    /// 画面の名前と、ログに書く停止の理由が対応する。理由の文字列は、入口ごとに重ならない。
    // [LOG-006]
    #[test]
    fn stop_reasons_name_each_entry_once() {
        assert_eq!(StopReason::from_label(MAIN_LABEL), StopReason::UserMain);
        assert_eq!(StopReason::from_label(POPUP_LABEL), StopReason::UserPopup);
        assert_eq!(StopReason::from_label("other"), StopReason::UserOther);

        let named = [
            (StopReason::UserMain, "userMain"),
            (StopReason::UserTray, "userTray"),
            (StopReason::UserPopup, "userPopup"),
            (StopReason::UserOther, "userOther"),
            (StopReason::MeetingEnded, "meetingEnded"),
            (StopReason::CheckStop, "checkStop"),
            (StopReason::CheckUnanswered, "checkUnanswered"),
            (StopReason::AuthError, "authError"),
            (StopReason::DeviceLost, "deviceLost"),
            (StopReason::AppQuit, "appQuit"),
            (StopReason::TestHarness, "testHarness"),
        ];
        let texts: Vec<&str> = named.iter().map(|(_, text)| *text).collect();
        let mut unique = texts.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), texts.len(), "{texts:?}");
        for (reason, text) in named {
            assert_eq!(reason.as_str(), text);
        }
    }

    /// アプリの終了と API キーの誤りによる停止では、仕上げ完了後に保留した会議の開始を行わない。
    // [MTG-013]
    #[test]
    fn deferred_start_is_allowed_except_for_app_quit_and_auth_error() {
        use super::allows_deferred_start;

        for allowed in [
            StopReason::UserMain,
            StopReason::UserTray,
            StopReason::UserPopup,
            StopReason::UserOther,
            StopReason::MeetingEnded,
            StopReason::CheckStop,
            StopReason::CheckUnanswered,
            StopReason::DeviceLost,
        ] {
            assert!(allows_deferred_start(allowed), "{allowed:?}");
        }
        for disallowed in [
            StopReason::AppQuit,
            StopReason::AuthError,
            StopReason::TestHarness,
        ] {
            assert!(!allows_deferred_start(disallowed), "{disallowed:?}");
        }
    }
}
