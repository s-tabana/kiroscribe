//! 録音セッション。音声の取り込み（専用スレッド）と、音源ごとの処理スレッド・文字起こしワーカーを束ねる。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio::capture;
use crate::error::{CoreError, Result};
use crate::recorder::{run_transcription_worker_shared, spawn_source_thread, RecorderSink, SourceProcessor};
use crate::retry::RetryPolicy;
use crate::transcribe::Transcribe;
use crate::transcript::Speaker;

#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    pub mic_device_id: Option<String>,
    pub capture_system_audio: bool,
}

/// 録音の停止時に確認できた文字起こしの状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    Completed,
    Aborted,
    /// 中断後も同期処理が続き、発話が保存される可能性がある。
    StillRunning,
}

impl SessionEnd {
    pub fn can_remove_break(self) -> bool {
        self != Self::StillRunning
    }
}

pub struct RecordingSession {
    paused: Arc<AtomicBool>,
    stop_tx: Option<std::sync::mpsc::Sender<()>>,
    capture_thread: Option<JoinHandle<()>>,
    processor_threads: Vec<JoinHandle<()>>,
    workers: Vec<tokio::task::JoinHandle<()>>,
    sources: Vec<Speaker>,
}

impl RecordingSession {
    /// 録音を始める。音声デバイスは専用スレッドで開き、停止までそのスレッドが保持する
    /// （Windows の COM 初期化を UI スレッドや非同期ランタイムと混ぜないため）。
    pub fn start(
        options: SessionOptions,
        transcriber: Arc<dyn Transcribe>,
        sink: Arc<dyn RecorderSink>,
        runtime: &tokio::runtime::Handle,
    ) -> Result<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let capture_sink = sink.clone();
        let capture_thread = std::thread::Builder::new()
            .name("kiroscribe-capture".into())
            .spawn(move || {
                capture::serve(
                    options.mic_device_id.as_deref(),
                    options.capture_system_audio,
                    capture_sink,
                    stop_rx,
                    ready_tx,
                );
            })
            .map_err(|e| CoreError::audio(format!("録音スレッドを起動できません: {e}")))?;

        let sources = ready_rx
            .recv()
            .map_err(|_| CoreError::audio("録音スレッドが異常終了しました"))??;

        let paused = Arc::new(AtomicBool::new(false));
        // API キーの誤りは、音源ごとではなく録音 1 回につき 1 回だけ知らせる
        let auth_failed = Arc::new(AtomicBool::new(false));
        let mut processor_threads = Vec::new();
        let mut workers = Vec::new();
        let mut speakers = Vec::new();
        for source in sources {
            let (job_tx, job_rx) = tokio::sync::mpsc::unbounded_channel();
            let processor = SourceProcessor::new(
                source.speaker,
                source.sample_rate,
                paused.clone(),
                job_tx,
                sink.clone(),
            );
            processor_threads.push(spawn_source_thread(processor, source.frames));
            workers.push(runtime.spawn(run_transcription_worker_shared(
                job_rx,
                transcriber.clone(),
                sink.clone(),
                RetryPolicy::default(),
                auth_failed.clone(),
            )));
            speakers.push(source.speaker);
        }

        Ok(Self {
            paused,
            stop_tx: Some(stop_tx),
            capture_thread: Some(capture_thread),
            processor_threads,
            workers,
            sources: speakers,
        })
    }

    /// 取り込んでいる音源（自分・相手）。
    pub fn sources(&self) -> &[Speaker] {
        &self.sources
    }

    /// 開き直せなかった音源を、表示から外す。
    pub fn drop_source(&mut self, speaker: Speaker) {
        self.sources.retain(|source| *source != speaker);
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// 取り込みを止め、残っている発話の文字起こしがすべて終わるまで待つ。
    pub async fn stop(self) {
        let _ = self.stop_with_timeout(None).await;
    }

    /// 取り込みを止め、残っている発話の文字起こしが終わるまで待つ。
    /// 上限を指定したときは、中断後の終了確認もその時間に含める。
    pub async fn stop_with_timeout(mut self, timeout: Option<Duration>) -> SessionEnd {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let capture_thread = self.capture_thread.take();
        let processor_threads = std::mem::take(&mut self.processor_threads);
        let workers = std::mem::take(&mut self.workers);
        finish_session_handles(capture_thread, processor_threads, workers, timeout).await
    }
}

