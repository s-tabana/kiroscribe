//! 録音から文字起こしまでのパイプライン（音声デバイスに依存しない部分）。
//!
//! ```text
//! 取り込み（音源ごと）─▶ SourceProcessor（16kHz 化・発話で区切る・WAV 化）
//!                         ─▶ 文字起こしワーカー（API 呼び出し・再試行）─▶ RecorderSink（保存・画面通知）
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::audio::chunker::{Chunk, Chunker, ChunkerConfig};
use crate::audio::dsp::{rms, Resampler};
use crate::audio::wav::encode_wav_mono_i16;
use crate::audio::TARGET_SAMPLE_RATE;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{
    AudioErrorKind, AudioOp, CoreError, ErrorDiagnostic, ErrorKind, IoErrorKind, ServiceName,
};
use crate::retry::{retry_async_with_attempt, RetryPolicy};
use crate::time::{CaptureClock, Moment};
use crate::transcribe::{continuation_prompt, decide_transcript, Transcribe, TranscriptDrop};
use crate::transcript::Speaker;

/// 録音中の問題の分類（ログに記録する値。画面向けの自由文は含めない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingErrorKind {
    TranscriptSaveFailed,
    TranscriptionFailed,
    AuthError,
    MicFallback,
    LoopbackSkipped,
    MicLost,
    Other,
}

/// 録音中の問題の構造化された診断情報。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingErrorReport {
    pub kind: RecordingErrorKind,
    pub speaker: Option<Speaker>,
    pub cause: Option<ErrorKind>,
    pub service: Option<ServiceName>,
    pub status: Option<u16>,
    pub sqlite_code: Option<i32>,
    pub io_kind: Option<IoErrorKind>,
    pub os_error: Option<i32>,
    pub audio_op: Option<AudioOp>,
    pub audio_error_kind: Option<AudioErrorKind>,
}

impl RecordingErrorReport {
    pub const fn new(kind: RecordingErrorKind) -> Self {
        Self {
            kind,
            speaker: None,
            cause: None,
            service: None,
            status: None,
            sqlite_code: None,
            io_kind: None,
            os_error: None,
            audio_op: None,
            audio_error_kind: None,
        }
    }

    pub const fn from_diagnostic(
        kind: RecordingErrorKind,
        speaker: Option<Speaker>,
        diag: ErrorDiagnostic,
    ) -> Self {
        Self {
            kind,
            speaker,
            cause: Some(diag.kind),
            service: diag.service,
            status: diag.status,
            sqlite_code: diag.sqlite_code,
            io_kind: diag.io_kind,
            os_error: diag.os_error,
            audio_op: diag.audio_op,
            audio_error_kind: diag.audio_error_kind,
        }
    }
}

/// 録音の結果を受け取る側（アプリでは DB 保存と画面への通知）。
pub trait RecorderSink: Send + Sync {
    fn on_transcript(&self, speaker: Speaker, started_at: i64, ended_at: i64, text: String);
    /// 文字起こし 1 件の結果（保存したか、捨てたか）。本文は渡さない。
    fn on_transcript_observed(&self, _observation: TranscriptObservation) {}
    /// 文字起こしの 1 回の API 呼び出し試行を始めるとき（音声データ量のみ）。
    fn on_transcription_attempt_started(&self, _bytes: usize) {}
    /// 文字起こしの 1 回の API 呼び出し試行が成功したとき（本文は渡さない）。
    fn on_transcription_attempt_succeeded(&self, _event: TranscriptionAttemptSuccess) {}
    /// 文字起こしの 1 回の API 呼び出し試行が失敗したとき（エラー本文は渡さない）。
    fn on_transcription_attempt_failed(&self, _event: TranscriptionAttemptFailure) {}
    /// 入力レベル（0.0〜1.0 目安）。約 0.1 秒ごと。
    fn on_level(&self, speaker: Speaker, level: f32);
    /// 録音は続けられるが知らせるべき問題。
    fn on_error(&self, message: String);
    /// 構造化された診断情報付きの問題通知。既定では [`Self::on_error`] に渡す。
    fn on_error_reported(&self, message: String, _report: RecordingErrorReport) {
        self.on_error(message);
    }
    /// API キーの誤り（HTTP 401・403）で、文字起こしを続けられなくなった。録音 1 回につき 1 回だけ呼ばれる。
    /// 既定では、ほかの問題と同じように知らせるだけ（録音を止めるのは、受け取る側の役目）。
    fn on_auth_error(&self, message: String) {
        self.on_error(message);
    }
    /// 構造化された診断情報付きの認証エラー通知。既定では [`Self::on_auth_error`] に渡す。
    fn on_auth_error_reported(&self, message: String, _report: RecordingErrorReport) {
        self.on_auth_error(message);
    }
    /// ストリームを作り直した結果。`restored` が false のときは、その音源を開き直せなかった。
    /// `reason` は `streamInvalidated`、`deviceUnavailable`、`defaultDeviceChanged`、`streamError`。
    /// cpal の異常から作り直したときは、その種類と取れた OS の番号を渡す。
    /// 既定の装置が変わったときは、どちらも無い。
    fn on_stream_rebuilt(
        &self,
        _speaker: Speaker,
        _reason: &str,
        _restored: bool,
        _audio_error_kind: Option<AudioErrorKind>,
        _os_error: Option<i32>,
    ) {
    }
    /// マイクを開き直せなかった。録音を止めるのは、受け取る側の役目。既定では知らせるだけ。
    fn on_capture_failed(&self, message: String) {
        self.on_error(message);
    }
    /// 構造化された診断情報付きのマイク喪失通知。既定では [`Self::on_capture_failed`] に渡す。
    fn on_capture_failed_reported(&self, message: String, _report: RecordingErrorReport) {
        self.on_capture_failed(message);
    }
    /// 相手の声を開き直せず、マイクだけで続けるとき。画面の音源から外すのは、受け取る側の役目。
    fn on_source_lost(&self, _speaker: Speaker) {}
    /// 発話を 1 つ区切った（文字起こしに回す前に呼ばれる）。`ended_at` は発話の終わりの時刻。
    /// 長い録音で、会議が続いているかを確かめる手がかりにする。既定では何もしない。
    fn on_speech(&self, _speaker: Speaker, _ended_at: Moment) {}
}

/// 取り込んだ音声のひとかたまり。`captured_at` は取り込み時点の時刻（かたまりの末尾）。
/// 処理が遅れても時刻がずれないよう、時刻は処理側ではなく取り込み側で付ける。
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub captured_at: Moment,
    pub samples: Vec<f32>,
}

#[derive(Debug)]
pub struct TranscribeJob {
    pub speaker: Speaker,
    pub started_at: i64,
    pub ended_at: i64,
    pub wav: Vec<u8>,
    /// 同じ発話を時間で分割した続き（TRN-004）なら true。
    pub continues_utterance: bool,
}

/// 文字起こしの 1 回の API 呼び出し試行が成功した記録。本文は含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptionAttemptSuccess {
    pub attempt: u32,
    pub max_attempts: u32,
    pub ms: i64,
    pub bytes: usize,
    pub chars: usize,
}

/// 文字起こしの 1 回の API 呼び出し試行が失敗した記録。エラー本文は含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptionAttemptFailure {
    pub attempt: u32,
    pub max_attempts: u32,
    pub will_retry: bool,
    pub ms: i64,
    pub bytes: usize,
    pub diagnostic: ErrorDiagnostic,
}

/// 文字起こし 1 件の記録。本文と `prompt` の文字列は持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptObservation {
    pub speaker: Speaker,
    pub started_at: i64,
    pub ended_at: i64,
    /// 前後の空白を除いた文字数
    pub chars: usize,
    /// 送った `prompt` の文字数。送っていないときは 0
    pub prompt_chars: usize,
    /// 捨てた理由。保存したときは `None`
    pub dropped: Option<TranscriptDrop>,
}

impl TranscriptObservation {
    /// デバッグ用のログに書く値。本文と `prompt` の文字列は入れない。
    pub fn log_fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("speaker".into(), json!(self.speaker.as_str()));
        fields.insert("startedAt".into(), json!(self.started_at));
        fields.insert("endedAt".into(), json!(self.ended_at));
        fields.insert("chars".into(), json!(self.chars));
        fields.insert("promptChars".into(), json!(self.prompt_chars));
        fields.insert("dropped".into(), json!(self.dropped));
        fields
    }
}

/// 実時間より音声が遅れたとみなす差。これを超えたら無音を補う。
const GAP_TOLERANCE_MS: i64 = 500;
/// 背景雑音の推定に使う 100 フレーム（各 30 ミリ秒）を超えたら区切り直す。
const LONG_GAP_MS: i64 = 3_000;
const LEVEL_INTERVAL_SAMPLES: usize = (TARGET_SAMPLE_RATE / 10) as usize;

/// 1 つの音源（マイクまたはシステム音声）の加工を担う。
pub struct SourceProcessor {
    speaker: Speaker,
    input_rate: u32,
    resampler: Resampler,
    chunker: Chunker,
    /// 区切りの時刻の基準（開始・再開後に最初に届いた音声の先頭時刻）。未確定なら None
    base_ms: Option<i64>,
    clock: CaptureClock,
    /// 基準時刻以降に受け取った入力サンプル数
    input_samples: u64,
    /// 最後の取り込み時刻。空きの前の発話を確定したら None に戻す。
    last_frame_end: Option<i64>,
    paused: Arc<AtomicBool>,
    was_paused: bool,
    jobs: mpsc::UnboundedSender<TranscribeJob>,
    sink: Arc<dyn RecorderSink>,
    level_sum: f32,
    level_count: usize,
}

