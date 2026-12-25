//! 録音中にストリームを作り直す。
//!
//! 装置の変更と、ストリームが無効になったあとの開き直しは、ここが決める。
//! 実際の WASAPI は [`crate::audio::capture`] が差し込み、テストは模擬の装置で確かめる。

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use cpal::{Error as CpalError, ErrorKind};

use crate::error::{AudioErrorKind, CoreError, Result};
use crate::recorder::{AudioFrame, RecorderSink, RecordingErrorKind, RecordingErrorReport};
use crate::transcript::Speaker;

/// ストリームを作り直す理由。`recording.stream_rebuilt` の `reason` に書く。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebuildReason {
    /// `AUDCLNT_E_RESOURCES_INVALIDATED` など、形式が無効になった。
    StreamInvalidated,
    /// `AUDCLNT_E_DEVICE_INVALIDATED` など、装置が無い。
    DeviceUnavailable,
    /// 既定の装置が、いま開いている端点と違う。
    DefaultDeviceChanged,
    /// 上記以外で、取り込みを続けられない。
    StreamError,
}

impl RebuildReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::StreamInvalidated => "streamInvalidated",
            Self::DeviceUnavailable => "deviceUnavailable",
            Self::DefaultDeviceChanged => "defaultDeviceChanged",
            Self::StreamError => "streamError",
        }
    }
}

/// ストリームの異常 1 件。作り直しの理由に畳む前の、cpal の種類と OS の番号を持つ。
/// 既定の装置が変わったときは、cpal のエラーが無いので種類と番号は無い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamFault {
    pub reason: RebuildReason,
    pub audio_error_kind: Option<AudioErrorKind>,
    pub os_error: Option<i32>,
}

impl StreamFault {
    pub(crate) fn reason_only(reason: RebuildReason) -> Self {
        Self {
            reason,
            audio_error_kind: None,
            os_error: None,
        }
    }
}

/// cpal のエラーを、作り直すかどうかに分ける。
/// 一時的な取りこぼしと、経路が替わってもストリームが生きている知らせは、作り直さない。
pub(crate) fn classify_cpal(err: &CpalError) -> Option<RebuildReason> {
    match err.kind() {
        ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied => None,
        ErrorKind::StreamInvalidated => Some(RebuildReason::StreamInvalidated),
        ErrorKind::DeviceNotAvailable => Some(RebuildReason::DeviceUnavailable),
        _ => Some(RebuildReason::StreamError),
    }
}

/// WASAPI の HRESULT を、作り直す理由に分ける。
/// cpal 0.18 は同じ番号を [`ErrorKind`] に写す。製品の分岐は `ErrorKind` を使い、ここは番号の対応を固定する。
/// `RPC_E_CHANGED_MODE`（0x80010106）はストリームの異常ではなく、開き方の問題なので対象にしない。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn classify_audclnt(code: u32) -> Option<RebuildReason> {
    match code {
        // AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENDPOINT_CREATE_FAILED
        0x8889_0004 | 0x8889_000F => Some(RebuildReason::DeviceUnavailable),
        // AUDCLNT_E_RESOURCES_INVALIDATED
        0x8889_0026 => Some(RebuildReason::StreamInvalidated),
        // AUDCLNT_E_DEVICE_IN_USE
        0x8889_000A => Some(RebuildReason::StreamError),
        _ => None,
    }
}

/// `CoInitializeEx` が返した `RPC_E_CHANGED_MODE`（0x80010106）か。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_com_changed_mode(hr: i32) -> bool {
    hr == -2_147_417_850
}

pub(crate) fn loopback_skipped_message(reason: &str) -> String {
    format!("相手の声は取り込まず、マイクだけで録音します（{reason}）")
}

pub(crate) fn mic_lost_message(reason: &str) -> String {
    format!("自分の音声デバイスを開き直せなかったため、録音を停止しました: {reason}")
}

/// 製品の待ち時間。テストは短い値を渡す。
#[derive(Debug, Clone, Copy)]
pub(crate) struct CaptureTiming {
    /// 停止と異常を見る間隔。
    pub wake: Duration,
    /// `wake` の何回に 1 回、既定の装置を見比べるか。
    pub poll_every: u32,
    /// 1 回の作り直しで、開くのを試す回数。
    pub attempts: u32,
    /// 開き直しのあいだ。
    pub retry_gap: Duration,
}

impl CaptureTiming {
    pub(crate) fn product() -> Self {
        Self {
            wake: Duration::from_millis(50),
            poll_every: 10,
            attempts: 3,
            retry_gap: Duration::from_millis(200),
        }
    }
}

pub(crate) struct CaptureRequest {
    pub mic_device_id: Option<String>,
    pub capture_system_audio: bool,
    pub timing: CaptureTiming,
}

/// 開いたストリーム。`fault_rx` に、このストリームの異常だけが届く。
pub(crate) struct Opened<S> {
    /// 破棄すると取り込みが止まる。値は読み出さない。
    #[allow(dead_code)]
    pub stream: S,
    pub fault_rx: Receiver<StreamFault>,
    pub endpoint_id: String,
    pub follows_default: bool,
    pub sample_rate: u32,
    pub device_name: String,
}

pub(crate) struct MicOpened<S> {
    pub opened: Opened<S>,
    /// 選んだマイクが無く、既定で開いたとき。
    pub fallback_notice: Option<String>,
}