/// 取り込み・処理スレッドと文字起こしワーカーの終了を待つ（`timeout` があれば上限で打ち切る）。
async fn finish_session_handles(
    capture_thread: Option<JoinHandle<()>>,
    processor_threads: Vec<JoinHandle<()>>,
    mut workers: Vec<tokio::task::JoinHandle<()>>,
    timeout: Option<Duration>,
) -> SessionEnd {
    // スレッドの終了待ちは同期処理なので、非同期ランタイムを塞がないよう別スレッドで待つ
    let drain_threads = tokio::task::spawn_blocking(move || {
        if let Some(handle) = capture_thread {
            let _ = handle.join();
        }
        for handle in processor_threads {
            let _ = handle.join();
        }
    });
    let drain = async {
        let _ = drain_threads.await;
        wait_workers(&mut workers).await;
    };
    let Some(limit) = timeout else {
        drain.await;
        return SessionEnd::Completed;
    };

    // 残り時間のうち最大 100 ミリ秒を、中断後の保存の終了確認に使う。
    let deadline = tokio::time::Instant::now() + limit;
    let reserve = (limit / 4).min(Duration::from_millis(100));
    if tokio::time::timeout_at(deadline - reserve, drain).await.is_ok() {
        return SessionEnd::Completed;
    }
    for worker in &workers {
        worker.abort();
    }
    if tokio::time::timeout_at(deadline, wait_workers(&mut workers))
        .await
        .is_ok()
    {
        SessionEnd::Aborted
    } else {
        SessionEnd::StillRunning
    }
}