impl SourceProcessor {
    pub fn new(
        speaker: Speaker,
        input_rate: u32,
        paused: Arc<AtomicBool>,
        jobs: mpsc::UnboundedSender<TranscribeJob>,
        sink: Arc<dyn RecorderSink>,
    ) -> Self {
        Self {
            speaker,
            input_rate,
            resampler: Resampler::new(input_rate, TARGET_SAMPLE_RATE),
            chunker: Chunker::new(ChunkerConfig::default()),
            base_ms: None,
            clock: CaptureClock::default(),
            input_samples: 0,
            last_frame_end: None,
            was_paused: paused.load(Ordering::SeqCst),
            paused,
            jobs,
            sink,
            level_sum: 0.0,
            level_count: 0,
        }
    }

    /// 発話を先に確定し、次の区間の時刻は音声が届いてから決める。
    fn observe_idle(&mut self, now: Moment) {
        let now = self.clock.observe(now);
        let (Some(base), Some(last)) = (self.base_ms, self.last_frame_end) else {
            return;
        };
        // 同時に届いた音声の長さも、補完しない短い空きも、受信待ちに含めない。
        let end = last.max(base + self.samples_to_ms(self.input_samples));
        if now - end > LONG_GAP_MS {
            self.finish_before_gap();
            self.last_frame_end = None;
        }
    }

    /// 取り込んだモノラル音声（入力のサンプルレートのまま）を処理する。
    pub fn process(&mut self, frame: &AudioFrame) {
        let captured_at = self.clock.observe(frame.captured_at);
        if self.paused.load(Ordering::SeqCst) {
            if !self.was_paused {
                // 一時停止した時点までの発話は確定させる。一時停止中の音声は捨てる
                self.flush();
                self.was_paused = true;
                self.last_frame_end = None;
                self.sink.on_level(self.speaker, 0.0);
            }
            return;
        }
        if self.was_paused {
            self.resampler.reset();
            self.chunker.reset();
            self.base_ms = None;
            self.was_paused = false;
        }

        let gap_finalized = self.base_ms.is_some() && self.last_frame_end.is_none();
        self.last_frame_end = Some(captured_at);
        let samples = &frame.samples;
        let frame_ms = self.samples_to_ms(samples.len() as u64);
        let base = *self.base_ms.get_or_insert_with(|| {
            self.input_samples = 0;
            captured_at - frame_ms
        });

        // ループバックでは、無音の間は音声が届かない。
        let audio_end_ms = base + self.samples_to_ms(self.input_samples) + frame_ms;
        let gap = captured_at - audio_end_ms;
        if gap > LONG_GAP_MS {
            if !gap_finalized {
                self.finish_before_gap();
            }
            let frame_start = captured_at - frame_ms;
            let prefix_ms = self.chunker.reset_after_gap(frame_start - base);
            self.restart_after_gap(frame_start, prefix_ms);
        } else if gap > GAP_TOLERANCE_MS {
            // 先に発話を確定した場合も、実際の空きで雑音と語頭の余白を更新する。
            let missing = (gap as u64 * self.input_rate as u64 / 1000) as usize;
            self.feed(&vec![0.0; missing]);
        } else if gap_finalized {
            self.chunker.reset();
            self.restart_after_gap(captured_at - frame_ms, 0);
        }
        self.feed(samples);
    }

    fn finish_before_gap(&mut self) {
        let tail = self.resampler.drain_tail();
        for chunk in self.chunker.finish_before_gap(&tail) {
            self.send(chunk);
        }
    }

    fn restart_after_gap(&mut self, frame_start: i64, prefix_ms: i64) {
        self.resampler.reset();
        self.base_ms = Some(frame_start - prefix_ms);
        self.input_samples = (prefix_ms as u64 * u64::from(self.input_rate)).div_ceil(1000);
        self.level_sum = 0.0;
        self.level_count = 0;
        self.sink.on_level(self.speaker, 0.0);
    }

    fn feed(&mut self, samples: &[f32]) {
        self.input_samples += samples.len() as u64;
        let resampled = self.resampler.process(samples);
        self.update_level(&resampled);
        for chunk in self.chunker.push(&resampled) {
            self.send(chunk);
        }
    }

    fn samples_to_ms(&self, samples: u64) -> i64 {
        (samples * 1000 / self.input_rate as u64) as i64
    }

    fn update_level(&mut self, samples: &[f32]) {
        for chunk in samples.chunks(LEVEL_INTERVAL_SAMPLES) {
            self.level_sum += rms(chunk).powi(2) * chunk.len() as f32;
            self.level_count += chunk.len();
            if self.level_count >= LEVEL_INTERVAL_SAMPLES {
                let level = (self.level_sum / self.level_count as f32).sqrt();
                self.sink.on_level(self.speaker, level);
                self.level_sum = 0.0;
                self.level_count = 0;
            }
        }
    }

    fn flush(&mut self) {
        if let Some(chunk) = self.chunker.flush() {
            self.send(chunk);
        }
    }

    fn send(&self, chunk: Chunk) {
        let Some(base) = self.base_ms else { return };
        let to_ms = |sample: u64| base + (sample * 1000 / TARGET_SAMPLE_RATE as u64) as i64;
        let job = TranscribeJob {
            speaker: self.speaker,
            started_at: to_ms(chunk.start_sample),
            ended_at: to_ms(chunk.end_sample()),
            wav: encode_wav_mono_i16(&chunk.samples, TARGET_SAMPLE_RATE),
            continues_utterance: chunk.continues_utterance,
        };
        self.sink
            .on_speech(job.speaker, self.clock.speech_end(job.ended_at));
        // 受け手が先に終わっている（停止処理中）なら捨ててよい
        let _ = self.jobs.send(job);
    }

    /// 取り込み終了時に、途中の発話を確定させる。
    pub fn finish(&mut self) {
        if !self.was_paused {
            self.flush();
        }
        self.sink.on_level(self.speaker, 0.0);
    }
}