pub(crate) trait CaptureBackend {
    type Stream: Send;

    fn open_mic(
        &mut self,
        preferred_id: Option<&str>,
        frames: &Sender<AudioFrame>,
        target_rate: Option<u32>,
    ) -> Result<MicOpened<Self::Stream>>;

    fn open_loopback(
        &mut self,
        frames: &Sender<AudioFrame>,
        target_rate: Option<u32>,
    ) -> Result<Opened<Self::Stream>>;

    /// いまの既定の端点。取れなければ、今のストリームを維持する。
    fn default_endpoint(&mut self, speaker: Speaker) -> Option<String>;
}

struct Live<S> {
    speaker: Speaker,
    pipeline_rate: u32,
    frames: Sender<AudioFrame>,
    opened: Opened<S>,
}

/// 取り込みを始め、停止か、マイクを開き直せなくなるまで保持する。
/// 用意ができたら `ready_tx` に音源を 1 回送る。失敗のときも 1 回送る。
pub(crate) fn serve_with<B: CaptureBackend>(
    backend: &mut B,
    request: CaptureRequest,
    sink: Arc<dyn RecorderSink>,
    stop_rx: &Receiver<()>,
    ready_tx: &Sender<Result<Vec<crate::audio::capture::OpenedSource>>>,
) {
    let timing = request.timing;
    if timing.poll_every == 0 || timing.attempts == 0 {
        let _ = ready_tx.send(Err(CoreError::audio("取り込みの設定が不正です")));
        return;
    }

    let (mic_tx, mic_rx) = std::sync::mpsc::channel();
    let mic = match backend.open_mic(request.mic_device_id.as_deref(), &mic_tx, None) {
        Ok(opened) => opened,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };
    if let Some(notice) = mic.fallback_notice.clone() {
        sink.on_error_reported(
            notice,
            RecordingErrorReport {
                speaker: Some(Speaker::Me),
                ..RecordingErrorReport::new(RecordingErrorKind::MicFallback)
            },
        );
    }
    let mut announced_fallback = mic.fallback_notice.is_some();
    let mut sources = vec![source_of(Speaker::Me, &mic.opened, mic_rx)];
    let mut live = vec![live_of(Speaker::Me, mic_tx, mic.opened)];

    if request.capture_system_audio {
        let (tx, rx) = std::sync::mpsc::channel();
        match backend.open_loopback(&tx, None) {
            Ok(opened) => {
                sources.push(source_of(Speaker::Them, &opened, rx));
                live.push(live_of(Speaker::Them, tx, opened));
            }
            Err(err) => sink.on_error_reported(
                loopback_skipped_message(&err.to_string()),
                RecordingErrorReport::from_diagnostic(
                    RecordingErrorKind::LoopbackSkipped,
                    Some(Speaker::Them),
                    err.diagnostic(),
                ),
            ),
        }
    }

    if ready_tx.send(Ok(sources)).is_err() {
        return;
    }

    let mut ticks = 0u32;
    loop {
        if stopped(stop_rx, timing.wake) {
            return;
        }
        ticks = ticks.wrapping_add(1);
        let poll_defaults = ticks % timing.poll_every == 0;
        let Some((index, fault)) = next_rebuild(&live, backend, poll_defaults) else {
            continue;
        };
        let speaker = live[index].speaker;
        match rebuild_at(backend, &mut live, index, &request, stop_rx, &timing) {
            RebuildResult::Restored { fallback_notice } => {
                if let Some(notice) = fallback_notice {
                    if !announced_fallback {
                        sink.on_error_reported(
                            notice,
                            RecordingErrorReport {
                                speaker: Some(Speaker::Me),
                                ..RecordingErrorReport::new(RecordingErrorKind::MicFallback)
                            },
                        );
                        announced_fallback = true;
                    }
                }
                sink.on_stream_rebuilt(
                    speaker,
                    fault.reason.as_str(),
                    true,
                    fault.audio_error_kind,
                    fault.os_error,
                );
            }
            RebuildResult::Stopped => return,
            RebuildResult::Failed(err) => {
                if speaker == Speaker::Me {
                    drop(live);
                    sink.on_stream_rebuilt(
                        speaker,
                        fault.reason.as_str(),
                        false,
                        fault.audio_error_kind,
                        fault.os_error,
                    );
                    sink.on_capture_failed_reported(
                        mic_lost_message(&err.to_string()),
                        RecordingErrorReport::from_diagnostic(
                            RecordingErrorKind::MicLost,
                            Some(Speaker::Me),
                            err.diagnostic(),
                        ),
                    );
                    return;
                }
                sink.on_level(Speaker::Them, 0.0);
                sink.on_error_reported(
                    loopback_skipped_message(&err.to_string()),
                    RecordingErrorReport::from_diagnostic(
                        RecordingErrorKind::LoopbackSkipped,
                        Some(Speaker::Them),
                        err.diagnostic(),
                    ),
                );
                sink.on_stream_rebuilt(
                    speaker,
                    fault.reason.as_str(),
                    false,
                    fault.audio_error_kind,
                    fault.os_error,
                );
                sink.on_source_lost(Speaker::Them);
            }
        }
    }
}