/// 中断後に同じ JoinHandle を再度待たないように、終了したものから取り除く。
async fn wait_workers(workers: &mut Vec<tokio::task::JoinHandle<()>>) {
    while let Some(worker) = workers.last_mut() {
        let _ = worker.await;
        workers.pop();
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        // stop() を呼ばずに破棄された場合も取り込みは止める
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{finish_session_handles, SessionEnd};

    // [TRY-012][TRN-023]
    #[tokio::test]
    async fn a_blocked_save_keeps_the_break_until_it_finishes() {
        use crate::{transcript::Speaker, Database};
        let db = Arc::new(std::sync::Mutex::new(Database::open_in_memory().unwrap()));
        let id = db.lock().unwrap().create_note().unwrap().id;
        db.lock()
            .unwrap()
            .add_segment(&id, Speaker::Me, 10, 11, "開始")
            .unwrap();
        let second = db.lock().unwrap().add_break_if_resumed(&id, 20).unwrap().unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        let (saved, done) = tokio::sync::oneshot::channel();
        let writer = db.clone();
        let note_id = id.clone();
        // 同期処理に入った発話の保存を、終了待ちが終わるまで止める。
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            blocked.recv().unwrap();
            writer
                .lock()
                .unwrap()
                .add_segment_in_round(&note_id, second.round, Speaker::Me, 21, 22, "保存中")
                .unwrap();
            saved.send(()).unwrap();
        });
        ready.await.unwrap();
        let result = finish_session_handles(None, vec![], vec![worker], Some(Duration::from_millis(100))).await;
        if result.can_remove_break() {
            db.lock().unwrap().remove_break_if_empty(second.id).unwrap();
        }
        resume.send(()).unwrap();
        done.await.unwrap();
        let db = db.lock().unwrap();
        assert_eq!(db.list_breaks(&id).unwrap(), [second]);
        assert_eq!(db.add_break_if_resumed(&id, 30).unwrap().unwrap().round, 3);
    }

    // [TRY-012][TRN-023]
    #[tokio::test]
    async fn stop_waits_for_aborted_workers_to_finish() {
        let worker = tokio::spawn(std::future::pending::<()>());
        let handle = worker.abort_handle();
        let completed = tokio::spawn(async {});
        let end = finish_session_handles(None, vec![], vec![worker, completed], Some(Duration::from_millis(500))).await;
        assert_eq!(end, SessionEnd::Aborted);
        assert!(end.can_remove_break());
        assert!(handle.is_finished());
    }

    // [TRY-012]
    #[tokio::test]
    async fn stop_waits_for_each_audio_thread_after_transcription_finishes() {
        for wait_for_capture in [true, false] {
            let (release, blocked) = std::sync::mpsc::channel();
            let (finished, done) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                if blocked.recv().is_ok() {
                    finished.send(()).unwrap();
                }
            });
            let (capture, processors) = if wait_for_capture {
                (Some(thread), vec![])
            } else {
                (None, vec![thread])
            };
            let worker = tokio::spawn(async {});
            let stop = finish_session_handles(capture, processors, vec![worker], Some(Duration::from_secs(2)));
            tokio::pin!(stop);
            assert!(tokio::time::timeout(Duration::from_millis(30), &mut stop)
                .await
                .is_err());
            release.send(()).unwrap();
            assert_eq!(stop.await, SessionEnd::Completed);
            done.try_recv().unwrap();
        }
    }

    // [TRY-012]
    #[tokio::test]
    async fn stop_without_timeout_waits_for_transcription_and_returns_completed() {
        let (release, blocked) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move { blocked.await.unwrap() });
        let stop = finish_session_handles(None, vec![], vec![worker], None);
        tokio::pin!(stop);
        assert!(futures_util::poll!(&mut stop).is_pending());
        release.send(()).unwrap();
        assert_eq!(stop.await, SessionEnd::Completed);
    }

    /// 上限時間内に取り込みスレッドと文字起こしワーカーが終われば Completed を返し、完了した処理の結果が残る。
    // [TRY-012]
    #[tokio::test]
    async fn finish_session_handles_completes_within_timeout() {
        let saved = Arc::new(AtomicUsize::new(0));
        let capture = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(20)));
        let processor = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(20)));
        let saved_worker = Arc::clone(&saved);
        let worker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            saved_worker.fetch_add(1, Ordering::SeqCst);
        });

        let completed = finish_session_handles(
            Some(capture),
            vec![processor],
            vec![worker],
            Some(Duration::from_secs(2)),
        )
        .await;
        assert_eq!(completed, SessionEnd::Completed);
        assert!(completed.can_remove_break());
        assert_eq!(saved.load(Ordering::SeqCst), 1);
    }

    /// 文字起こしワーカーが上限時間を超えたら待機を打ち切り、残りのワーカーを中断する。
    // [TRY-012]
    #[tokio::test]
    async fn finish_session_handles_aborts_workers_after_timeout() {
        let saved = Arc::new(AtomicUsize::new(0));
        let slow_finished = Arc::new(AtomicBool::new(false));
        let fast_saved = Arc::clone(&saved);
        let fast_worker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            fast_saved.fetch_add(1, Ordering::SeqCst);
        });
        let slow_flag = Arc::clone(&slow_finished);
        let slow_worker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            slow_flag.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let completed = finish_session_handles(
            None,
            Vec::new(),
            vec![fast_worker, slow_worker],
            Some(Duration::from_millis(120)),
        )
        .await;
        assert_eq!(completed, SessionEnd::Aborted);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(saved.load(Ordering::SeqCst), 1, "上限までに終わった発話は保存されている");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!slow_finished.load(Ordering::SeqCst), "上限を超えたワーカーは中断される");
    }

    /// 処理スレッドの終了待ち自体が上限を超えたときも、待機を打ち切ってワーカーを中断する。
    // [TRY-012]
    #[tokio::test]
    async fn finish_session_handles_aborts_when_threads_exceed_timeout() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker_finished = Arc::new(AtomicBool::new(false));
        let capture = std::thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        let flag = Arc::clone(&worker_finished);
        let worker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            flag.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let completed = finish_session_handles(
            Some(capture),
            Vec::new(),
            vec![worker],
            Some(Duration::from_millis(80)),
        )
        .await;
        let _ = release_tx.send(());
        assert_eq!(completed, SessionEnd::Aborted);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!worker_finished.load(Ordering::SeqCst));
    }
}
