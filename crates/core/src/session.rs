//! 録音セッション。音声の取り込み（専用スレッド）と、音源ごとの処理スレッド・文字起こしワーカーを束ねる。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio::capture;
use crate::error::{CoreError, Result};
use crate::recorder::{
    run_transcription_worker_shared, spawn_source_thread, AudioFrame, RecorderSink, SourceProcessor,
};
use crate::retry::RetryPolicy;
use crate::transcribe::Transcribe;
use crate::transcript::Speaker;

pub(crate) const IDLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    pub mic_device_id: Option<String>,
    pub capture_system_audio: bool,
}

pub struct RecordingSession {
    paused: Arc<AtomicBool>,
    stop_tx: Option<std::sync::mpsc::Sender<()>>,
    capture_thread: Option<JoinHandle<()>>,
    processor_threads: Vec<JoinHandle<()>>,
    workers: Vec<tokio::task::JoinHandle<()>>,
    sources: Vec<Speaker>,
}

fn spawn_recording_source(
    processor: SourceProcessor,
    frames: std::sync::mpsc::Receiver<AudioFrame>,
    capture_start: crate::time::Moment,
) -> JoinHandle<()> {
    spawn_source_thread(
        processor,
        frames,
        capture_start,
        IDLE_INTERVAL,
        crate::time::Moment::now,
    )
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
        let capture_start = crate::time::Moment::now();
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
            processor_threads.push(spawn_recording_source(
                processor,
                source.frames,
                capture_start,
            ));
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
    /// `timeout` を指定したときは、その時間内に終わらなければ残りの文字起こしワーカーを中断して `false` を返す。
    pub async fn stop_with_timeout(mut self, timeout: Option<Duration>) -> bool {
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
) -> bool {
    // スレッドの終了待ちは同期処理なので、非同期ランタイムを塞がないよう別スレッドで待つ
    let drain_threads = tokio::task::spawn_blocking(move || {
        if let Some(handle) = capture_thread {
            let _ = handle.join();
        }
        for handle in processor_threads {
            let _ = handle.join();
        }
    });
    let Some(limit) = timeout else {
        let _ = drain_threads.await;
        for worker in workers {
            let _ = worker.await;
        }
        return true;
    };
    let deadline = tokio::time::Instant::now() + limit;
    if tokio::time::timeout_at(deadline, drain_threads)
        .await
        .is_err()
    {
        for worker in &workers {
            worker.abort();
        }
        return false;
    }
    let wait_workers = async {
        for worker in &mut workers {
            let _ = worker.await;
        }
    };
    if tokio::time::timeout_at(deadline, wait_workers)
        .await
        .is_err()
    {
        for worker in &workers {
            worker.abort();
        }
        return false;
    }
    true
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

    use super::finish_session_handles;

    // [TRN-006]
    #[test]
    fn recording_checks_the_clock_every_quarter_second() {
        assert_eq!(super::IDLE_INTERVAL, Duration::from_millis(250));
    }

    // [TRN-006][TRN-016][REC-030]
    #[test]
    fn recording_source_uses_the_current_clock_while_waiting() {
        use super::{spawn_recording_source, AudioFrame, RecorderSink, SourceProcessor, Speaker};
        use std::sync::mpsc;

        struct Sink(mpsc::Sender<()>);
        impl RecorderSink for Sink {
            fn on_transcript(&self, _: Speaker, _: i64, _: i64, _: String) {}
            fn on_error(&self, message: String) {
                panic!("{message}");
            }
            fn on_level(&self, _: Speaker, level: f32) {
                if level == 0.0 {
                    let _ = self.0.send(());
                }
            }
        }

        let (tx, rx) = mpsc::channel();
        let (level, zero) = mpsc::channel();
        let (jobs, mut results) = tokio::sync::mpsc::unbounded_channel();
        let processor = SourceProcessor::new(
            Speaker::Them,
            16_000,
            Arc::new(AtomicBool::new(false)),
            jobs,
            Arc::new(Sink(level)),
        );
        // 最初の受信待ちで空きが 3 秒を超えるように、音声の末尾を 2.9 秒前にする。
        let end = crate::time::Moment::now().offset(-2_900);
        let samples = (0..24_000)
            .map(|i| if i % 4_800 < 3_200 { 0.3 } else { 0.001 })
            .collect();
        tx.send(AudioFrame {
            captured_at: end,
            samples,
        })
        .unwrap();
        let thread = spawn_recording_source(processor, rx, end.offset(-1_500));
        let reset = zero.recv_timeout(Duration::from_millis(950));
        let first = results.try_recv();
        drop(tx);
        thread.join().unwrap();
        reset.unwrap();
        assert_eq!(first.unwrap().started_at, end.wall_ms - 1_500);
    }

    /// 上限時間内に取り込みスレッドと文字起こしワーカーが終われば true を返し、完了した処理の結果が残る。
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
        assert!(completed);
        assert_eq!(saved.load(Ordering::SeqCst), 1);
    }

    /// 文字起こしワーカーが上限時間を超えたら待機を打ち切って false を返し、残りのワーカーを中断する。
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
        assert!(!completed);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            saved.load(Ordering::SeqCst),
            1,
            "上限までに終わった発話は保存されている"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !slow_finished.load(Ordering::SeqCst),
            "上限を超えたワーカーは中断される"
        );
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
        assert!(!completed);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!worker_finished.load(Ordering::SeqCst));
    }
}