fn source_of(
    speaker: Speaker,
    opened: &Opened<impl Send>,
    frames: Receiver<AudioFrame>,
) -> crate::audio::capture::OpenedSource {
    crate::audio::capture::OpenedSource {
        speaker,
        sample_rate: opened.sample_rate,
        device_name: opened.device_name.clone(),
        frames,
    }
}

fn live_of<S>(speaker: Speaker, frames: Sender<AudioFrame>, opened: Opened<S>) -> Live<S> {
    let pipeline_rate = opened.sample_rate;
    Live {
        speaker,
        pipeline_rate,
        frames,
        opened,
    }
}

fn stopped(stop_rx: &Receiver<()>, wait: Duration) -> bool {
    let received = if wait.is_zero() {
        match stop_rx.try_recv() {
            Ok(()) => true,
            Err(TryRecvError::Disconnected) => true,
            Err(TryRecvError::Empty) => false,
        }
    } else {
        match stop_rx.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        }
    };
    received
}

/// マイクの異常を、相手の声より先に返す。既定の装置の変化は、異常が無いときだけ見る。
fn next_rebuild<B: CaptureBackend>(
    live: &[Live<B::Stream>],
    backend: &mut B,
    poll_defaults: bool,
) -> Option<(usize, StreamFault)> {
    let mut other = None;
    for (index, source) in live.iter().enumerate() {
        let mut found = None;
        loop {
            match source.opened.fault_rx.try_recv() {
                Ok(fault) => found = Some(fault),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if let Some(fault) = found {
            if source.speaker == Speaker::Me {
                return Some((index, fault));
            }
            other = Some((index, fault));
        }
    }
    if let Some(found) = other {
        return Some(found);
    }
    if !poll_defaults {
        return None;
    }
    for (index, source) in live.iter().enumerate() {
        if !source.opened.follows_default {
            continue;
        }
        let Some(endpoint) = backend.default_endpoint(source.speaker) else {
            continue;
        };
        if endpoint != source.opened.endpoint_id {
            return Some((
                index,
                StreamFault::reason_only(RebuildReason::DefaultDeviceChanged),
            ));
        }
    }
    None
}

enum RebuildResult {
    Restored { fallback_notice: Option<String> },
    Failed(CoreError),
    Stopped,
}

fn rebuild_at<B: CaptureBackend>(
    backend: &mut B,
    live: &mut Vec<Live<B::Stream>>,
    index: usize,
    request: &CaptureRequest,
    stop_rx: &Receiver<()>,
    timing: &CaptureTiming,
) -> RebuildResult {
    let speaker = live[index].speaker;
    let pipeline_rate = live[index].pipeline_rate;
    let frames = live[index].frames.clone();
    // 古いストリームを先に捨ててから開く（装置を二重に握らない）。
    // 音声の送信側は `frames` に残すので、処理側は途切れない。
    live.remove(index);
    let mut last_error = CoreError::audio("音声デバイスを開き直せません");
    for attempt in 0..timing.attempts {
        if attempt > 0 && stopped(stop_rx, timing.retry_gap) {
            return RebuildResult::Stopped;
        }
        let target = Some(pipeline_rate);
        let opened = match speaker {
            Speaker::Me => backend
                .open_mic(request.mic_device_id.as_deref(), &frames, target)
                .map(|mic| (mic.opened, mic.fallback_notice)),
            Speaker::Them => backend
                .open_loopback(&frames, target)
                .map(|opened| (opened, None)),
        };
        match opened {
            Ok((opened, notice)) => {
                live.insert(
                    index,
                    Live {
                        speaker,
                        pipeline_rate,
                        frames,
                        opened,
                    },
                );
                return RebuildResult::Restored {
                    fallback_notice: notice,
                };
            }
            Err(err) => last_error = err,
        }
    }
    RebuildResult::Failed(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};
    use std::thread::JoinHandle;
    use std::time::Instant;

    use crate::audio::capture::OpenedSource;

    // [REC-021][REC-035]
    #[test]
    fn cpal_stream_invalidation_asks_for_a_rebuild_and_a_glitch_does_not() {
        let invalidated = CpalError::new(ErrorKind::StreamInvalidated);
        assert_eq!(
            invalidated.to_string(),
            "The stream configuration is no longer valid and must be rebuilt."
        );
        assert_eq!(
            classify_cpal(&invalidated),
            Some(RebuildReason::StreamInvalidated)
        );
        assert_eq!(
            classify_cpal(&CpalError::new(ErrorKind::DeviceNotAvailable)),
            Some(RebuildReason::DeviceUnavailable)
        );
        assert_eq!(classify_cpal(&CpalError::new(ErrorKind::Xrun)), None);
        assert_eq!(
            classify_cpal(&CpalError::new(ErrorKind::DeviceChanged)),
            None
        );
        assert_eq!(
            classify_cpal(&CpalError::new(ErrorKind::RealtimeDenied)),
            None
        );
        assert_eq!(
            classify_cpal(&CpalError::new(ErrorKind::DeviceBusy)),
            Some(RebuildReason::StreamError)
        );
    }

    #[test]
    fn audclnt_hresults_name_the_rebuild_and_ignore_com_apartment_mismatch() {
        // AUDCLNT_E_DEVICE_INVALIDATED
        assert_eq!(
            classify_audclnt(0x8889_0004),
            Some(RebuildReason::DeviceUnavailable)
        );
        // AUDCLNT_E_ENDPOINT_CREATE_FAILED
        assert_eq!(
            classify_audclnt(0x8889_000F),
            Some(RebuildReason::DeviceUnavailable)
        );
        // AUDCLNT_E_RESOURCES_INVALIDATED
        assert_eq!(
            classify_audclnt(0x8889_0026),
            Some(RebuildReason::StreamInvalidated)
        );
        // AUDCLNT_E_DEVICE_IN_USE
        assert_eq!(
            classify_audclnt(0x8889_000A),
            Some(RebuildReason::StreamError)
        );
        // RPC_E_CHANGED_MODE。10 進は、日本語 Windows の「os error -2147417850」。
        assert_eq!(classify_audclnt(0x8001_0106), None);
        assert!(is_com_changed_mode(-2_147_417_850));
        assert!(is_com_changed_mode(0x8001_0106u32 as i32));
        assert!(!is_com_changed_mode(0));
    }

    // [REC-038][REC-039]
    #[test]
    fn product_retries_three_times_and_checks_the_default_about_twice_a_second() {
        let timing = CaptureTiming::product();
        assert_eq!(timing.attempts, 3);
        assert_eq!(timing.retry_gap, Duration::from_millis(200));
        assert_eq!(timing.wake * timing.poll_every, Duration::from_millis(500));
    }

    struct Shared {
        state: Mutex<FakeState>,
        live: Arc<AtomicUsize>,
    }

    struct FakeState {
        default_mic: String,
        default_out: String,
        mics: Vec<String>,
        mic_failures: u32,
        loop_failures: u32,
        opens: Vec<OpenLog>,
        /// いまのストリームへ異常を届ける。作り直すと入れ替わる。
        faults: Vec<(Speaker, Sender<StreamFault>)>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OpenLog {
        speaker: Speaker,
        endpoint: String,
        target_rate: Option<u32>,
        ok: bool,
    }

    struct FakeStream {
        live: Arc<AtomicUsize>,
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct Fake {
        shared: Arc<Shared>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                shared: Arc::new(Shared {
                    live: Arc::new(AtomicUsize::new(0)),
                    state: Mutex::new(FakeState {
                        default_mic: "mic-default".into(),
                        default_out: "out-default".into(),
                        mics: vec!["mic-default".into(), "mic-chosen".into()],
                        mic_failures: 0,
                        loop_failures: 0,
                        opens: Vec::new(),
                        faults: Vec::new(),
                    }),
                }),
            }
        }

        fn lock(&self) -> MutexGuard<'_, FakeState> {
            self.shared.state.lock().unwrap()
        }

        fn push_fault(&self, speaker: Speaker, reason: RebuildReason) {
            self.send_fault(speaker, StreamFault::reason_only(reason));
        }

        fn send_fault(&self, speaker: Speaker, fault: StreamFault) {
            let state = self.lock();
            if let Some((_, tx)) = state.faults.iter().rev().find(|(who, _)| *who == speaker) {
                let _ = tx.send(fault);
            }
        }
    }

    impl CaptureBackend for Fake {
        type Stream = FakeStream;

        fn open_mic(
            &mut self,
            preferred_id: Option<&str>,
            _frames: &Sender<AudioFrame>,
            target_rate: Option<u32>,
        ) -> Result<MicOpened<Self::Stream>> {
            let live = Arc::clone(&self.shared.live);
            let mut state = self.lock();
            if state.mic_failures > 0 {
                state.mic_failures -= 1;
                state.opens.push(OpenLog {
                    speaker: Speaker::Me,
                    endpoint: preferred_id.unwrap_or("mic-default").into(),
                    target_rate,
                    ok: false,
                });
                return Err(CoreError::audio("マイクを開けません"));
            }
            let (endpoint, follows_default, notice) = if let Some(preferred) = preferred_id {
                if state.mics.iter().any(|id| id == preferred) {
                    (preferred.to_string(), false, None)
                } else {
                    (
                        state.default_mic.clone(),
                        true,
                        Some(
                            "選択したマイクが見つからないため、既定のマイクで録音します"
                                .to_string(),
                        ),
                    )
                }
            } else {
                (state.default_mic.clone(), true, None)
            };
            state.opens.push(OpenLog {
                speaker: Speaker::Me,
                endpoint: endpoint.clone(),
                target_rate,
                ok: true,
            });
            Ok(MicOpened {
                opened: open_stream(live, &mut state, Speaker::Me, endpoint, follows_default),
                fallback_notice: notice,
            })
        }

        fn open_loopback(
            &mut self,
            _frames: &Sender<AudioFrame>,
            target_rate: Option<u32>,
        ) -> Result<Opened<Self::Stream>> {
            let live = Arc::clone(&self.shared.live);
            let mut state = self.lock();
            if state.loop_failures > 0 {
                state.loop_failures -= 1;
                let endpoint = state.default_out.clone();
                state.opens.push(OpenLog {
                    speaker: Speaker::Them,
                    endpoint,
                    target_rate,
                    ok: false,
                });
                return Err(CoreError::audio("出力デバイスを開けません"));
            }
            let endpoint = state.default_out.clone();
            state.opens.push(OpenLog {
                speaker: Speaker::Them,
                endpoint: endpoint.clone(),
                target_rate,
                ok: true,
            });
            Ok(open_stream(live, &mut state, Speaker::Them, endpoint, true))
        }

        fn default_endpoint(&mut self, speaker: Speaker) -> Option<String> {
            let state = self.lock();
            Some(match speaker {
                Speaker::Me => state.default_mic.clone(),
                Speaker::Them => state.default_out.clone(),
            })
        }
    }

    fn open_stream(
        live: Arc<AtomicUsize>,
        state: &mut FakeState,
        speaker: Speaker,
        endpoint: String,
        follows_default: bool,
    ) -> Opened<FakeStream> {
        let (tx, rx) = std::sync::mpsc::channel();
        state.faults.retain(|(who, _)| *who != speaker);
        state.faults.push((speaker, tx));
        live.fetch_add(1, Ordering::SeqCst);
        let rate = if endpoint.ends_with("-fast") {
            16_000
        } else {
            48_000
        };
        Opened {
            stream: FakeStream { live },
            fault_rx: rx,
            endpoint_id: endpoint,
            follows_default,
            sample_rate: rate,
            device_name: "模擬".into(),
        }
    }

    struct Records {
        errors: Mutex<Vec<String>>,
        rebuilt: Mutex<Vec<(Speaker, String, bool, Option<AudioErrorKind>, Option<i32>)>>,
        failed: Mutex<Vec<String>>,
        lost: Mutex<Vec<Speaker>>,
    }

    impl Records {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                errors: Mutex::new(Vec::new()),
                rebuilt: Mutex::new(Vec::new()),
                failed: Mutex::new(Vec::new()),
                lost: Mutex::new(Vec::new()),
            })
        }
    }

    impl RecorderSink for Records {
        fn on_transcript(&self, _: Speaker, _: i64, _: i64, _: String) {}
        fn on_level(&self, _: Speaker, _: f32) {}
        fn on_error(&self, message: String) {
            self.errors.lock().unwrap().push(message);
        }
        fn on_stream_rebuilt(
            &self,
            speaker: Speaker,
            reason: &str,
            restored: bool,
            audio_error_kind: Option<AudioErrorKind>,
            os_error: Option<i32>,
        ) {
            self.rebuilt.lock().unwrap().push((
                speaker,
                reason.to_string(),
                restored,
                audio_error_kind,
                os_error,
            ));
        }
        fn on_capture_failed(&self, message: String) {
            self.failed.lock().unwrap().push(message);
        }
        fn on_source_lost(&self, speaker: Speaker) {
            self.lost.lock().unwrap().push(speaker);
        }
    }

    struct Running {
        handle: Option<JoinHandle<()>>,
        stop_tx: Option<Sender<()>>,
        ready_rx: Receiver<Result<Vec<OpenedSource>>>,
        shared: Arc<Shared>,
        sink: Arc<Records>,
    }

    impl Running {
        fn start(fake: Fake, capture_system_audio: bool, mic: Option<&str>) -> Self {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            let shared = Arc::clone(&fake.shared);
            let sink = Records::new();
            let sink_thread = Arc::clone(&sink);
            let mic_id = mic.map(str::to_string);
            let handle = std::thread::Builder::new()
                .name("test-capture".into())
                .spawn(move || {
                    let mut fake = fake;
                    serve_with(
                        &mut fake,
                        CaptureRequest {
                            mic_device_id: mic_id,
                            capture_system_audio,
                            timing: CaptureTiming {
                                wake: Duration::from_millis(5),
                                poll_every: 1,
                                attempts: 3,
                                retry_gap: Duration::from_millis(0),
                            },
                        },
                        sink_thread,
                        &stop_rx,
                        &ready_tx,
                    );
                })
                .unwrap();
            Self {
                handle: Some(handle),
                stop_tx: Some(stop_tx),
                ready_rx,
                shared,
                sink,
            }
        }

        fn ready(&self) -> Vec<OpenedSource> {
            self.ready_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
        }

        fn opens(&self) -> Vec<OpenLog> {
            self.shared.state.lock().unwrap().opens.clone()
        }

        /// 条件が揃うまで、2 秒を上限に 5 ミリ秒ごとに見る。
        /// 開きの記録は知らせより先に残る。知らせそのものを条件にする。
        fn wait_until(&self, what: &str, mut pred: impl FnMut() -> bool) {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if pred() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!(
                "{what}が来ない: opens={:?} errors={:?} rebuilt={:?} failed={:?} lost={:?}",
                self.opens(),
                self.sink.errors.lock().unwrap().clone(),
                self.sink.rebuilt.lock().unwrap().clone(),
                self.sink.failed.lock().unwrap().clone(),
                self.sink.lost.lock().unwrap().clone(),
            );
        }

        fn wait_opens(&self, pred: impl Fn(&[OpenLog]) -> bool) {
            self.wait_until("開き直し", || pred(&self.opens()));
        }

        fn stop(mut self) {
            drop(self.stop_tx.take());
            let _ = self.handle.take().unwrap().join();
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            drop(self.stop_tx.take());
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    // [REC-035][REC-036][REC-037][LOG-052]
    #[test]
    fn default_output_change_reopens_loopback_on_the_same_recording() {
        let running = Running::start(Fake::new(), true, None);
        let sources = running.ready();
        let them = &sources[1];
        assert_eq!(them.speaker, Speaker::Them);
        assert_eq!(them.sample_rate, 48_000);
        assert!(matches!(them.frames.try_recv(), Err(TryRecvError::Empty)));

        running.lock_default_out("out-fast");
        running.wait_opens(|opens| {
            opens.iter().any(|open| {
                open.speaker == Speaker::Them
                    && open.ok
                    && open.endpoint == "out-fast"
                    && open.target_rate == Some(48_000)
            })
        });
        // 開いた記録のあとに on_stream_rebuilt が届く。届いてから読む。
        let sink = Arc::clone(&running.sink);
        running.wait_until("作り直しの知らせ", || {
            !sink.rebuilt.lock().unwrap().is_empty()
        });
        let rebuilt = running.sink.rebuilt.lock().unwrap().clone();
        assert_eq!(
            rebuilt,
            vec![(
                Speaker::Them,
                "defaultDeviceChanged".into(),
                true,
                None,
                None,
            )]
        );
        // 処理側の受信は閉じない。サンプルレートは、始めたときの 48kHz のまま渡す。
        assert!(matches!(them.frames.try_recv(), Err(TryRecvError::Empty)));
        assert!(running.sink.failed.lock().unwrap().is_empty());
        let shared = Arc::clone(&running.shared);
        running.stop();
        assert_eq!(shared.live.load(Ordering::SeqCst), 0);
        assert!(matches!(
            them.frames.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }

    impl Running {
        fn lock_default_out(&self, id: &str) {
            self.shared.state.lock().unwrap().default_out = id.into();
        }
    }

    // [REC-035]
    #[test]
    fn a_rebuild_opens_the_endpoint_that_is_current_at_that_time() {
        // 既定のマイクが変わった。
        let running = Running::start(Fake::new(), false, None);
        let sources = running.ready();
        assert_eq!(running.opens()[0].endpoint, "mic-default");
        running.shared.state.lock().unwrap().default_mic = "mic-next".into();
        expect_reopened_mic(running, &sources, "defaultDeviceChanged");

        // 選んだマイクのストリームが無効になるか、マイクが使えなくなり、そのマイクはもう無い。
        for (reason, name) in [
            (RebuildReason::StreamInvalidated, "streamInvalidated"),
            (RebuildReason::DeviceUnavailable, "deviceUnavailable"),
        ] {
            let running = Running::start(Fake::new(), false, Some("mic-chosen"));
            let sources = running.ready();
            assert_eq!(running.opens()[0].endpoint, "mic-chosen");
            {
                let mut state = running.shared.state.lock().unwrap();
                state.mics = vec!["mic-next".into()];
                state.default_mic = "mic-next".into();
                let (_, fault) = state.faults.last().unwrap();
                fault.send(StreamFault::reason_only(reason)).unwrap();
            }
            expect_reopened_mic(running, &sources, name);
        }
    }

    /// 同じ録音のまま、いまの既定のマイク `mic-next` で開き直したことを確かめる。
    fn expect_reopened_mic(running: Running, sources: &[OpenedSource], reason: &str) {
        let sink = Arc::clone(&running.sink);
        running.wait_until("作り直しの知らせ", || {
            !sink.rebuilt.lock().unwrap().is_empty()
        });
        assert_eq!(
            sink.rebuilt.lock().unwrap().as_slice(),
            &[(Speaker::Me, reason.into(), true, None, None)]
        );
        let opens = running.opens();
        assert_eq!(opens.len(), 2, "{opens:?}");
        assert!(opens[1].ok);
        assert_eq!(opens[1].endpoint, "mic-next");
        assert!(matches!(
            sources[0].frames.try_recv(),
            Err(TryRecvError::Empty)
        ));
        assert!(sink.failed.lock().unwrap().is_empty());
        running.stop();
    }

    #[test]
    fn chosen_mic_does_not_follow_the_default_mic() {
        let running = Running::start(Fake::new(), false, Some("mic-chosen"));
        let _ = running.ready();
        running.shared.state.lock().unwrap().default_mic = "mic-default".into();
        std::thread::sleep(Duration::from_millis(40));
        let mic_opens = running
            .opens()
            .into_iter()
            .filter(|open| open.speaker == Speaker::Me)
            .count();
        assert_eq!(mic_opens, 1);
        assert!(running.sink.rebuilt.lock().unwrap().is_empty());
        running.stop();
    }

    // [REC-018][REC-041]
    #[test]
    fn loopback_that_cannot_reopen_keeps_the_microphone() {
        let fake = Fake::new();
        let running = Running::start(fake, true, None);
        let sources = running.ready();
        let mic = &sources[0].frames;
        {
            let mut state = running.shared.state.lock().unwrap();
            state.loop_failures = 10;
        }
        // 既定が変わったあとに開けない。
        running.lock_default_out("out-gone");
        running.wait_opens(|opens| {
            opens
                .iter()
                .filter(|open| open.speaker == Speaker::Them && !open.ok)
                .count()
                >= 3
        });
        // 失敗の記録のあと、エラー、作り直し、on_source_lost の順に届く。
        // 最後の知らせまで待ってから読む。
        let sink = Arc::clone(&running.sink);
        running.wait_until("相手の音源を外した知らせ", || {
            !sink.lost.lock().unwrap().is_empty()
        });
        let errors = running.sink.errors.lock().unwrap().clone();
        assert!(
            errors.iter().any(
                |message| message.starts_with("相手の声は取り込まず、マイクだけで録音します（")
            ),
            "{errors:?}"
        );
        assert_eq!(
            running.sink.lost.lock().unwrap().as_slice(),
            &[Speaker::Them]
        );
        assert_eq!(
            running.sink.rebuilt.lock().unwrap().as_slice(),
            &[(
                Speaker::Them,
                "defaultDeviceChanged".into(),
                false,
                None,
                None,
            )]
        );
        assert!(running.sink.failed.lock().unwrap().is_empty());
        assert!(matches!(mic.try_recv(), Err(TryRecvError::Empty)));
        let shared = Arc::clone(&running.shared);
        assert_eq!(shared.live.load(Ordering::SeqCst), 1);
        running.stop();
        assert_eq!(shared.live.load(Ordering::SeqCst), 0);
    }

    // [REC-040]
    #[test]
    fn microphone_that_cannot_reopen_stops_the_recording_and_drops_streams() {
        let running = Running::start(Fake::new(), true, None);
        let mut sources = running.ready();
        let mic = sources.remove(0).frames;
        running.shared.state.lock().unwrap().mic_failures = 10;
        let shared_fake = Fake {
            shared: Arc::clone(&running.shared),
        };
        shared_fake.push_fault(Speaker::Me, RebuildReason::DeviceUnavailable);
        // on_capture_failed が最後に届く。その前の作り直しも、ここから先で読める。
        let sink = Arc::clone(&running.sink);
        running.wait_until("マイクを失った知らせ", || {
            !sink.failed.lock().unwrap().is_empty()
        });
        let failed = running.sink.failed.lock().unwrap().clone();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].starts_with("自分の音声デバイスを開き直せなかったため、録音を停止しました: "),
            "{}",
            failed[0]
        );
        assert_eq!(
            running.sink.rebuilt.lock().unwrap().as_slice(),
            &[(Speaker::Me, "deviceUnavailable".into(), false, None, None)]
        );
        let shared = Arc::clone(&running.shared);
        drop(running);
        assert_eq!(shared.live.load(Ordering::SeqCst), 0);
        assert!(matches!(mic.try_recv(), Err(TryRecvError::Disconnected)));
    }

    /// 作り直しの理由に畳む前の、cpal の種類と OS の番号を知らせまで残す。
    // [REC-036][REC-037][LOG-052]
    #[test]
    fn a_stream_fault_keeps_the_cpal_kind_and_the_os_error() {
        let running = Running::start(Fake::new(), false, None);
        let _ = running.ready();
        Fake {
            shared: Arc::clone(&running.shared),
        }
        .send_fault(
            Speaker::Me,
            StreamFault {
                reason: RebuildReason::StreamError,
                audio_error_kind: Some(AudioErrorKind::DeviceBusy),
                os_error: Some(-2004287478),
            },
        );
        let sink = Arc::clone(&running.sink);
        running.wait_until("作り直しの知らせ", || {
            !sink.rebuilt.lock().unwrap().is_empty()
        });
        assert_eq!(
            running.sink.rebuilt.lock().unwrap().as_slice(),
            &[(
                Speaker::Me,
                "streamError".into(),
                true,
                Some(AudioErrorKind::DeviceBusy),
                Some(-2004287478),
            )]
        );
        running.stop();
    }

    /// 開き直せたときは、理由が異常でも既定の装置の変更でも、画面へ送る知らせを出さない。
    // [REC-036]
    #[test]
    fn a_rebuilt_stream_is_not_shown_on_the_screen() {
        let running = Running::start(Fake::new(), true, None);
        let _ = running.ready();
        Fake {
            shared: Arc::clone(&running.shared),
        }
        .push_fault(Speaker::Me, RebuildReason::StreamInvalidated);
        running.lock_default_out("out-fast");
        let sink = Arc::clone(&running.sink);
        running.wait_until("2 つの音源の作り直しの知らせ", || {
            sink.rebuilt.lock().unwrap().len() == 2
        });
        assert!(sink
            .rebuilt
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, restored, _, _)| *restored));
        let shared = Arc::clone(&running.shared);
        assert_eq!(shared.live.load(Ordering::SeqCst), 2, "録音を続けている");
        running.stop();
        assert!(sink.errors.lock().unwrap().is_empty());
        assert!(sink.failed.lock().unwrap().is_empty());
        assert!(sink.lost.lock().unwrap().is_empty());
    }

    /// 録音の開始は、手動か自動かを受け取らない。直前の開始が失敗していても、その時点の端点を指定して開く。
    // [REC-042]
    #[test]
    fn a_start_after_a_failed_start_opens_the_current_endpoints() {
        let crate::session::SessionOptions {
            mic_device_id,
            capture_system_audio: _,
        } = crate::session::SessionOptions::default();
        assert_eq!(mic_device_id, None);

        let fake = Fake::new();
        let shared = Arc::clone(&fake.shared);
        shared.state.lock().unwrap().mic_failures = 1;
        let failed = Running::start(fake, true, mic_device_id.as_deref());
        assert!(failed
            .ready_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_err());
        failed.stop();

        {
            let mut state = shared.state.lock().unwrap();
            state.default_mic = "mic-next".into();
            state.default_out = "out-next".into();
            state.opens.clear();
        }
        let again = Running::start(
            Fake {
                shared: Arc::clone(&shared),
            },
            true,
            mic_device_id.as_deref(),
        );
        let _ = again.ready();
        let opens: Vec<_> = again
            .opens()
            .into_iter()
            .map(|open| (open.speaker, open.endpoint, open.ok))
            .collect();
        assert_eq!(
            opens,
            [
                (Speaker::Me, "mic-next".to_string(), true),
                (Speaker::Them, "out-next".to_string(), true),
            ]
        );
        again.stop();
    }

    // [REC-037][LOG-052]
    #[test]
    fn a_microphone_that_cannot_reopen_keeps_the_cpal_kind_and_the_os_error() {
        let running = Running::start(Fake::new(), false, None);
        let _ = running.ready();
        running.shared.state.lock().unwrap().mic_failures = 10;
        Fake {
            shared: Arc::clone(&running.shared),
        }
        .send_fault(
            Speaker::Me,
            StreamFault {
                reason: RebuildReason::StreamError,
                audio_error_kind: Some(AudioErrorKind::DeviceBusy),
                os_error: Some(-2004287478),
            },
        );
        // on_capture_failed が最後に届く。その前の作り直しも、ここから先で読める。
        let sink = Arc::clone(&running.sink);
        running.wait_until("マイクを失った知らせ", || {
            !sink.failed.lock().unwrap().is_empty()
        });
        assert_eq!(
            running.sink.rebuilt.lock().unwrap().as_slice(),
            &[(
                Speaker::Me,
                "streamError".into(),
                false,
                Some(AudioErrorKind::DeviceBusy),
                Some(-2004287478),
            )]
        );
        running.stop();
    }

    // [REC-018][REC-037][LOG-052]
    #[test]
    fn a_loopback_that_cannot_reopen_keeps_the_cpal_kind_and_the_os_error() {
        let running = Running::start(Fake::new(), true, None);
        let _ = running.ready();
        running.shared.state.lock().unwrap().loop_failures = 10;
        Fake {
            shared: Arc::clone(&running.shared),
        }
        .send_fault(
            Speaker::Them,
            StreamFault {
                reason: RebuildReason::StreamError,
                audio_error_kind: Some(AudioErrorKind::DeviceBusy),
                os_error: Some(-2004287478),
            },
        );
        // on_source_lost が最後に届く。その前の作り直しも、ここから先で読める。
        let sink = Arc::clone(&running.sink);
        running.wait_until("相手の音源を外した知らせ", || {
            !sink.lost.lock().unwrap().is_empty()
        });
        assert_eq!(
            running.sink.rebuilt.lock().unwrap().as_slice(),
            &[(
                Speaker::Them,
                "streamError".into(),
                false,
                Some(AudioErrorKind::DeviceBusy),
                Some(-2004287478),
            )]
        );
        running.stop();
    }

    // [REC-018]
    #[test]
    fn loopback_missing_at_start_records_from_the_microphone_only() {
        let fake = Fake::new();
        fake.lock().loop_failures = 1;
        let running = Running::start(fake, true, None);
        let sources = running.ready();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].speaker, Speaker::Me);
        let errors = running.sink.errors.lock().unwrap().clone();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("相手の声は取り込まず、マイクだけで録音します（"));
        assert!(running.sink.rebuilt.lock().unwrap().is_empty());
        running.stop();
    }

    // [REC-038]
    #[test]
    fn stopping_during_a_retry_does_not_report_that_the_microphone_was_lost() {
        let fake = Fake::new();
        let shared = Arc::clone(&fake.shared);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let sink = Records::new();
        let sink_thread = Arc::clone(&sink);
        let handle = std::thread::spawn(move || {
            let mut fake = fake;
            serve_with(
                &mut fake,
                CaptureRequest {
                    mic_device_id: None,
                    capture_system_audio: false,
                    timing: CaptureTiming {
                        wake: Duration::from_millis(5),
                        poll_every: 1,
                        attempts: 5,
                        retry_gap: Duration::from_millis(200),
                    },
                },
                sink_thread,
                &stop_rx,
                &ready_tx,
            );
        });
        let _ = ready_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        shared.state.lock().unwrap().mic_failures = 10;
        Fake {
            shared: Arc::clone(&shared),
        }
        .push_fault(Speaker::Me, RebuildReason::StreamInvalidated);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let failed_opens = shared
                .state
                .lock()
                .unwrap()
                .opens
                .iter()
                .filter(|open| open.speaker == Speaker::Me && !open.ok)
                .count();
            if failed_opens >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(stop_tx);
        let _ = handle.join();
        assert!(sink.failed.lock().unwrap().is_empty());
        let failed_opens = shared
            .state
            .lock()
            .unwrap()
            .opens
            .iter()
            .filter(|open| open.speaker == Speaker::Me && !open.ok)
            .count();
        assert!(failed_opens >= 1, "作り直しが始まる前に止まった");
        assert!(
            failed_opens < 5,
            "試し切りの前に、回数の上限まで開いた: {failed_opens}"
        );
        assert_eq!(shared.live.load(Ordering::SeqCst), 0);
    }
}
