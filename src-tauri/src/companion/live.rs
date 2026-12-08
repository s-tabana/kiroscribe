//! 録音中に保存された発言から、会議の相棒の判定・検索・選択を行う。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(all(test, feature = "e2e"))]
use std::time::Duration;

use kiroscribe_core::claude::ClaudeClient;
use kiroscribe_core::companion::limits::{
    AiOperation, Limits, CONCURRENT_SEARCHES, SEARCH_TIMEOUT,
};
use kiroscribe_core::companion::{
    ai, candidates, trigger, Assistant, CompanionResult, CurrentNote, Found, JudgeInput, Judgement,
};
use kiroscribe_core::debug_log::{CompanionOutcome, CompanionStopReason, LogEvent};
use kiroscribe_core::error::{CoreError, ErrorDiagnostic, ErrorKind, Result};
use kiroscribe_core::settings::Settings;
use kiroscribe_core::time::now_ms;
use kiroscribe_core::transcript::Segment;
use serde::Serialize;
use tauri::{Emitter, Manager};
use tokio::sync::{watch, Semaphore};
use tokio::time::{timeout_at, Instant};

use super::{CompanionState, EVENT_COMPANION_NOTICE, EVENT_COMPANION_UPDATED};
use crate::runtime::AppHandle;
use crate::state::AppState;