/// 取り込みスレッドから届く音声を処理する専用スレッドを起動する。送信側が閉じたら終了する。
pub fn spawn_source_thread(
    mut processor: SourceProcessor,
    frames: std::sync::mpsc::Receiver<AudioFrame>,
    capture_start: Moment,
    interval: std::time::Duration,
    now: impl Fn() -> Moment + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let name = format!("kiroscribe-audio-{}", processor.speaker.as_str());
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            use std::sync::mpsc::RecvTimeoutError;
            processor.observe_idle(capture_start);
            let mut received_audio = false;

            loop {
                match frames.recv_timeout(interval) {
                    Ok(frame) => {
                        processor.process(&frame);
                        received_audio = true;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        processor.observe_idle(now());
                        if received_audio {
                            processor.sink.on_level(processor.speaker, 0.0);
                            received_audio = false;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            processor.finish();
        })
        .expect("音声処理スレッドを起動できませんでした")
}

fn clock_label(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

/// 1 音源ぶんの文字起こしを順番に処理する。ジョブの送信側がすべて閉じたら終了する。
pub async fn run_transcription_worker(
    jobs: mpsc::UnboundedReceiver<TranscribeJob>,
    transcriber: Arc<dyn Transcribe>,
    sink: Arc<dyn RecorderSink>,
    policy: RetryPolicy,
) {
    let auth_failed = Arc::new(AtomicBool::new(false));
    run_transcription_worker_shared(jobs, transcriber, sink, policy, auth_failed).await;
}

/// [`run_transcription_worker`] と同じ。`auth_failed` は、同じ録音のほかの音源（自分・相手）のワーカーと共有する印で、
/// どれかの音源で API キーの誤りが分かったら、知らせは 1 回だけ出し、どの音源も以降の発話を送らない。
pub async fn run_transcription_worker_shared(
    mut jobs: mpsc::UnboundedReceiver<TranscribeJob>,
    transcriber: Arc<dyn Transcribe>,
    sink: Arc<dyn RecorderSink>,
    policy: RetryPolicy,
    auth_failed: Arc<AtomicBool>,
) {
    let mut previous_saved = String::new();
    // 時間で分割した続きに渡す、直前のチャンクの本文。保存していないときは渡さない。
    let mut previous_chunk: Option<String> = None;
    while let Some(job) = jobs.recv().await {
        if auth_failed.load(Ordering::SeqCst) {
            continue;
        }
        let prompt = continuation_prompt(job.continues_utterance, previous_chunk.as_deref());
        let prompt_chars = prompt
            .as_ref()
            .map(|text| text.chars().count())
            .unwrap_or(0);
        let bytes = job.wav.len();
        let result = retry_async_with_attempt(
            &policy,
            |info| {
                let transcriber = Arc::clone(&transcriber);
                let sink = Arc::clone(&sink);
                let wav = job.wav.clone();
                let prompt = prompt.clone();
                async move {
                    let started = std::time::Instant::now();
                    sink.on_transcription_attempt_started(bytes);
                    let attempt_result = transcriber.transcribe(wav, prompt).await;
                    let ms = started.elapsed().as_millis() as i64;
                    match &attempt_result {
                        Ok(text) => {
                            sink.on_transcription_attempt_succeeded(TranscriptionAttemptSuccess {
                                attempt: info.attempt,
                                max_attempts: info.max_attempts,
                                ms,
                                bytes,
                                chars: text.chars().count(),
                            })
                        }
                        Err(err) => {
                            sink.on_transcription_attempt_failed(TranscriptionAttemptFailure {
                                attempt: info.attempt,
                                max_attempts: info.max_attempts,
                                will_retry: info.will_retry(err),
                                ms,
                                bytes,
                                diagnostic: err.diagnostic(),
                            })
                        }
                    }
                    attempt_result
                }
            },
            |_, _| {},
        )
        .await;
        match result {
            Ok(text) => {
                let duration_ms = job.ended_at.saturating_sub(job.started_at);
                let decision =
                    decide_transcript(&text, transcriber.language(), &previous_saved, duration_ms);
                sink.on_transcript_observed(TranscriptObservation {
                    speaker: job.speaker,
                    started_at: job.started_at,
                    ended_at: job.ended_at,
                    chars: text.trim().chars().count(),
                    prompt_chars,
                    dropped: decision.as_ref().err().copied(),
                });
                match decision {
                    Ok(text) => {
                        previous_saved = text.clone();
                        previous_chunk = Some(text.clone());
                        sink.on_transcript(job.speaker, job.started_at, job.ended_at, text);
                    }
                    Err(_) => previous_chunk = None,
                }
            }
            Err(
                err @ CoreError::Api {
                    status: 401 | 403, ..
                },
            ) => {
                previous_chunk = None;
                // キーが無効なら以降も失敗するので、一度だけ知らせて残りは送らない
                // （もう一方の音源が先に知らせていたら、重ねて知らせない）
                if !auth_failed.swap(true, Ordering::SeqCst) {
                    let report = RecordingErrorReport::from_diagnostic(
                        RecordingErrorKind::AuthError,
                        Some(job.speaker),
                        err.diagnostic(),
                    );
                    sink.on_auth_error_reported(
                        format!("文字起こしを停止しました。API キーを確認してください（{err}）"),
                        report,
                    );
                }
            }
            Err(err) => {
                previous_chunk = None;
                let report = RecordingErrorReport::from_diagnostic(
                    RecordingErrorKind::TranscriptionFailed,
                    Some(job.speaker),
                    err.diagnostic(),
                );
                sink.on_error_reported(
                    format!(
                        "{}の発話（{}〜）を文字起こしできませんでした: {err}",
                        job.speaker.label(),
                        clock_label(job.started_at)
                    ),
                    report,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::error::Result;
    use crate::recording_check::{
        CheckAction, EndSign, RecordingCheck, RecordingTime, Signals, Silence,
    };
    use crate::transcribe::{BoxFuture, SHORT_REPEAT_MS};

    #[derive(Default)]
    struct TestSink {
        transcripts: Mutex<Vec<(Speaker, i64, i64, String)>>,
        levels: Mutex<Vec<(Speaker, f32)>>,
        errors: Mutex<Vec<String>>,
        speech: Mutex<Vec<(Speaker, i64)>>,
        last_speech: Mutex<Option<Moment>>,
        observations: Mutex<Vec<TranscriptObservation>>,
        attempt_started: Mutex<Vec<usize>>,
        attempt_succeeded: Mutex<Vec<TranscriptionAttemptSuccess>>,
        attempt_failed: Mutex<Vec<TranscriptionAttemptFailure>>,
    }

    impl RecorderSink for TestSink {
        fn on_transcript(&self, speaker: Speaker, started_at: i64, ended_at: i64, text: String) {
            self.transcripts
                .lock()
                .unwrap()
                .push((speaker, started_at, ended_at, text));
        }
        fn on_transcript_observed(&self, observation: TranscriptObservation) {
            self.observations.lock().unwrap().push(observation);
        }
        fn on_transcription_attempt_started(&self, bytes: usize) {
            self.attempt_started.lock().unwrap().push(bytes);
        }
        fn on_transcription_attempt_succeeded(&self, event: TranscriptionAttemptSuccess) {
            self.attempt_succeeded.lock().unwrap().push(event);
        }
        fn on_transcription_attempt_failed(&self, event: TranscriptionAttemptFailure) {
            self.attempt_failed.lock().unwrap().push(event);
        }
        fn on_level(&self, speaker: Speaker, level: f32) {
            self.levels.lock().unwrap().push((speaker, level));
        }
        fn on_error(&self, message: String) {
            self.errors.lock().unwrap().push(message);
        }
        fn on_speech(&self, speaker: Speaker, ended_at: Moment) {
            self.speech
                .lock()
                .unwrap()
                .push((speaker, ended_at.wall_ms));
            *self.last_speech.lock().unwrap() = Some(ended_at);
        }
    }

    /// 呼ばれた順に「発話1」「発話2」…を返す偽の文字起こし。
    #[derive(Default)]
    struct FakeTranscriber {
        calls: Mutex<Vec<Option<String>>>,
        fail_status: Option<u16>,
    }

    impl Transcribe for FakeTranscriber {
        fn language(&self) -> &str {
            ""
        }

        fn transcribe(
            &self,
            wav: Vec<u8>,
            prompt: Option<String>,
        ) -> BoxFuture<'_, Result<String>> {
            Box::pin(async move {
                assert_eq!(&wav[0..4], b"RIFF");
                let mut calls = self.calls.lock().unwrap();
                calls.push(prompt);
                match self.fail_status {
                    Some(status) => Err(CoreError::Api {
                        service: "test",
                        status,
                        message: "fail".into(),
                    }),
                    None => Ok(format!("発話{}。", calls.len())),
                }
            })
        }
    }

    const RATE: u32 = 48_000;
    const T0: i64 = 1_700_000_000_000;

    /// 話し声に近い信号（200ms 発声 + 100ms 弱音の繰り返し）。一定音は背景雑音とみなされるため
    fn tone(seconds: f32) -> Vec<f32> {
        (0..(RATE as f32 * seconds) as usize)
            .map(|i| {
                let s = 0.3 * (2.0 * std::f32::consts::PI * 200.0 * i as f32 / RATE as f32).sin();
                if (i as u64 * 1000 / RATE as u64) % 300 < 200 {
                    s
                } else {
                    s * 0.02
                }
            })
            .collect()
    }

    fn silence(seconds: f32) -> Vec<f32> {
        vec![0.0; (RATE as f32 * seconds) as usize]
    }

    struct Harness {
        clock: Arc<AtomicI64>,
        shift: i64,
        paused: Arc<AtomicBool>,
        sink: Arc<TestSink>,
        processor: SourceProcessor,
        jobs: mpsc::UnboundedReceiver<TranscribeJob>,
    }

    fn harness(speaker: Speaker) -> Harness {
        harness_with_rate(speaker, RATE)
    }

    fn harness_with_rate(speaker: Speaker, input_rate: u32) -> Harness {
        let clock = Arc::new(AtomicI64::new(T0));
        let paused = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(TestSink::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let processor = SourceProcessor::new(speaker, input_rate, paused.clone(), tx, sink.clone());
        Harness {
            clock,
            shift: 0,
            paused,
            sink,
            processor,
            jobs: rx,
        }
    }

    impl Harness {
        /// 10ms ずつ実時間を進めながら、取り込み時刻付きで音声を入れる（実際の取り込みと同じ）
        fn play(&mut self, audio: &[f32]) {
            self.play_in_blocks(audio, 10);
        }

        fn play_in_blocks(&mut self, audio: &[f32], block_ms: i64) {
            for block in audio.chunks((i64::from(RATE) * block_ms / 1000) as usize) {
                let captured_at = self.clock.fetch_add(block_ms, Ordering::SeqCst) + block_ms;
                self.processor.process(&AudioFrame {
                    captured_at: Moment::simulated(captured_at + self.shift, captured_at),
                    samples: block
                        .iter()
                        .step_by((RATE / self.processor.input_rate) as usize)
                        .copied()
                        .collect(),
                });
            }
        }

        fn idle(&mut self, delta_ms: i64) {
            self.shift += delta_ms.min(0);
            let elapsed = delta_ms.max(0);
            let now = self.clock.fetch_add(elapsed, Ordering::SeqCst) + elapsed;
            self.processor
                .observe_idle(Moment::simulated(now + self.shift, now));
        }

        fn drain_jobs(&mut self) -> Vec<TranscribeJob> {
            let mut jobs = Vec::new();
            while let Ok(job) = self.jobs.try_recv() {
                jobs.push(job);
            }
            jobs
        }
    }

    // [TRN-016][TRN-006]
    #[test]
    fn idle_finalizes_once_before_the_next_frame_for_both_sources() {
        for speaker in [Speaker::Me, Speaker::Them] {
            let mut h = harness(speaker);
            let mut reference = harness(speaker);
            for run in [&mut h, &mut reference] {
                run.play(&tone(3.0));
            }
            h.idle(3_000);
            assert!(h.jobs.is_empty());
            h.idle(250);
            let first = h.jobs.try_recv().expect("次の音声を待たずに確定する");
            h.idle(596_750);
            reference.clock.fetch_add(600_000, Ordering::SeqCst);
            for run in [&mut h, &mut reference] {
                run.play(&tone(1.2));
                run.processor.finish();
            }
            let expected = reference.drain_jobs();
            assert_eq!(expected.len(), 2);
            assert_eq!(first.speaker, speaker);
            assert_eq!(first.started_at, expected[0].started_at);
            assert_eq!(first.ended_at, expected[0].ended_at);
            assert!(first.wav == expected[0].wav);
            assert!(!first.continues_utterance);
            let rest = h.drain_jobs();
            assert_eq!(rest.len(), 1);
            assert_eq!(rest[0].started_at, expected[1].started_at);
            assert_eq!(rest[0].ended_at, expected[1].ended_at);
            assert!(rest[0].wav == expected[1].wav);
            assert!(!rest[0].continues_utterance);
        }
    }

    // [TRN-016][TRN-006]
    #[test]
    fn idle_waits_three_seconds_from_the_last_capture() {
        let mut h = harness(Speaker::Me);
        h.play(&tone(1.5));
        h.idle(500);
        h.play(&tone(0.3));
        h.idle(3_000);
        assert!(h.jobs.is_empty());
        h.idle(250);
        assert_eq!(h.jobs.len(), 1);
    }

    // [TRN-006][TRN-016]
    #[test]
    fn idle_counts_from_the_audio_end_when_frames_arrive_together() {
        let mut h = harness_with_rate(Speaker::Them, TARGET_SAMPLE_RATE);
        h.play(&tone(1.5));
        // まとめて届いた音声では、取り込み時刻よりサンプルの末尾が先になる。
        for samples in tone(3.0).chunks((RATE / 100) as usize) {
            h.processor.process(&AudioFrame {
                captured_at: Moment::simulated(T0 + 1_500, T0 + 1_500),
                samples: samples.iter().step_by(3).copied().collect(),
            });
        }
        h.idle(3_250);
        assert!(h.jobs.is_empty());
        h.play(&tone(1.5));
        h.idle(3_250);
        assert_eq!(h.jobs.len(), 1);
        h.processor.finish();
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].started_at, T0);
        assert!(jobs[0].ended_at >= T0 + 6_000);
    }

    // [REC-007][TRN-016]
    #[test]
    fn idle_before_pause_preserves_the_noise_estimate_on_resume() {
        let record = |timeout| {
            let mut h = harness_with_rate(Speaker::Me, TARGET_SAMPLE_RATE);
            h.play(&vec![0.05; RATE as usize * 4]);
            let noisy = |gain: f32| -> Vec<f32> {
                tone(1.5).into_iter().map(|v| v * gain + 0.05).collect()
            };
            h.play(&noisy(1.0));
            if timeout {
                h.idle(3_250);
            } else {
                h.clock.fetch_add(3_250, Ordering::SeqCst);
            }
            h.paused.store(true, Ordering::SeqCst);
            h.play(&silence(0.1));
            h.paused.store(false, Ordering::SeqCst);
            h.play(&noisy(0.1));
            h.play(&noisy(1.0));
            h.processor.finish();
            let jobs = h.drain_jobs();
            assert_eq!(jobs.len(), 2);
            jobs.into_iter().last().unwrap()
        };
        let expected = record(false);
        let actual = record(true);
        assert_eq!(actual.started_at, expected.started_at);
        assert_eq!(actual.ended_at, expected.ended_at);
        assert!(actual.wav == expected.wav);
    }

    fn check_short_gap_after_idle(
        noise: f32,
        before_seconds: f32,
        gap: i64,
        wait: i64,
        block_ms: i64,
        expected_start: i64,
    ) {
        let mut before = if noise > 0.0 {
            vec![noise; RATE as usize * 4]
        } else {
            Vec::new()
        };
        before.extend(tone(before_seconds).into_iter().map(|v| v + noise));
        let gain = if noise > 0.0 { 0.08 / 0.3 } else { 1.0 };
        let duration = if block_ms == 20 {
            1.0
        } else {
            block_ms as f32 / 1000.0
        };
        let after: Vec<_> = tone(duration).into_iter().map(|v| v * gain).collect();

        for rate in [TARGET_SAMPLE_RATE, RATE] {
            let record = |timeout| {
                let mut h = harness_with_rate(Speaker::Them, rate);
                h.play_in_blocks(&before, 20);
                let end = h.clock.load(Ordering::SeqCst);
                if timeout {
                    h.processor
                        .observe_idle(Moment::simulated(end + wait, end + wait));
                    assert_eq!(h.jobs.len(), 1);
                }
                h.clock.store(end + gap, Ordering::SeqCst);
                h.play_in_blocks(&after, block_ms);
                h.processor.finish();
                h.drain_jobs()
            };
            let expected = record(false);
            let actual = record(true);
            assert_eq!(expected.len(), 2);
            assert_eq!(actual.len(), 2);
            assert_eq!(actual[1].started_at, T0 + expected_start);
            for (job, original) in actual.iter().zip(expected) {
                assert_eq!(job.started_at, original.started_at);
                assert_eq!(job.ended_at, original.ended_at);
                assert_eq!(job.continues_utterance, original.continues_utterance);
                assert!(job.wav == original.wav);
            }
        }
    }

    // [TRN-005][TRN-016]
    #[test]
    fn short_gap_after_idle_keeps_quiet_speech() {
        check_short_gap_after_idle(0.05, 1.5, 2_990, 3_005, 20, 8_190);
    }

    // [TRN-005][TRN-016]
    #[test]
    fn short_gap_after_idle_keeps_preroll() {
        check_short_gap_after_idle(0.0, 1.5, 2_990, 3_005, 20, 4_170);
    }

    // [TRN-005][TRN-016]
    #[test]
    fn short_gap_after_idle_keeps_quiet_batch() {
        check_short_gap_after_idle(0.05, 1.5, 2_050, 3_240, 1_200, 7_230);
    }

    // [TRN-005][TRN-007][TRN-016]
    #[test]
    fn short_gap_after_idle_does_not_reuse_the_filter_tail() {
        check_short_gap_after_idle(0.0, 1.52, 1_000, 3_250, 3_500, 2_220);
    }

    /// 発話の後の時間切れの確定と 2 秒の空きを繰り返し、時間切れの無い場合と結果を比べる。
    fn check_later_chunks_after_idle(utterances: &[f32], expected_continues: &[bool]) {
        for rate in [TARGET_SAMPLE_RATE, RATE] {
            let record = |timeout| {
                let mut h = harness_with_rate(Speaker::Them, rate);
                for (index, &seconds) in utterances.iter().enumerate() {
                    if index > 0 {
                        let end = h.clock.load(Ordering::SeqCst);
                        if timeout {
                            h.processor
                                .observe_idle(Moment::simulated(end + 3_250, end + 3_250));
                            assert_eq!(h.jobs.len(), index, "{rate}");
                        }
                        h.clock.store(end + 2_000, Ordering::SeqCst);
                    }
                    h.play_in_blocks(&tone(seconds), 20);
                }
                h.processor.finish();
                h.drain_jobs()
            };
            let (actual, expected) = (record(true), record(false));
            assert_eq!(actual.len(), expected_continues.len(), "{rate}");
            assert_eq!(expected.len(), expected_continues.len(), "{rate}");
            for (index, (job, reference)) in actual.iter().zip(expected).enumerate() {
                assert_eq!(job.started_at, reference.started_at, "{rate} {index}");
                assert_eq!(job.ended_at, reference.ended_at, "{rate} {index}");
                assert_eq!(
                    job.continues_utterance, expected_continues[index],
                    "{rate} {index}"
                );
                assert_eq!(
                    reference.continues_utterance, expected_continues[index],
                    "{rate} {index}"
                );
                assert!(job.wav == reference.wav, "{rate} {index}");
            }
        }
    }

    // [TRN-006][TRN-016]
    #[test]
    fn a_second_idle_confirmation_keeps_capture_times() {
        check_later_chunks_after_idle(&[1.5, 1.5, 1.5], &[false, false, false]);
    }

    // [TRN-004][TRN-006][TRN-016]
    #[test]
    fn a_max_length_split_after_idle_keeps_capture_times() {
        check_later_chunks_after_idle(&[1.5, 27.0], &[false, false, true]);
    }

    // [TRN-005][TRN-016][TRN-006][TRN-010]
    #[test]
    fn idle_then_delayed_batch_preserves_audio_and_capture_times() {
        // 語頭の余白は、発話の先頭を含む30ミリ秒の判定区間から300ミリ秒前まで。
        for (gap, prefix_ms) in [(0, 0), (500, 0), (2_000, 320), (3_000, 300)] {
            let mut h = harness_with_rate(Speaker::Them, TARGET_SAMPLE_RATE);
            h.play(&tone(1.5));
            h.idle(3_250);
            assert_eq!(h.jobs.len(), 1);
            let samples: Vec<_> = tone(4.2).into_iter().step_by(3).collect();
            let start = T0 + 1_500 + gap;
            h.processor.process(&AudioFrame {
                captured_at: Moment::simulated(start + 4_200, start + 4_200),
                samples: samples.clone(),
            });
            h.processor.finish();
            let jobs = h.drain_jobs();
            assert_eq!(jobs.len(), 2);
            let second = &jobs[1];
            assert!(!second.continues_utterance);
            assert_eq!(second.started_at, start - prefix_ms);
            assert_eq!(second.ended_at, start + 4_200);
            let mut expected = vec![0.0; prefix_ms as usize * 16];
            expected.extend(samples);
            assert!(second.wav == encode_wav_mono_i16(&expected, TARGET_SAMPLE_RATE));
        }
    }

    // [TRN-016][REC-007][REC-009][TRN-006]
    #[test]
    fn idle_across_pause_rollback_and_stop_reports_each_source_once() {
        for stop_after_timeout in [false, true] {
            let mut them = harness(Speaker::Them);
            let mut me = harness(Speaker::Me);
            them.play(&tone(1.5));
            me.play(&tone(1.5));
            them.idle(2_000);
            them.idle(-30_000);
            them.idle(1_250);
            me.play(&tone(3.25));
            assert_eq!(them.jobs.len(), 1);
            assert!(me.jobs.is_empty());
            me.processor.finish();
            assert_eq!(me.drain_jobs().len(), 1);

            them.paused.store(true, Ordering::SeqCst);
            them.idle(4_000);
            them.play(&tone(1.5));
            them.paused.store(false, Ordering::SeqCst);
            them.idle(4_000);
            them.play(&tone(1.5));
            them.idle(if stop_after_timeout { 3_250 } else { 3_000 });
            assert_eq!(them.jobs.len(), if stop_after_timeout { 2 } else { 1 });
            them.processor.finish();
            let jobs = them.drain_jobs();
            assert_eq!(jobs.len(), 2);
            assert_eq!(jobs[0].started_at, T0);
            assert_eq!(jobs[1].started_at, T0 + 14_250);
            assert!(jobs.iter().all(|job| !job.continues_utterance));
            assert_eq!(
                *them.sink.speech.lock().unwrap(),
                [
                    (Speaker::Them, jobs[0].ended_at),
                    (Speaker::Them, jobs[1].ended_at),
                ]
            );
        }
    }

    // [TRN-004][TRN-006][TRN-010]
    #[test]
    fn repeated_long_gaps_match_received_silence() {
        let noise = |seconds: f32, amp: f32| -> Vec<f32> {
            let mut seed = 7u32;
            silence(seconds)
                .iter()
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * amp
                })
                .collect()
        };
        let mix = |seconds: f32, amp: f32| -> Vec<f32> {
            tone(seconds)
                .iter()
                .zip(noise(seconds, amp))
                .map(|(a, b)| a + b)
                .collect()
        };

        let audio = [
            tone(25.0),
            mix(4.0, 0.03),
            noise(4.0, 0.06),
            tone(1.53)
                .iter()
                .zip(noise(1.53, 0.006))
                .map(|(a, b)| a * 0.1 + b)
                .collect(),
            tone(25.04),
            tone(1.2),
            tone(26.0),
            tone(1.5),
            tone(1.2),
        ];
        let gaps = [4_010, 5_000, 5_000, 4_010, 3_010, 3_500, 700, 3_020];
        for rate in [TARGET_SAMPLE_RATE, RATE] {
            let record = |fill: bool| {
                let mut h = harness_with_rate(Speaker::Them, rate);
                for (index, block) in audio.iter().enumerate() {
                    h.play(block);
                    let Some(gap) = gaps.get(index) else { break };
                    if fill {
                        h.play(&silence(*gap as f32 / 1000.0));
                    } else {
                        h.idle(*gap);
                    }
                }
                h.processor.finish();
                h.drain_jobs()
            };
            let (actual, expected) = (record(false), record(true));
            assert_eq!(actual.len(), expected.len(), "{rate}");
            assert!(actual.iter().any(|job| job.continues_utterance));
            for (index, (job, reference)) in actual.iter().zip(expected).enumerate() {
                assert_eq!(job.started_at, reference.started_at, "{rate} {index}");
                assert_eq!(job.ended_at, reference.ended_at, "{rate} {index}");
                assert_eq!(
                    job.continues_utterance, reference.continues_utterance,
                    "{rate} {index}"
                );
                assert!(job.wav == reference.wav, "{rate} {index}");
            }
        }
    }

    // [TRN-006]
    #[test]
    fn two_hours_without_frames_do_not_delay_the_next_frame() {
        let mut h = harness(Speaker::Them);
        h.play(&tone(1.5));
        h.idle(3_600_000);
        h.idle(-30_000);
        h.idle(3_600_000);
        let start = std::time::Instant::now();
        h.play(&tone(0.01));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(h.sink.levels.lock().unwrap().len() < 20);
        h.play(&tone(1.2));
        h.processor.finish();
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].started_at, T0);
        assert_eq!(jobs[1].started_at, T0 + 7_201_200);
        assert_eq!(jobs[1].ended_at, T0 + 7_202_710);
    }

    // [TRN-006][REC-030]
    #[test]
    fn idle_thread_observes_rollback_and_keeps_the_next_utterance() {
        let Harness {
            processor,
            sink,
            mut jobs,
            ..
        } = harness(Speaker::Them);
        let (tx, rx) = std::sync::mpsc::channel();
        let (tick, observed) = std::sync::mpsc::channel();
        tx.send(AudioFrame {
            captured_at: Moment::simulated(T0 + 1_500, T0 + 1_500),
            samples: tone(1.5),
        })
        .unwrap();
        let clock = Arc::new(AtomicI64::new(T0 + 21_500));
        let idle = clock.clone();
        let thread = spawn_source_thread(
            processor,
            rx,
            Moment::simulated(T0, T0),
            Duration::from_millis(1),
            move || {
                let now = idle.load(Ordering::SeqCst);
                tick.send(now).unwrap();
                Moment::simulated(now, T0 + 21_500)
            },
        );

        // 次の読み取りまで待ち、前の時刻が処理されたことを確認する。
        let wait_for = |time| {
            while observed.recv_timeout(Duration::from_secs(5)).unwrap() != time {}
        };
        wait_for(T0 + 21_500);
        clock.store(T0 - 8_500, Ordering::SeqCst);
        wait_for(T0 - 8_500);
        assert_eq!(
            sink.levels.lock().unwrap().last(),
            Some(&(Speaker::Them, 0.0))
        );
        tx.send(AudioFrame {
            captured_at: Moment::simulated(T0 - 7_300, T0 + 22_700),
            samples: tone(1.2),
        })
        .unwrap();
        drop(tx);
        thread.join().unwrap();
        assert_eq!(jobs.try_recv().unwrap().started_at, T0);
        let second = jobs.try_recv().unwrap();
        // 21,500 ミリ秒を含む判定フレームの先頭から、語頭の余白を引く。
        assert_eq!(second.started_at, T0 + 21_500 / 30 * 30 - 300);
        assert_eq!(second.ended_at, T0 + 22_700);
        assert!(jobs.is_empty());
    }

    // [TRN-006]
    #[test]
    fn both_sources_use_the_recording_start_before_the_first_frame() {
        let first = |speaker, time| {
            let Harness {
                processor,
                mut jobs,
                ..
            } = harness(speaker);
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(AudioFrame {
                captured_at: Moment::simulated(time, T0),
                samples: tone(0.01),
            })
            .unwrap();
            tx.send(AudioFrame {
                captured_at: Moment::simulated(time + 1_200, T0 + 1_200),
                samples: tone(1.2),
            })
            .unwrap();
            drop(tx);
            spawn_source_thread(
                processor,
                rx,
                Moment::simulated(T0, T0),
                crate::session::IDLE_INTERVAL,
                || Moment::simulated(T0, T0),
            )
            .join()
            .unwrap();
            jobs.try_recv().unwrap().started_at
        };
        let mic = first(Speaker::Me, T0);
        let system = first(Speaker::Them, T0 - 30_000);
        assert_eq!(mic, T0 - 10);
        assert_eq!(system, mic);
    }

    // [TRN-006][TRN-005]
    #[test]
    fn gap_boundary_preserves_timestamps_and_wav() {
        for gap in [500, 2_990, 3_000, 3_010, 60_000] {
            let record = |fill| {
                let mut h = harness_with_rate(Speaker::Them, TARGET_SAMPLE_RATE);
                h.play(&tone(1.5));
                if fill {
                    if gap > 500 {
                        h.play(&silence(gap as f32 / 1000.0));
                    }
                } else {
                    h.idle(gap);
                }
                h.play(&tone(1.2));
                h.processor.finish();
                h.drain_jobs()
            };
            let expected = record(true);
            let actual = record(false);
            assert_eq!(actual.len(), if gap == 500 { 1 } else { 2 });
            assert_eq!(actual.len(), expected.len());
            for (job, reference) in actual.iter().zip(expected) {
                assert_eq!(job.started_at, reference.started_at, "{gap} ms");
                assert_eq!(job.ended_at, reference.ended_at, "{gap} ms");
                assert_eq!(job.continues_utterance, reference.continues_utterance);
                assert!(job.wav == reference.wav, "{gap} ms");
            }
        }
    }

    // [TRN-001][REC-012]
    #[test]
    fn utterances_become_jobs_with_wall_clock_times() {
        let mut h = harness(Speaker::Me);
        h.play(&silence(1.0));
        h.play(&tone(1.5)); // 1.0s〜2.5s
        h.play(&silence(1.5));
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(job.speaker, Speaker::Me);
        assert!(
            (job.started_at - (T0 + 700)).abs() <= 60,
            "{}",
            job.started_at - T0
        );
        assert!(
            (job.ended_at - (T0 + 2_700)).abs() <= 80,
            "{}",
            job.ended_at - T0
        );
        // 16kHz・16bit の WAV
        assert_eq!(
            job.wav.len() as i64,
            44 + (job.ended_at - job.started_at) * 32
        );
        // 入力レベルが通知されている
        assert!(h.sink.levels.lock().unwrap().iter().any(|(_, l)| *l > 0.1));
    }

    // [TRN-006]
    #[test]
    fn restored_clock_preserves_both_sources() {
        for speaker in [Speaker::Me, Speaker::Them] {
            let capture = |back| {
                let mut h = harness_with_rate(speaker, TARGET_SAMPLE_RATE);
                h.play(&tone(1.0));
                h.play(&silence(1.0));
                for elapsed in (250..=60_000).step_by(250) {
                    let real = T0 + 2_000 + elapsed;
                    let wall = if (10_000..40_000).contains(&elapsed) {
                        real - back
                    } else {
                        real
                    };
                    h.processor.observe_idle(Moment::simulated(wall, real));
                }
                h.clock.store(T0 + 62_000, Ordering::SeqCst);
                h.play(&tone(1.0));
                h.processor.finish();
                let jobs = h.drain_jobs();
                assert_eq!(jobs.len(), 2);
                (jobs[1].started_at, jobs[1].ended_at)
            };
            for back in [30_000, 600_000] {
                assert_eq!(capture(back), capture(0), "{speaker:?} {back}");
            }
        }
    }

    fn check_rollback(gap_ms: i64, rollback_ms: i64) {
        for speaker in [Speaker::Them, Speaker::Me] {
            let times = |rollback| {
                let mut h = harness_with_rate(speaker, TARGET_SAMPLE_RATE);
                h.play(&tone(1.0));
                h.play(&silence(1.0));
                for tick in 0..gap_ms / 250 {
                    if tick == 30 {
                        h.shift -= rollback;
                    }
                    h.idle(250);
                }
                h.play(&tone(1.0));
                h.processor.finish();
                let jobs = h.drain_jobs();
                assert_eq!(jobs.len(), 2);
                (jobs[1].started_at, jobs[1].ended_at)
            };
            let expected = times(0);
            let actual = times(rollback_ms);
            assert!(
                (actual.0 - expected.0).abs() <= 250,
                "{speaker:?} 開始差 {} ms",
                actual.0 - expected.0
            );
            assert!(
                (actual.1 - expected.1).abs() <= 250,
                "{speaker:?} 終了差 {} ms",
                actual.1 - expected.1
            );
        }
    }

    // [TRN-006]
    #[test]
    fn rollback_30s_during_20s_gap() {
        check_rollback(20_000, 30_000);
    }

    // [TRN-006]
    #[test]
    fn rollback_30s_during_60s_gap() {
        check_rollback(60_000, 30_000);
    }

    // [TRN-006]
    #[test]
    fn rollback_10m_during_60s_gap() {
        check_rollback(60_000, 600_000);
    }

    // [TRN-006][REC-006][REC-007][REC-009]
    #[test]
    fn rollback_across_pause_keeps_capture_times_until_finish() {
        let mut h = harness(Speaker::Me);
        h.play(&tone(1.0));
        h.paused.store(true, Ordering::SeqCst);
        h.play(&silence(1.0));
        h.idle(-30_000);
        h.idle(5_000);
        h.paused.store(false, Ordering::SeqCst);
        h.play(&tone(1.0));
        h.processor.finish();
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 2);
        assert!((jobs[0].ended_at - (T0 + 1_000)).abs() <= 60);
        assert!((jobs[1].started_at - (T0 + 7_000)).abs() <= 60);
        assert!((jobs[1].ended_at - (T0 + 8_000)).abs() <= 60);
    }

    // [TRN-006][REC-007]
    #[test]
    fn rollback_across_pause_keeps_the_gap_after_resume() {
        let mut h = harness_with_rate(Speaker::Them, TARGET_SAMPLE_RATE);
        h.play(&silence(1.0));
        h.paused.store(true, Ordering::SeqCst);
        h.play(&silence(1.0));
        h.idle(-30_000);
        h.paused.store(false, Ordering::SeqCst);
        h.play(&silence(1.0));
        h.idle(5_000);
        h.play(&tone(1.0));
        h.processor.finish();
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 1);
        assert!((jobs[0].started_at - (T0 + 7_700)).abs() <= 120);
    }

    // [TRN-006]
    #[test]
    fn rollback_before_first_frame_and_during_audio_keeps_the_next_gap() {
        let mut h = harness(Speaker::Them);
        h.idle(0);
        h.idle(-30_000);
        h.idle(1_000);
        h.play(&tone(1.0));
        h.shift -= 600_000;
        h.play(&silence(1.0));
        h.idle(5_000);
        h.play(&tone(1.0));
        h.processor.finish();
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 2);
        assert!((jobs[0].started_at - (T0 + 1_000)).abs() <= 60);
        assert!((jobs[1].started_at - (T0 + 7_700)).abs() <= 120);
    }

    // [TRN-006]
    #[test]
    fn gaps_without_audio_are_filled_so_times_stay_real() {
        // ループバックは相手が無音のあいだデータが来ない。5 秒空いても時刻がずれないこと
        let mut h = harness(Speaker::Them);
        h.play(&tone(1.0));
        h.play(&silence(1.0));
        h.clock.fetch_add(5_000, Ordering::SeqCst);
        h.play(&tone(1.0)); // 実時間で 7.0s〜8.0s
        h.play(&silence(1.5));
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 2);
        assert!(
            (jobs[1].started_at - (T0 + 6_700)).abs() <= 120,
            "{}",
            jobs[1].started_at - T0
        );
    }

    // [REC-006][REC-007]
    #[test]
    fn paused_audio_is_dropped_and_clock_restarts_on_resume() {
        let mut h = harness(Speaker::Me);
        h.play(&tone(1.0));
        h.paused.store(true, Ordering::SeqCst);
        h.play(&tone(3.0)); // 一時停止中の発話は送られない
        let before_resume = h.drain_jobs();
        assert_eq!(
            before_resume.len(),
            1,
            "一時停止の時点で途中の発話が確定する"
        );

        h.clock.fetch_add(10_000, Ordering::SeqCst);
        h.paused.store(false, Ordering::SeqCst);
        let resumed_at = h.clock.load(Ordering::SeqCst);
        // 一時停止前の音声は一切使われない
        h.play(&tone(1.0));
        h.play(&silence(1.5));
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 1);
        assert!((jobs[0].started_at - resumed_at).abs() <= 60);
    }

    // [TRN-006]
    #[test]
    fn processing_backlog_does_not_shift_times() {
        // 処理スレッドが遅れて、後からまとめて処理しても、時刻は取り込み時刻どおり
        let mut h = harness(Speaker::Me);
        let mut frames = Vec::new();
        let mut audio = silence(1.0);
        audio.extend(tone(1.5));
        audio.extend(silence(1.5));
        for block in audio.chunks((RATE / 100) as usize) {
            let captured_at = h.clock.fetch_add(10, Ordering::SeqCst) + 10;
            frames.push(AudioFrame {
                captured_at: Moment::simulated(captured_at, captured_at),
                samples: block.to_vec(),
            });
        }
        for frame in &frames {
            h.processor.process(frame);
        }
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 1);
        assert!(
            (jobs[0].started_at - (T0 + 700)).abs() <= 60,
            "{}",
            jobs[0].started_at - T0
        );
    }

    /// 発話を区切るたびに、その終わりの時刻を知らせる。無音や一定の音だけでは知らせない。
    // [REC-024]
    #[test]
    fn each_utterance_is_reported_as_speech() {
        let mut h = harness(Speaker::Them);
        h.play(&silence(3.0));
        h.play(&vec![0.2; RATE as usize * 3]);
        assert!(
            h.sink.speech.lock().unwrap().is_empty(),
            "無音・一定の音を発話として知らせている"
        );
        h.play(&tone(1.5));
        h.play(&silence(1.5));
        let jobs = h.drain_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            *h.sink.speech.lock().unwrap(),
            [(Speaker::Them, jobs[0].ended_at)]
        );
    }

    fn check_silence(
        check: &mut RecordingCheck,
        start: Moment,
        silence: &Silence,
        ms: i64,
    ) -> Option<CheckAction> {
        let now = start.offset(ms);
        let signals = Signals {
            elapsed_ms: RecordingTime::start(start).elapsed_ms(now),
            paused: false,
            meeting_detected: true,
            quiet_ms: silence.quiet_ms(now),
        };
        check.tick(&signals, now)
    }

    // [REC-024][REC-044][REC-049][TRN-006]
    #[test]
    fn both_sources_measure_silence_from_the_monotonic_speech_end() {
        for speaker in [Speaker::Me, Speaker::Them] {
            let mut h = harness(speaker);
            h.shift = 9 * 3_600_000;
            let start = Moment::simulated(T0 + h.shift, T0);
            h.idle(0);
            h.idle(3_000_000);
            h.play(&tone(1.5));
            h.idle(4_000);
            let end = h.drain_jobs()[0].ended_at - start.wall_ms;
            let mut silence = Silence::new(start);
            silence.speech(h.sink.last_speech.lock().unwrap().unwrap());
            for quiet in [599_999, 600_000, 600_001] {
                let ms = end + quiet;
                assert_eq!(silence.quiet_ms(start.offset(ms)), quiet);
                assert_eq!(
                    check_silence(&mut RecordingCheck::default(), start, &silence, ms),
                    (quiet >= 600_000).then_some(CheckAction::Ask(EndSign::Silence))
                );
            }
        }
    }

    /// 受信待ちの確認に続けて、取得済みの音声を処理する。
    fn capture_with_gap(gap: i64, late: i64, count: i64) -> (Silence, i64, i64) {
        let mut h = harness_with_rate(Speaker::Them, 16_000);
        let start = Moment::simulated(T0, T0);
        let base = 2_997_700;
        h.idle(0);
        for i in 1..count {
            let at = i * (base - 5_000) / count;
            h.processor.observe_idle(start.offset(at + late));
            h.processor.process(&AudioFrame {
                captured_at: start.offset(at),
                samples: vec![0.0; 160],
            });
        }
        h.clock.store(T0 + base, Ordering::SeqCst);
        h.play(&tone(1.0));
        h.idle(gap);
        h.processor
            .observe_idle(start.offset(base + 1_000 + gap + 10 + late));
        h.play(&tone(1.0));
        let last_sample = h.clock.load(Ordering::SeqCst) - T0;
        h.idle(6_000);
        let jobs = h.drain_jobs();
        let end = h.sink.last_speech.lock().unwrap().unwrap();
        assert_eq!(end.wall_ms, jobs.last().unwrap().ended_at);
        if late == 0 {
            assert_eq!(jobs[0].started_at, T0 + base);
        }
        let mut silence = Silence::new(start);
        silence.speech(end);
        (silence, last_sample, end.since(start))
    }

    fn question_and_stop(silence: &Silence) -> (i64, i64) {
        let start = Moment::simulated(T0, T0);
        let mut check = RecordingCheck::default();
        let mut asked = None;
        for ms in (3_600_000..=4_020_000).step_by(5_000) {
            match check_silence(&mut check, start, silence, ms) {
                Some(CheckAction::Ask(EndSign::Silence)) => asked = Some(ms),
                Some(CheckAction::Stop(EndSign::Silence)) => return (asked.unwrap(), ms),
                None => {}
                other => panic!("想定外の判定 {other:?}"),
            }
        }
        panic!("録音が停止しませんでした");
    }

    // [REC-024][TRN-006]
    #[test]
    fn ordered_audio_keeps_question_and_stop_times_across_the_gap_threshold() {
        for (gap, end, asked, stopped) in [
            (499, 2_999_910, 3_600_000, 3_720_000),
            (500, 2_999_910, 3_600_000, 3_720_000),
            (501, 3_000_420, 3_900_000, 4_020_000),
        ] {
            let (silence, _, speech_end) = capture_with_gap(gap, 0, 1);
            assert_eq!(speech_end, end);
            assert_eq!(question_and_stop(&silence), (asked, stopped));
        }
    }

    // [REC-024][TRN-006]
    #[test]
    fn reordered_audio_keeps_silence_within_half_a_second_and_waits_two_minutes() {
        let now = Moment::simulated(T0, T0).offset(3_600_000);
        for (gap, late, count) in [(499, 1, 1), (500, 5, 1), (500, 9, 500), (501, 9, 100)] {
            let (silence, last_sample, _) = capture_with_gap(gap, late, count);
            assert!(silence.quiet_ms(now).abs_diff(3_600_000 - last_sample) <= 500);
            let (asked, stopped) = question_and_stop(&silence);
            assert_eq!(stopped - asked, 120_000);
        }
    }

    // [REC-009]
    #[test]
    fn finish_flushes_speech_in_progress() {
        let mut h = harness(Speaker::Me);
        h.play(&tone(2.0));
        assert!(h.drain_jobs().is_empty());
        h.processor.finish();
        assert_eq!(h.drain_jobs().len(), 1);
    }

    fn fast_policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
        }
    }

    fn job(speaker: Speaker, started_at: i64) -> TranscribeJob {
        TranscribeJob {
            speaker,
            started_at,
            ended_at: started_at + 1_000,
            wav: encode_wav_mono_i16(&[0.0; 16], TARGET_SAMPLE_RATE),
            continues_utterance: false,
        }
    }

    // [TRN-010][TRN-011]
    #[tokio::test]
    async fn worker_transcribes_separate_utterances_in_order_without_prompt() {
        let (tx, rx) = mpsc::unbounded_channel();
        let transcriber = Arc::new(FakeTranscriber::default());
        let sink = Arc::new(TestSink::default());
        tx.send(job(Speaker::Them, T0)).unwrap();
        tx.send(job(Speaker::Them, T0 + 2_000)).unwrap();
        drop(tx);
        run_transcription_worker(rx, transcriber.clone(), sink.clone(), fast_policy()).await;

        let transcripts = sink.transcripts.lock().unwrap();
        assert_eq!(
            *transcripts,
            vec![
                (Speaker::Them, T0, T0 + 1_000, "発話1。".to_string()),
                (Speaker::Them, T0 + 2_000, T0 + 3_000, "発話2。".to_string()),
            ]
        );
        // 無音で区切った発話には、直前の文を prompt として渡さない
        assert_eq!(*transcriber.calls.lock().unwrap(), vec![None, None]);
    }

    // [TRN-014]
    #[tokio::test]
    async fn worker_reports_failures_and_stops_on_auth_error() {
        let (tx, rx) = mpsc::unbounded_channel();
        let transcriber = Arc::new(FakeTranscriber {
            fail_status: Some(401),
            ..Default::default()
        });
        let sink = Arc::new(TestSink::default());
        for i in 0..3 {
            tx.send(job(Speaker::Me, T0 + i * 2_000)).unwrap();
        }
        drop(tx);
        run_transcription_worker(rx, transcriber.clone(), sink.clone(), fast_policy()).await;
        assert_eq!(
            transcriber.calls.lock().unwrap().len(),
            1,
            "401 は再試行せず、以降も送らない"
        );
        let errors = sink.errors.lock().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("API キーを確認"));
    }

    // [TRN-013]
    #[tokio::test]
    async fn worker_retries_server_errors_then_reports() {
        let (tx, rx) = mpsc::unbounded_channel();
        let transcriber = Arc::new(FakeTranscriber {
            fail_status: Some(500),
            ..Default::default()
        });
        let sink = Arc::new(TestSink::default());
        tx.send(job(Speaker::Me, T0)).unwrap();
        tx.send(job(Speaker::Me, T0 + 2_000)).unwrap();
        drop(tx);
        run_transcription_worker(rx, transcriber.clone(), sink.clone(), fast_policy()).await;
        // 1 件につき 2 回（再試行 1 回）、2 件とも試す
        assert_eq!(transcriber.calls.lock().unwrap().len(), 4);
        assert_eq!(sink.errors.lock().unwrap().len(), 2);
        assert!(sink.errors.lock().unwrap()[0].starts_with("自分の発話"));
    }

    /// 決めた文を順に返す偽の文字起こし。渡した `prompt` を記録する。
    struct Scripted {
        language: &'static str,
        replies: Mutex<Vec<String>>,
        prompts: Mutex<Vec<Option<String>>>,
    }

    impl Transcribe for Scripted {
        fn language(&self) -> &str {
            self.language
        }

        fn transcribe(&self, _: Vec<u8>, prompt: Option<String>) -> BoxFuture<'_, Result<String>> {
            Box::pin(async move {
                self.prompts.lock().unwrap().push(prompt);
                Ok(self.replies.lock().unwrap().remove(0))
            })
        }
    }

    fn timed(started_at: i64, duration_ms: i64, continues_utterance: bool) -> TranscribeJob {
        TranscribeJob {
            speaker: Speaker::Me,
            started_at,
            ended_at: started_at + duration_ms,
            wav: encode_wav_mono_i16(&[0.0; 16], TARGET_SAMPLE_RATE),
            continues_utterance,
        }
    }

    async fn run_scripted(
        language: &'static str,
        jobs: Vec<TranscribeJob>,
        replies: &[&str],
    ) -> (Arc<Scripted>, Arc<TestSink>) {
        let transcriber = Arc::new(Scripted {
            language,
            replies: Mutex::new(replies.iter().map(|text| (*text).to_string()).collect()),
            prompts: Mutex::new(Vec::new()),
        });
        let sink = Arc::new(TestSink::default());
        let (tx, rx) = mpsc::unbounded_channel();
        for job in jobs {
            tx.send(job).unwrap();
        }
        drop(tx);
        run_transcription_worker(rx, transcriber.clone(), sink.clone(), fast_policy()).await;
        (transcriber, sink)
    }

    fn saved_texts(sink: &TestSink) -> Vec<String> {
        sink.transcripts
            .lock()
            .unwrap()
            .iter()
            .map(|item| item.3.clone())
            .collect()
    }

    // [TRN-012][LOG-010]
    #[tokio::test]
    async fn worker_drops_short_repeats_and_records_the_reason_without_text() {
        let sentence = "見積もりは来週です。";
        let (_, sink) = run_scripted(
            "ja",
            vec![
                timed(T0, 5_000, false),
                timed(T0 + 6_000, 900, false),
                timed(T0 + 8_000, SHORT_REPEAT_MS, false),
                timed(T0 + 12_000, 800, false),
            ],
            &[sentence, sentence, sentence, "別の文です。"],
        )
        .await;
        assert_eq!(
            saved_texts(&sink),
            vec![
                sentence.to_string(),
                sentence.to_string(),
                "別の文です。".to_string()
            ]
        );
        let observations = sink.observations.lock().unwrap().clone();
        assert_eq!(
            observations
                .iter()
                .map(|item| item.dropped)
                .collect::<Vec<_>>(),
            vec![None, Some(TranscriptDrop::RepeatedShort), None, None]
        );
        assert_eq!(observations[1].prompt_chars, 0);
        assert_eq!(observations[1].chars, sentence.trim().chars().count());
        let logged = serde_json::to_string(&observations[1].log_fields()).unwrap();
        assert!(!logged.contains("見積もり"), "{logged}");
        assert_eq!(observations[1].log_fields()["dropped"], "repeatedShort");
        assert_eq!(observations[1].log_fields()["speaker"], "me");
    }

    // [TRN-012]
    #[tokio::test]
    async fn worker_drops_unexpected_script_only_for_japanese() {
        let arabic = "مرحبا";
        let (_, sink) = run_scripted(
            "ja",
            vec![
                timed(T0, 1_200, false),
                timed(T0 + 2_000, 2_000, false),
                timed(T0 + 5_000, 2_000, false),
            ],
            &[arabic, "Zoom", "会議です"],
        )
        .await;
        assert_eq!(
            saved_texts(&sink),
            vec!["Zoom".to_string(), "会議です".to_string()]
        );
        assert_eq!(
            sink.observations.lock().unwrap()[0].dropped,
            Some(TranscriptDrop::UnexpectedScript)
        );
        let logged =
            serde_json::to_string(&sink.observations.lock().unwrap()[0].log_fields()).unwrap();
        assert!(!logged.contains(arabic), "{logged}");

        let (_, sink) = run_scripted("", vec![timed(T0, 1_200, false)], &[arabic]).await;
        assert_eq!(saved_texts(&sink), vec![arabic.to_string()]);
        assert_eq!(sink.observations.lock().unwrap()[0].dropped, None);
    }

    // [TRN-010]
    #[tokio::test]
    async fn worker_passes_prompt_only_for_a_split_continuation() {
        let first = "あ".repeat(250);
        let second = "い".repeat(150);
        let third = "う".repeat(10);
        let (transcriber, sink) = run_scripted(
            "ja",
            vec![
                timed(T0, 25_000, false),
                timed(T0 + 25_000, 25_000, true),
                timed(T0 + 50_000, 25_000, true),
                timed(T0 + 80_000, 2_000, false),
            ],
            &[&first, &second, &third, "別の発話"],
        )
        .await;
        let prompts = transcriber.prompts.lock().unwrap().clone();
        assert_eq!(prompts[0], None);
        assert_eq!(prompts[1].as_deref(), Some("あ".repeat(200).as_str()));
        assert_eq!(
            prompts[2].as_deref(),
            Some(second.as_str()),
            "直前のチャンクだけで、それより前は渡さない"
        );
        assert_eq!(prompts[3], None);
        assert_eq!(sink.observations.lock().unwrap()[1].prompt_chars, 200);
        assert_eq!(sink.observations.lock().unwrap()[3].prompt_chars, 0);
        assert_eq!(saved_texts(&sink).len(), 4);

        // 続きの直前のチャンクを捨てたときは、その次の続きにも prompt を渡さない
        let (transcriber, _) = run_scripted(
            "ja",
            vec![
                timed(T0, 25_000, false),
                timed(T0 + 25_000, 25_000, true),
                timed(T0 + 50_000, 25_000, true),
            ],
            &["長い発話です", "مرحبا", "続きです"],
        )
        .await;
        assert_eq!(
            transcriber.prompts.lock().unwrap().clone(),
            vec![None, Some("長い発話です".to_string()), None]
        );
    }

    struct QueuedTranscriber {
        outcomes: Mutex<std::collections::VecDeque<Result<String>>>,
    }

    impl Transcribe for QueuedTranscriber {
        fn language(&self) -> &str {
            "ja"
        }

        fn transcribe(&self, _: Vec<u8>, _: Option<String>) -> BoxFuture<'_, Result<String>> {
            Box::pin(async move {
                self.outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok("予備の発話".into()))
            })
        }
    }

    fn status_err(status: u16) -> Result<String> {
        Err(CoreError::Api {
            service: "OpenAI",
            status,
            message: "fail".into(),
        })
    }

    // [TRN-013][TRN-014][LOG-007]
    #[tokio::test]
    async fn worker_reports_attempt_metadata_for_retry_recovery_exhaustion_and_auth_error() {
        let policy = RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
        };

        // 1. 503 を 1 回返した後に成功し、続く発話も順序を保って処理される
        let transcriber = Arc::new(QueuedTranscriber {
            outcomes: Mutex::new(std::collections::VecDeque::from([
                status_err(503),
                Ok("再試行で成功した発話".into()),
                Ok("次の発話".into()),
            ])),
        });
        let sink = Arc::new(TestSink::default());
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(job(Speaker::Me, T0)).unwrap();
        tx.send(job(Speaker::Me, T0 + 2_000)).unwrap();
        drop(tx);
        run_transcription_worker(rx, transcriber, sink.clone(), policy.clone()).await;

        assert!(sink.errors.lock().unwrap().is_empty());
        assert_eq!(saved_texts(&sink), vec!["再試行で成功した発話", "次の発話"]);
        assert_eq!(sink.attempt_started.lock().unwrap().len(), 3);
        let failed = sink.attempt_failed.lock().unwrap().clone();
        assert_eq!(failed.len(), 1);
        assert_eq!(
            (
                failed[0].attempt,
                failed[0].max_attempts,
                failed[0].will_retry
            ),
            (1, 3, true)
        );
        assert_eq!(failed[0].diagnostic.status, Some(503));
        let succeeded = sink.attempt_succeeded.lock().unwrap().clone();
        assert_eq!(succeeded.len(), 2);
        assert_eq!((succeeded[0].attempt, succeeded[0].max_attempts), (2, 3));
        assert_eq!((succeeded[1].attempt, succeeded[1].max_attempts), (1, 3));

        // 2. 上限まで 503 が続くと最終回のみ will_retry=false で失敗し、次の発話は続けて処理される
        let transcriber = Arc::new(QueuedTranscriber {
            outcomes: Mutex::new(std::collections::VecDeque::from([
                status_err(503),
                status_err(503),
                status_err(503),
                Ok("後続の発話".into()),
            ])),
        });
        let sink = Arc::new(TestSink::default());
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(job(Speaker::Them, T0)).unwrap();
        tx.send(job(Speaker::Them, T0 + 2_000)).unwrap();
        drop(tx);
        run_transcription_worker(rx, transcriber, sink.clone(), policy.clone()).await;

        assert_eq!(sink.errors.lock().unwrap().len(), 1);
        assert_eq!(saved_texts(&sink), vec!["後続の発話"]);
        let failed: Vec<(u32, u32, bool)> = sink
            .attempt_failed
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.attempt, e.max_attempts, e.will_retry))
            .collect();
        assert_eq!(failed, vec![(1, 3, true), (2, 3, true), (3, 3, false)]);
        let succeeded: Vec<(u32, u32)> = sink
            .attempt_succeeded
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.attempt, e.max_attempts))
            .collect();
        assert_eq!(succeeded, vec![(1, 3)]);

        // 3. 401 は再試行せず、1 回目で will_retry=false となり以降を送らない
        let transcriber = Arc::new(QueuedTranscriber {
            outcomes: Mutex::new(std::collections::VecDeque::from([
                status_err(401),
                Ok("送られない発話".into()),
            ])),
        });
        let sink = Arc::new(TestSink::default());
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(job(Speaker::Me, T0)).unwrap();
        tx.send(job(Speaker::Me, T0 + 2_000)).unwrap();
        drop(tx);
        run_transcription_worker(rx, transcriber, sink.clone(), policy.clone()).await;

        assert_eq!(sink.errors.lock().unwrap().len(), 1);
        assert!(saved_texts(&sink).is_empty());
        let failed = sink.attempt_failed.lock().unwrap().clone();
        assert_eq!(failed.len(), 1);
        assert_eq!(
            (
                failed[0].attempt,
                failed[0].max_attempts,
                failed[0].will_retry
            ),
            (1, 3, false)
        );
        assert_eq!(failed[0].diagnostic.status, Some(401));
        assert!(sink.attempt_succeeded.lock().unwrap().is_empty());

        // 4. 自分と相手のワーカーが並行動作しても、音源ごとの試行回数が混ざらない
        struct ByPrompt {
            fail_first_me: AtomicBool,
        }
        impl Transcribe for ByPrompt {
            fn language(&self) -> &str {
                "ja"
            }
            fn transcribe(&self, wav: Vec<u8>, _: Option<String>) -> BoxFuture<'_, Result<String>> {
                Box::pin(async move {
                    // WAV のサイズで話者を区別し、me だけ 1 回目を 503 にする
                    if wav.len() > 100 && !self.fail_first_me.swap(true, Ordering::SeqCst) {
                        return status_err(503);
                    }
                    Ok("並行処理の発話".into())
                })
            }
        }
        let shared = Arc::new(ByPrompt {
            fail_first_me: AtomicBool::new(false),
        });
        let sink = Arc::new(TestSink::default());
        let auth_failed = Arc::new(AtomicBool::new(false));
        let (me_tx, me_rx) = mpsc::unbounded_channel();
        let (them_tx, them_rx) = mpsc::unbounded_channel();
        me_tx
            .send(TranscribeJob {
                wav: encode_wav_mono_i16(&[0.0; 128], TARGET_SAMPLE_RATE),
                ..job(Speaker::Me, T0)
            })
            .unwrap();
        them_tx
            .send(TranscribeJob {
                wav: encode_wav_mono_i16(&[0.0; 16], TARGET_SAMPLE_RATE),
                ..job(Speaker::Them, T0)
            })
            .unwrap();
        drop(me_tx);
        drop(them_tx);
        let w1 = tokio::spawn(run_transcription_worker_shared(
            me_rx,
            shared.clone(),
            sink.clone(),
            policy.clone(),
            auth_failed.clone(),
        ));
        let w2 = tokio::spawn(run_transcription_worker_shared(
            them_rx,
            shared,
            sink.clone(),
            policy,
            auth_failed,
        ));
        w1.await.unwrap();
        w2.await.unwrap();

        let mut succeeded_attempts: Vec<u32> = sink
            .attempt_succeeded
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.attempt)
            .collect();
        succeeded_attempts.sort();
        assert_eq!(succeeded_attempts, vec![1, 2]);
        let failed = sink.attempt_failed.lock().unwrap().clone();
        assert_eq!(failed.len(), 1);
        assert_eq!((failed[0].attempt, failed[0].will_retry), (1, true));
    }
}