static REVISION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
enum Badge {
    Searching { target: String },
    NotFound { target: String },
    Found { result: CompanionResult },
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SegmentBadge {
    segment_id: i64,
    #[serde(flatten)]
    badge: Badge,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Listening {
    Listening,
    ApiKey,
    Limit,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LiveSnapshot {
    note_id: String,
    revision: u64,
    status: Option<Listening>,
    found_count: usize,
    badges: Vec<SegmentBadge>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Notice {
    message: String,
    open_settings: bool,
}

pub(crate) struct LiveCompanion {
    app: AppHandle,
    note_id: String,
    state: Mutex<Run>,
    slots: Arc<Semaphore>,
    #[cfg(all(test, feature = "e2e"))]
    pub(crate) search_timeout: Mutex<Duration>,
}

struct Run {
    recording: bool,
    enabled: bool,
    model: String,
    key: Option<String>,
    auth_rejected: bool,
    limits: Limits,
    revision: u64,
    /// 一時停止・停止・設定変更で中止するたびに進める。
    epoch: watch::Sender<u64>,
    badges: BTreeMap<i64, Badge>,
}

impl Run {
    fn status(&self) -> Option<Listening> {
        (self.recording && self.enabled).then(|| {
            if self.auth_rejected || self.key.is_none() {
                Listening::ApiKey
            } else if self.limits.reached() {
                Listening::Limit
            } else {
                Listening::Listening
            }
        })
    }

    fn accepts(&self, epoch: u64) -> bool {
        self.recording
            && self.enabled
            && !self.auth_rejected
            && self.key.is_some()
            && *self.epoch.borrow() == epoch
    }

    fn cancel(&mut self, keep_not_found: bool) {
        self.epoch.send_modify(|epoch| *epoch += 1);
        self.badges.retain(|_, badge| {
            if let Badge::Searching { target } = badge {
                if keep_not_found {
                    *badge = Badge::NotFound {
                        target: std::mem::take(target),
                    };
                } else {
                    return false;
                }
            }
            true
        });
    }
}

impl LiveCompanion {
    pub(crate) fn new(
        app: AppHandle,
        note_id: String,
        settings: &Settings,
        key: Option<String>,
    ) -> Self {
        Self {
            app,
            note_id,
            slots: Arc::new(Semaphore::new(CONCURRENT_SEARCHES)),
            #[cfg(all(test, feature = "e2e"))]
            search_timeout: Mutex::new(SEARCH_TIMEOUT),
            state: Mutex::new(Run {
                recording: false,
                enabled: settings.companion,
                model: settings.companion_model.clone(),
                key,
                auth_rejected: false,
                limits: Limits::default(),
                revision: 0,
                epoch: watch::channel(0).0,
                badges: BTreeMap::new(),
            }),
        }
    }

    pub(crate) fn resume(&self) {
        let mut run = self.state.lock().unwrap();
        if run.recording {
            return;
        }
        run.recording = true;
        if run.enabled && run.key.is_none() && !run.auth_rejected {
            self.log_stop(CompanionStopReason::MissingApiKey);
        }
        self.publish(&mut run);
    }

    pub(crate) fn pause(&self) {
        self.suspend(false);
    }

    pub(crate) fn stop(&self) {
        self.suspend(true);
    }

    fn suspend(&self, stopped: bool) {
        let mut run = self.state.lock().unwrap();
        if run.enabled && (run.recording || stopped) {
            self.log_stop(if stopped {
                CompanionStopReason::RecordingStopped
            } else {
                CompanionStopReason::Paused
            });
        }
        run.recording = false;
        run.cancel(false);
        if stopped {
            run.badges
                .retain(|_, badge| matches!(badge, Badge::Found { .. }));
        }
        self.publish(&mut run);
    }

    fn apply_settings(&self, run: &mut Run, settings: &Settings) {
        run.model.clone_from(&settings.companion_model);
        if run.enabled == settings.companion {
            return;
        }
        run.enabled = settings.companion;
        if !run.enabled {
            run.cancel(false);
            self.log_stop(CompanionStopReason::Disabled);
        } else if run.recording && run.key.is_none() && !run.auth_rejected {
            self.log_stop(CompanionStopReason::MissingApiKey);
        }
        self.publish(run);
    }

    pub(crate) fn apply_key(&self, key: Option<String>) {
        let mut run = self.state.lock().unwrap();
        let previous_status = run.status();
        if run.key.is_some() && key.is_none() {
            run.cancel(false);
            if run.enabled && run.recording && !run.auth_rejected {
                self.log_stop(CompanionStopReason::MissingApiKey);
            }
        }
        run.key = key;
        if run.status() != previous_status {
            self.publish(&mut run);
        }
    }

    pub(crate) fn snapshot(&self) -> LiveSnapshot {
        self.snapshot_of(&self.state.lock().unwrap())
    }

    fn snapshot_of(&self, run: &Run) -> LiveSnapshot {
        LiveSnapshot {
            note_id: self.note_id.clone(),
            revision: run.revision,
            status: run.status(),
            found_count: run
                .badges
                .values()
                .filter(|badge| matches!(badge, Badge::Found { .. }))
                .count(),
            badges: run
                .badges
                .iter()
                .map(|(&segment_id, badge)| SegmentBadge {
                    segment_id,
                    badge: badge.clone(),
                })
                .collect(),
        }
    }

    fn log_stop(&self, reason: CompanionStopReason) {
        crate::debug::record(&self.app, LogEvent::CompanionStopped { reason });
    }

    fn publish(&self, run: &mut Run) {
        run.revision = REVISION.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self
            .app
            .emit(EVENT_COMPANION_UPDATED, self.snapshot_of(run));
    }

    /// 停止・一時停止・設定の切り替えと、発言を保存して判定の対象にする順をそろえる。
    pub(crate) fn save_segment(
        self: &Arc<Self>,
        save: impl FnOnce() -> Result<Segment>,
    ) -> Result<()> {
        let run = self.state.lock().unwrap();
        let segment = save()?;
        if run.status() != Some(Listening::Listening) || !trigger::is_candidate(&segment.text) {
            return Ok(());
        }
        let client = ClaudeClient::new(run.key.as_deref().unwrap(), &run.model);
        let mut cancelled = run.epoch.subscribe();
        let epoch = *cancelled.borrow();
        let companion = self.clone();
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.changed() => {}
                _ = companion.respond(&client, &segment, epoch) => {}
            }
        });
        Ok(())
    }

    fn begin_ai(&self, op: AiOperation, epoch: u64) -> bool {
        let mut run = self.state.lock().unwrap();
        if !run.accepts(epoch) || !run.limits.begin(op) {
            return false;
        }
        crate::debug::record(&self.app, LogEvent::CompanionStarted { op });
        if run.limits.reached() {
            self.slots.close();
            self.log_stop(CompanionStopReason::Limit);
            self.publish(&mut run);
        }
        true
    }

    fn finish_ai<T>(
        &self,
        op: AiOperation,
        epoch: u64,
        result: Result<T>,
        outcome: impl FnOnce(&T) -> CompanionOutcome,
    ) -> Option<T> {
        let mut run = self.state.lock().unwrap();
        if !run.accepts(epoch) {
            return None;
        }
        match result {
            Ok(value) => {
                run.limits.succeeded();
                crate::debug::record(
                    &self.app,
                    LogEvent::CompanionFinished {
                        op,
                        outcome: outcome(&value),
                    },
                );
                Some(value)
            }
            Err(error) => {
                let diagnostic = error.diagnostic();
                crate::debug::record(&self.app, LogEvent::CompanionFailed { op, diagnostic });
                if let Some(status @ (401 | 403)) = diagnostic.status {
                    run.auth_rejected = true;
                    run.cancel(true);
                    self.log_stop(CompanionStopReason::AuthError);
                    self.publish(&mut run);
                    let _ = self.app.emit(
                        EVENT_COMPANION_NOTICE,
                        Notice {
                            message: format!(
                                "相棒を停止しました。API キーを確認してください（HTTP {status}）"
                            ),
                            open_settings: true,
                        },
                    );
                } else if run.limits.failed() {
                    let reason = failure_reason(diagnostic);
                    let _ = self.app.emit(
                        EVENT_COMPANION_NOTICE,
                        Notice {
                            message: format!("相棒: AI に問い合わせできませんでした（{reason}）"),
                            open_settings: false,
                        },
                    );
                }
                None
            }
        }
    }

    async fn respond(&self, client: &impl Assistant, segment: &Segment, epoch: u64) {
        let (current, input) = match read_context(&self.app, segment) {
            Ok(context) => context,
            Err(error) => {
                crate::debug::record(
                    &self.app,
                    LogEvent::CompanionFailed {
                        op: AiOperation::Judge,
                        diagnostic: error.diagnostic(),
                    },
                );
                return;
            }
        };
        if !self.begin_ai(AiOperation::Judge, epoch) {
            return;
        }
        let judge = self.finish_ai(
            AiOperation::Judge,
            epoch,
            client.judge(&input).await,
            |judgement| {
                if judgement.requested {
                    CompanionOutcome::Requested
                } else {
                    CompanionOutcome::NotRequested
                }
            },
        );
        let Some(judgement) = judge.filter(|judgement| judgement.requested) else {
            return;
        };
        let deadline = {
            let mut run = self.state.lock().unwrap();
            let now = Instant::now();
            if !run.accepts(epoch) || run.limits.already_requested(&judgement.target, now) {
                return;
            }
            run.badges.insert(
                segment.id,
                Badge::Searching {
                    target: judgement.target.clone(),
                },
            );
            self.publish(&mut run);
            #[cfg(all(test, feature = "e2e"))]
            let timeout = *self.search_timeout.lock().unwrap();
            #[cfg(not(all(test, feature = "e2e")))]
            let timeout = SEARCH_TIMEOUT;
            now + timeout
        };
        let found = self
            .search_and_select(client, segment, epoch, judgement.clone(), current, deadline)
            .await;
        let mut run = self.state.lock().unwrap();
        if !run.accepts(epoch) {
            return;
        }
        let mut badge = Badge::NotFound {
            target: judgement.target,
        };
        if let Some(found) = found {
            match self
                .app
                .state::<AppState>()
                .db()
                .save_companion_result(segment, found)
            {
                Ok(result) => {
                    crate::debug::record(&self.app, LogEvent::CompanionSuggested);
                    badge = Badge::Found { result };
                }
                Err(error) => crate::debug::record(
                    &self.app,
                    LogEvent::CompanionFailed {
                        op: AiOperation::Select,
                        diagnostic: error.diagnostic(),
                    },
                ),
            }
        }
        run.badges.insert(segment.id, badge);
        self.publish(&mut run);
    }

    async fn search_and_select(
        &self,
        client: &impl Assistant,
        segment: &Segment,
        epoch: u64,
        judgement: Judgement,
        current: CurrentNote,
        deadline: Instant,
    ) -> Option<Found> {
        let permit = timeout_at(deadline, self.slots.clone().acquire_owned())
            .await
            .ok()?
            .ok()?;
        let handle = self.app.clone();
        let target = judgement.target;
        let search = tokio::task::spawn_blocking(move || {
            let Some(companion) = handle.try_state::<CompanionState>() else {
                return (Vec::new(), permit);
            };
            let folders = handle
                .state::<AppState>()
                .db()
                .load_search_folders()
                .unwrap_or_default();
            let candidates = candidates::search(
                &companion.indexer,
                &judgement.terms,
                judgement.period,
                &folders,
                Some(&current),
                now_ms(),
            );
            // 打ち切った場合も、索引の検索が終わるまでは次の検索に枠を渡さない。
            (candidates, permit)
        });
        let (candidates, _permit) = timeout_at(deadline, search).await.ok()?.ok()?;
        if candidates.is_empty()
            || Instant::now() >= deadline
            || !self.begin_ai(AiOperation::Select, epoch)
        {
            return None;
        }
        let selection = timeout_at(deadline, client.select(&segment.text, &target, &candidates))
            .await
            .unwrap_or_else(|_| {
                Err(CoreError::http_with(
                    "相棒: 時間切れ",
                    ErrorKind::Timeout,
                    None,
                    None,
                ))
            })
            .map(|selection| ai::resolve(&selection, &candidates, &segment.text));
        self.finish_ai(AiOperation::Select, epoch, selection, |found| {
            if found.is_some() {
                CompanionOutcome::Found
            } else {
                CompanionOutcome::NotFound
            }
        })
        .flatten()
    }
}

/// 保存が完了した時点で、録音中の発言と保留中の処理にも設定を適用する。
pub(crate) fn save_settings(
    app: &AppHandle,
    state: &AppState,
    live: Option<&LiveCompanion>,
    settings: Settings,
) -> Result<(Option<Settings>, Settings)> {
    let live = live.map(|companion| (companion, companion.state.lock().unwrap()));
    let (before, saved) = {
        let db = state.db();
        let before = db.load_settings().ok();
        (before, db.save_settings(settings)?)
    };
    super::settings_changed(app, before.as_ref(), &saved);
    if let Some((companion, mut run)) = live {
        companion.apply_settings(&mut run, &saved);
    }
    Ok((before, saved))
}

fn read_context(app: &AppHandle, segment: &Segment) -> Result<(CurrentNote, JudgeInput)> {
    let state = app.state::<AppState>();
    let db = state.db();
    let note = db.get_note(&segment.note_id)?;
    let input = JudgeInput {
        note_title: note.title.clone(),
        speaker: segment.speaker,
        text: segment.text.clone(),
        previous: db.companion_context(segment)?,
    };
    Ok((
        CurrentNote {
            id: note.id,
            title: note.title,
            created_at: note.created_at,
        },
        input,
    ))
}

fn failure_reason(diagnostic: ErrorDiagnostic) -> String {
    if let Some(status) = diagnostic.status {
        return format!("HTTP {status}");
    }
    match diagnostic.kind {
        ErrorKind::Timeout => "時間切れ",
        ErrorKind::InvalidJson => "応答の形が違います",
        ErrorKind::Dns | ErrorKind::Tls | ErrorKind::Connect | ErrorKind::Network => "通信エラー",
        _ => "処理に失敗しました",
    }
    .into()
}
