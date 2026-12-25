//! cpal による音声の取り込み。
//!
//! - マイク: 入力デバイスから取り込み「自分」とする
//! - システム音声: 既定の出力デバイスを WASAPI のループバックで取り込み「相手」とする（Windows のみ）。
//!   cpal は出力デバイスに対して入力ストリームを作ると、ループバック録音になる。
//!
//! 既定の装置は、cpal の仮想の既定装置（`ActivateAudioInterfaceAsync`）では開かない。
//! その時点の端点を指定して開く。仮想の既定装置は、装置の変更通知のあと
//! `RPC_E_CHANGED_MODE` で開けなくなる。

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig, SupportedStreamConfig};

use super::dsp::Resampler;
use super::supervisor::{
    self, CaptureBackend, CaptureRequest, CaptureTiming, MicOpened, Opened as Supervised,
    StreamFault,
};
use crate::error::{AudioErrorKind, AudioOp, CoreError, Result};
use crate::recorder::{AudioFrame, RecorderSink};
use crate::time::Moment;
use crate::transcript::Speaker;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// cpal 0.18.2 の `Error` は OS の番号を欄に持たず、`source()` も返さない。
/// WASAPI は `std::io::Error::from(windows::core::Error).to_string()` を message にし、
/// その文末が ` (os error N)` になる。文末がそうでないものは番号を持たない。
fn cpal_os_error(err: &cpal::Error) -> Option<i32> {
    err.message().and_then(parse_os_error_suffix)
}

/// cpal 0.18.2 の `ErrorKind` を、ログの固定値にする。今後足される種類は `other` にする。
fn cpal_error_kind(kind: cpal::ErrorKind) -> AudioErrorKind {
    use cpal::ErrorKind as K;
    match kind {
        K::DeviceBusy => AudioErrorKind::DeviceBusy,
        K::DeviceChanged => AudioErrorKind::DeviceChanged,
        K::DeviceNotAvailable => AudioErrorKind::DeviceNotAvailable,
        K::HostUnavailable => AudioErrorKind::HostUnavailable,
        K::InvalidInput => AudioErrorKind::InvalidInput,
        K::PermissionDenied => AudioErrorKind::PermissionDenied,
        K::RealtimeDenied => AudioErrorKind::RealtimeDenied,
        K::ResourceExhausted => AudioErrorKind::ResourceExhausted,
        K::StreamInvalidated => AudioErrorKind::StreamInvalidated,
        K::UnsupportedConfig => AudioErrorKind::UnsupportedConfig,
        K::UnsupportedOperation => AudioErrorKind::UnsupportedOperation,
        K::Xrun => AudioErrorKind::Xrun,
        K::BackendError => AudioErrorKind::BackendError,
        K::Other => AudioErrorKind::Other,
        _ => AudioErrorKind::Other,
    }
}

/// 作り直す異常だけを返す。理由に畳む前に、cpal の種類と取れた OS の番号を残す。
fn stream_fault(err: &cpal::Error) -> Option<StreamFault> {
    let reason = supervisor::classify_cpal(err)?;
    Some(StreamFault {
        reason,
        audio_error_kind: Some(cpal_error_kind(err.kind())),
        os_error: cpal_os_error(err),
    })
}

/// 文末の ` (os error N)` の N だけを返す。途中の番号や、後ろに文が続くものは取らない。
fn parse_os_error_suffix(message: &str) -> Option<i32> {
    const MARK: &str = " (os error ";
    let start = message.rfind(MARK)?;
    let rest = &message[start + MARK.len()..];
    let end = rest.find(')')?;
    if end + 1 != rest.len() {
        return None;
    }
    let number = &rest[..end];
    let digits = number.strip_prefix('-').unwrap_or(number);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

fn audio_error(op: AudioOp, err: &cpal::Error) -> CoreError {
    CoreError::audio_with(
        format!("{}: {err}", op.context()),
        op,
        cpal_os_error(err),
        Some(cpal_error_kind(err.kind())),
    )
}

/// Windows のプライバシー設定で、マイクを使うことが許可されていないときの知らせ。
pub const MSG_MIC_ACCESS_DENIED: &str = "マイクを使う許可がありません。Windows の「設定」→「プライバシーとセキュリティ」（Windows 10 では「プライバシー」）→「マイク」で、\
「マイクへのアクセス」と「デスクトップ アプリがマイクにアクセスできるようにする」をオンにしてください";

/// 選んだマイクが無いとき、既定のマイクで続ける知らせ。
pub(crate) const MIC_FALLBACK_NOTICE: &str =
    "選択したマイクが見つからないため、既定のマイクで録音します";

pub(crate) const MSG_MIC_MISSING: &str = "マイクが見つかりません。接続と Windows のプライバシー設定（マイクへのアクセス）を確認してください";

/// 音声デバイスのエラーが「アクセスが拒否された」（E_ACCESSDENIED。プライバシー設定でマイクが許可されていない）か。
/// 文は Windows の言語で変わるので、番号（10 進・16 進）と、英語・日本語の文のどれかで見分ける
pub fn is_access_denied(err: &str) -> bool {
    [
        "-2147024891",
        "0x80070005",
        "0X80070005",
        "E_ACCESSDENIED",
        "Access is denied",
        "アクセスが拒否されました",
    ]
    .iter()
    .any(|sign| err.contains(sign))
}

/// マイク（自分）を開けなかったときのエラー。プライバシー設定で許可されていないときは、どこを直せばよいかを知らせる。
fn device_error(speaker: Speaker, op: AudioOp, err: &cpal::Error) -> CoreError {
    let text = err.to_string();
    if speaker == Speaker::Me && is_access_denied(&text) {
        return CoreError::audio_with(
            MSG_MIC_ACCESS_DENIED,
            op,
            cpal_os_error(err),
            Some(cpal_error_kind(err.kind())),
        );
    }
    audio_error(op, err)
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "（名前を取得できないデバイス）".to_string())
}

fn device_id(device: &cpal::Device) -> Option<String> {
    device.id().ok().map(|id| id.to_string())
}

/// このスレッドを MTA にしてから cpal を使う。
/// cpal は STA で `CoInitializeEx` し、成功するとスレッド終了時に `CoUninitialize` する。
/// 先に MTA にしておくと、その呼び出しは `RPC_E_CHANGED_MODE` になり、解除されない。
/// 同じスレッドでは 1 回だけ初期化する（参照カウントを増やし続けない）。
fn ensure_mta() {
    #[cfg(windows)]
    {
        use std::cell::Cell;
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        thread_local! {
            static READY: Cell<bool> = const { Cell::new(false) };
        }
        READY.with(|ready| {
            if ready.get() {
                return;
            }
            let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
            if hr == 0 || hr == 1 || supervisor::is_com_changed_mode(hr) {
                ready.set(true);
            }
        });
    }
}

/// 録音に使えるマイクの一覧。
pub fn list_input_devices() -> Result<Vec<AudioDevice>> {
    #[cfg(feature = "e2e")]
    if crate::e2e::audio::enabled() {
        return Ok(crate::e2e::audio::devices());
    }
    ensure_mta();
    let host = cpal::default_host();
    let default_id = host.default_input_device().as_ref().and_then(device_id);
    let devices = host
        .input_devices()
        .map_err(|e| audio_error(AudioOp::ListInputDevices, &e))?;
    Ok(devices
        .filter_map(|device| {
            let id = device_id(&device)?;
            Some(AudioDevice {
                is_default: Some(&id) == default_id.as_ref(),
                name: device_name(&device),
                id,
            })
        })
        .collect())
}

/// 開いた音源。`frames` にモノラル化した音声が届く。
pub struct OpenedSource {
    pub speaker: Speaker,
    pub sample_rate: u32,
    pub device_name: String,
    pub frames: Receiver<AudioFrame>,
}

/// マイクと（指定があれば）システム音声を、停止まで取り込む。
/// ストリームが無効になったときと、既定の装置が変わったときは、同じ送信側のまま作り直す。
/// 音源の一覧は、開けた時点で `ready_tx` に 1 回送る。
pub fn serve(
    mic_device_id: Option<&str>,
    capture_system_audio: bool,
    sink: Arc<dyn RecorderSink>,
    stop_rx: Receiver<()>,
    ready_tx: Sender<Result<Vec<OpenedSource>>>,
) {
    #[cfg(feature = "e2e")]
    if crate::e2e::audio::enabled() {
        serve_e2e(capture_system_audio, sink, stop_rx, ready_tx);
        return;
    }
    let mut backend = CpalBackend::new();
    supervisor::serve_with(
        &mut backend,
        CaptureRequest {
            mic_device_id: mic_device_id.map(str::to_string),
            capture_system_audio,
            timing: CaptureTiming::product(),
        },
        sink,
        &stop_rx,
        &ready_tx,
    );
}

#[cfg(feature = "e2e")]
fn serve_e2e(
    capture_system_audio: bool,
    sink: Arc<dyn RecorderSink>,
    stop_rx: Receiver<()>,
    ready_tx: Sender<Result<Vec<OpenedSource>>>,
) {
    use crate::e2e::audio::open;
    match open_with(
        capture_system_audio,
        sink,
        || open(Speaker::Me),
        || open(Speaker::Them),
    ) {
        Ok((guards, sources)) => {
            if ready_tx.send(Ok(sources)).is_err() {
                return;
            }
            let _ = stop_rx.recv();
            drop(guards);
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
        }
    }
}

struct CpalBackend {
    host: cpal::Host,
}

impl CpalBackend {
    fn new() -> Self {
        ensure_mta();
        Self {
            host: cpal::default_host(),
        }
    }
}

impl CaptureBackend for CpalBackend {
    type Stream = cpal::Stream;

    fn open_mic(
        &mut self,
        preferred_id: Option<&str>,
        frames: &Sender<AudioFrame>,
        target_rate: Option<u32>,
    ) -> Result<MicOpened<Self::Stream>> {
        let (device, endpoint_id, follows_default, notice) = match preferred_id {
            Some(id) => match device_by_stored_id(&self.host, id) {
                Some(device) => (device, id.to_string(), false, None),
                None => {
                    let (device, endpoint_id) = default_input(&self.host)?;
                    (
                        device,
                        endpoint_id,
                        true,
                        Some(MIC_FALLBACK_NOTICE.to_string()),
                    )
                }
            },
            None => {
                let (device, endpoint_id) = default_input(&self.host)?;
                (device, endpoint_id, true, None)
            }
        };
        let opened = open_capture(
            &device,
            Speaker::Me,
            endpoint_id,
            follows_default,
            frames,
            target_rate,
            |device| device.default_input_config(),
        )?;
        Ok(MicOpened {
            opened,
            fallback_notice: notice,
        })
    }

    fn open_loopback(
        &mut self,
        frames: &Sender<AudioFrame>,
        target_rate: Option<u32>,
    ) -> Result<Supervised<Self::Stream>> {
        #[cfg(not(windows))]
        {
            let _ = (frames, target_rate);
            return Err(CoreError::audio(
                "相手の声（システム音声）の取り込みは Windows のみ対応しています",
            ));
        }
        #[cfg(windows)]
        {
            let (device, endpoint_id) = default_output(&self.host)?;
            open_capture(
                &device,
                Speaker::Them,
                endpoint_id,
                true,
                frames,
                target_rate,
                |device| device.default_output_config(),
            )
        }
    }

    fn default_endpoint(&mut self, speaker: Speaker) -> Option<String> {
        let device = match speaker {
            Speaker::Me => self.host.default_input_device(),
            Speaker::Them => self.host.default_output_device(),
        }?;
        device.id().ok().map(|id| id.to_string())
    }
}

/// 仮想の既定装置から、いまの端点を指定した装置を得る。
fn concrete_default(
    host: &cpal::Host,
    device: cpal::Device,
    missing: &str,
) -> Result<(cpal::Device, String)> {
    let id = device
        .id()
        .map_err(|err| audio_error(AudioOp::ReadDeviceId, &err))?;
    let key = id.to_string();
    let concrete = host
        .device_by_id(&id)
        .ok_or_else(|| CoreError::audio(missing))?;
    Ok((concrete, key))
}

fn default_input(host: &cpal::Host) -> Result<(cpal::Device, String)> {
    let device = host
        .default_input_device()
        .ok_or_else(|| CoreError::audio(MSG_MIC_MISSING))?;
    concrete_default(host, device, MSG_MIC_MISSING)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn default_output(host: &cpal::Host) -> Result<(cpal::Device, String)> {
    let device = host
        .default_output_device()
        .ok_or_else(|| CoreError::audio("音声の出力デバイスが見つかりません"))?;
    concrete_default(host, device, "音声の出力デバイスが見つかりません")
}

fn device_by_stored_id(host: &cpal::Host, id: &str) -> Option<cpal::Device> {
    let parsed = id.parse().ok()?;
    host.device_by_id(&parsed)
}

fn open_capture(
    device: &cpal::Device,
    speaker: Speaker,
    endpoint_id: String,
    follows_default: bool,
    frames: &Sender<AudioFrame>,
    target_rate: Option<u32>,
    config_of: impl FnOnce(&cpal::Device) -> std::result::Result<SupportedStreamConfig, cpal::Error>,
) -> Result<Supervised<cpal::Stream>> {
    let (config_op, open_op, start_op) = match speaker {
        Speaker::Me => (AudioOp::ReadMicConfig, AudioOp::OpenMic, AudioOp::StartMic),
        Speaker::Them => (
            AudioOp::ReadOutputConfig,
            AudioOp::OpenLoopback,
            AudioOp::StartLoopback,
        ),
    };
    let config = config_of(device).map_err(|err| device_error(speaker, config_op, &err))?;
    let sample_rate = config.sample_rate();
    let pipeline_rate = target_rate.unwrap_or(sample_rate);
    let (fault_tx, fault_rx) = channel();
    let frames = frames.clone();
    let stream = build_stream(device, config, frames, speaker, fault_tx, pipeline_rate)
        .map_err(|err| device_error(speaker, open_op, &err))?;
    stream
        .play()
        .map_err(|err| device_error(speaker, start_op, &err))?;
    Ok(Supervised {
        stream,
        fault_rx,
        endpoint_id,
        follows_default,
        sample_rate: pipeline_rate,
        device_name: device_name(device),
    })
}

fn build_stream(
    device: &cpal::Device,
    config: SupportedStreamConfig,
    frames: Sender<AudioFrame>,
    speaker: Speaker,
    fault_tx: Sender<StreamFault>,
    pipeline_rate: u32,
) -> std::result::Result<cpal::Stream, cpal::Error> {
    let format = config.sample_format();
    let device_rate = config.sample_rate();
    let stream_config: StreamConfig = config.into();
    match format {
        SampleFormat::F32 => build_typed::<f32>(
            device,
            stream_config,
            frames,
            speaker,
            fault_tx,
            device_rate,
            pipeline_rate,
        ),
        SampleFormat::I16 => build_typed::<i16>(
            device,
            stream_config,
            frames,
            speaker,
            fault_tx,
            device_rate,
            pipeline_rate,
        ),
        SampleFormat::I32 => build_typed::<i32>(
            device,
            stream_config,
            frames,
            speaker,
            fault_tx,
            device_rate,
            pipeline_rate,
        ),
        SampleFormat::U16 => build_typed::<u16>(
            device,
            stream_config,
            frames,
            speaker,
            fault_tx,
            device_rate,
            pipeline_rate,
        ),
        SampleFormat::U8 => build_typed::<u8>(
            device,
            stream_config,
            frames,
            speaker,
            fault_tx,
            device_rate,
            pipeline_rate,
        ),
        other => Err(cpal::Error::with_message(
            cpal::ErrorKind::UnsupportedConfig,
            format!("未対応の音声フォーマットです: {other}"),
        )),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: StreamConfig,
    frames: Sender<AudioFrame>,
    _speaker: Speaker,
    fault_tx: Sender<StreamFault>,
    device_rate: u32,
    pipeline_rate: u32,
) -> std::result::Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let mut resampler = Resampler::new(device_rate, pipeline_rate);
    device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mono = downmix_samples(data, channels);
            let samples = resampler.process(&mono);
            if samples.is_empty() {
                return;
            }
            let _ = frames.send(AudioFrame {
                captured_at: Moment::now(),
                samples,
            });
        },
        move |err: cpal::Error| {
            if let Some(fault) = stream_fault(&err) {
                let _ = fault_tx.send(fault);
            }
        },
        None,
    )
}

fn downmix_samples<T>(data: &[T], channels: usize) -> Vec<f32>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    if channels <= 1 {
        data.iter()
            .map(|sample| sample.to_sample::<f32>())
            .collect()
    } else {
        data.chunks_exact(channels)
            .map(|frame| {
                frame
                    .iter()
                    .map(|sample| sample.to_sample::<f32>())
                    .sum::<f32>()
                    / channels as f32
            })
            .collect()
    }
}

/// 取り込みを続けているあいだ保持するもの。破棄すると取り込みが止まる。
#[cfg(feature = "e2e")]
pub type CaptureGuard = Box<dyn std::any::Any>;

#[cfg(feature = "e2e")]
fn open_with<G: 'static>(
    capture_system_audio: bool,
    sink: Arc<dyn RecorderSink>,
    open_mic: impl FnOnce() -> Result<(G, OpenedSource)>,
    open_system: impl FnOnce() -> Result<(G, OpenedSource)>,
) -> Result<(Vec<CaptureGuard>, Vec<OpenedSource>)> {
    let mut guards: Vec<CaptureGuard> = Vec::new();
    let mut sources = Vec::new();

    let (guard, source) = open_mic()?;
    guards.push(Box::new(guard));
    sources.push(source);

    if capture_system_audio {
        match open_system() {
            Ok((guard, source)) => {
                guards.push(Box::new(guard));
                sources.push(source);
            }
            Err(err) => sink.on_error(supervisor::loopback_skipped_message(&err.to_string())),
        }
    }
    Ok((guards, sources))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::dsp::Resampler;

    /// Windows のプライバシー設定でマイクが許可されていないときは、英語の技術的な文ではなく、直す場所を知らせる。
    /// ログには操作と OS の番号だけを残し、装置のパスは残さない。
    // [REC-022][LOG-053][LOG-054][LOG-060]
    #[test]
    fn microphone_access_denied_is_explained() {
        let english = "Failed to initialize audio client: Access is denied. (os error -2147024891)";
        let japanese =
            "オーディオ クライアントを初期化できません: アクセスが拒否されました。 (os error -2147024891)";
        let hex = "IAudioClient::Initialize failed: 0x80070005";
        assert!(MSG_MIC_ACCESS_DENIED.contains(
            "「プライバシーとセキュリティ」（Windows 10 では「プライバシー」）→「マイク」"
        ));
        for err in [english, japanese, hex] {
            assert!(is_access_denied(err), "{err}");
            let cpal_err = cpal::Error::with_message(cpal::ErrorKind::BackendError, err);
            match device_error(Speaker::Me, AudioOp::OpenMic, &cpal_err) {
                CoreError::Audio(failure) => {
                    assert_eq!(failure.message, MSG_MIC_ACCESS_DENIED);
                    assert_eq!(failure.op, Some(AudioOp::OpenMic));
                    let code = if err.contains("(os error -2147024891)") {
                        Some(-2147024891)
                    } else {
                        None
                    };
                    assert_eq!(failure.os_error, code, "{err}");
                    assert_eq!(failure.audio_error_kind, Some(AudioErrorKind::BackendError));
                    let diag = CoreError::Audio(failure).diagnostic();
                    assert_eq!(diag.kind, crate::error::ErrorKind::AudioAccessDenied);
                    assert_eq!(diag.os_error, code);
                    assert_eq!(diag.audio_op, Some(AudioOp::OpenMic));
                    assert_eq!(diag.audio_error_kind, Some(AudioErrorKind::BackendError));
                }
                other => panic!("{other:?}"),
            }
        }
        let unavailable = cpal::Error::with_message(
            cpal::ErrorKind::DeviceNotAvailable,
            "The requested device is no longer available.",
        );
        match device_error(Speaker::Me, AudioOp::OpenMic, &unavailable) {
            CoreError::Audio(failure) => {
                assert_eq!(
                    failure.message,
                    "自分の音声を開けません: The requested device is no longer available."
                );
                assert_eq!(
                    failure.os_error, None,
                    "文末に番号が無いときは番号を残さない"
                );
                assert_eq!(
                    failure.audio_error_kind,
                    Some(AudioErrorKind::DeviceNotAvailable)
                );
            }
            other => panic!("{other:?}"),
        }
        let path_and_code = cpal::Error::with_message(
            cpal::ErrorKind::BackendError,
            r"C:\Users\taro\device (os error -2147024891)",
        );
        match device_error(Speaker::Them, AudioOp::OpenLoopback, &path_and_code) {
            CoreError::Audio(failure) => {
                assert!(
                    failure.message.starts_with("相手の音声を開けません: "),
                    "{}",
                    failure.message
                );
                assert_eq!(failure.os_error, Some(-2147024891));
                assert_eq!(failure.op, Some(AudioOp::OpenLoopback));
                assert_eq!(failure.audio_error_kind, Some(AudioErrorKind::BackendError));
                let diag = CoreError::Audio(failure).diagnostic();
                assert_eq!(diag.os_error, Some(-2147024891));
                assert_eq!(diag.audio_op, Some(AudioOp::OpenLoopback));
                assert_eq!(diag.audio_error_kind, Some(AudioErrorKind::BackendError));
                assert!(!format!("{diag:?}").contains("taro"));
            }
            other => panic!("{other:?}"),
        }
        // 文末でない番号は、パスと一緒に残さない
        assert_eq!(
            parse_os_error_suffix(r"C:\Users\taro (os error 5) - Access is denied"),
            None
        );
    }

    /// cpal が種類を分けたエラーは、種類を残す。文末の OS の番号があるときだけ番号も残す。
    /// 番号の無い種類と、文末でない番号は、種類だけを残す。
    // [LOG-053][LOG-054][LOG-060]
    #[test]
    fn classified_cpal_errors_keep_the_kind_and_a_trailing_os_error() {
        // AUDCLNT_E_DEVICE_IN_USE（0x8889000A）を、符号付きの番号で書いた文末。
        let busy = cpal::Error::with_message(
            cpal::ErrorKind::DeviceBusy,
            r"C:\Users\taro\mic is in use. (os error -2004287478)",
        );
        match device_error(Speaker::Me, AudioOp::OpenMic, &busy) {
            CoreError::Audio(failure) => {
                assert_eq!(failure.os_error, Some(-2004287478));
                assert_eq!(failure.audio_error_kind, Some(AudioErrorKind::DeviceBusy));
                assert_eq!(failure.op, Some(AudioOp::OpenMic));
                let diag = CoreError::Audio(failure).diagnostic();
                assert_eq!(diag.kind, crate::error::ErrorKind::Audio);
                assert_eq!(diag.os_error, Some(-2004287478));
                assert_eq!(diag.audio_error_kind, Some(AudioErrorKind::DeviceBusy));
                assert!(!format!("{diag:?}").contains("taro"));
                assert!(!format!("{diag:?}").contains("mic"));
            }
            other => panic!("{other:?}"),
        }

        let bare = cpal::Error::new(cpal::ErrorKind::HostUnavailable);
        assert!(bare.message().is_none());
        match audio_error(AudioOp::ListInputDevices, &bare) {
            CoreError::Audio(failure) => {
                assert_eq!(failure.os_error, None);
                assert_eq!(
                    failure.audio_error_kind,
                    Some(AudioErrorKind::HostUnavailable)
                );
            }
            other => panic!("{other:?}"),
        }

        let buried = cpal::Error::with_message(
            cpal::ErrorKind::UnsupportedConfig,
            r"C:\Users\taro (os error 5) - not at end",
        );
        match device_error(Speaker::Them, AudioOp::OpenLoopback, &buried) {
            CoreError::Audio(failure) => {
                assert_eq!(failure.os_error, None);
                assert_eq!(
                    failure.audio_error_kind,
                    Some(AudioErrorKind::UnsupportedConfig)
                );
                let diag = CoreError::Audio(failure).diagnostic();
                assert!(!format!("{diag:?}").contains("taro"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// 作り直しの理由に畳む前に、cpal の種類と文末の OS の番号を残す。
    /// 文末が番号でないときと、`Error::new` のときは種類だけを残す。
    // [LOG-052][LOG-054][LOG-060]
    #[test]
    fn a_classified_stream_error_keeps_its_kind_and_a_trailing_os_error() {
        let busy = cpal::Error::with_message(
            cpal::ErrorKind::DeviceBusy,
            r"C:\Users\taro\mic is in use. (os error -2004287478)",
        );
        let fault = stream_fault(&busy).expect("DeviceBusy は作り直す");
        assert_eq!(fault.reason, supervisor::RebuildReason::StreamError);
        assert_eq!(fault.audio_error_kind, Some(AudioErrorKind::DeviceBusy));
        assert_eq!(fault.os_error, Some(-2004287478));
        assert!(!format!("{fault:?}").contains("taro"));

        let bare = cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable);
        let fault = stream_fault(&bare).expect("装置が無いときは作り直す");
        assert_eq!(fault.reason, supervisor::RebuildReason::DeviceUnavailable);
        assert_eq!(
            fault.audio_error_kind,
            Some(AudioErrorKind::DeviceNotAvailable)
        );
        assert_eq!(fault.os_error, None);

        let buried = cpal::Error::with_message(
            cpal::ErrorKind::UnsupportedConfig,
            r"C:\Users\taro (os error 5) - not at end",
        );
        let fault = stream_fault(&buried).expect("形式が合わないときは作り直す");
        assert_eq!(fault.reason, supervisor::RebuildReason::StreamError);
        assert_eq!(
            fault.audio_error_kind,
            Some(AudioErrorKind::UnsupportedConfig)
        );
        assert_eq!(fault.os_error, None);
        assert!(!format!("{fault:?}").contains("taro"));

        assert!(stream_fault(&cpal::Error::new(cpal::ErrorKind::Xrun)).is_none());
    }

    /// 既定の装置は、端点を指定した装置に置き換えてから開く。仮想の既定装置をそのまま開かない。
    // [REC-035]
    #[test]
    fn default_devices_are_replaced_with_their_endpoints_before_opening() {
        // Windows では改行が CRLF で取り出されることがあるので、そろえてから探す
        let source = include_str!("capture.rs").replace("\r\n", "\n");
        let body = |start: &str| {
            let from = source.find(start).expect(start);
            let end = source[from..].find("\n}\n").expect("関数の終わり");
            &source[from..from + end]
        };
        for (function, device) in [
            ("fn default_input(", ".default_input_device()"),
            ("fn default_output(", ".default_output_device()"),
        ] {
            let body = body(function);
            assert!(body.contains(device), "{function}");
            assert!(
                body.contains("concrete_default(host, device, "),
                "{function}"
            );
        }
        assert!(body("fn concrete_default(").contains(".device_by_id(&id)"));

        let backend = body("impl CaptureBackend for CpalBackend {");
        let opening = &backend[..backend.find("fn default_endpoint(").unwrap()];
        for forbidden in ["default_input_device", "default_output_device"] {
            assert!(
                !opening.contains(forbidden),
                "{forbidden} をそのまま開いている"
            );
        }
    }

    /// 作り直した装置のレートが違っても、録音を始めたときのレートへ戻してから渡す。
    #[test]
    fn rebuilt_audio_is_resampled_to_the_rate_at_start() {
        let mut resampler = Resampler::new(48_000, 48_000);
        assert_eq!(resampler.process(&[0.25, -0.25]), vec![0.25, -0.25]);
        let mut resampler = Resampler::new(48_000, 16_000);
        let input = vec![0.2; 48_000];
        let output = resampler.process(&input);
        assert!(
            (15_000..16_500).contains(&output.len()),
            "48kHz の 1 秒は、16kHz へ戻すと約 16000 サンプル（{}）",
            output.len()
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::supervisor::is_com_changed_mode;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
    };

    /// 新しいスレッドを先に MTA にすると、あとの STA 初期化は `RPC_E_CHANGED_MODE` になる。
    /// cpal はその戻り値では `CoUninitialize` しない。
    #[test]
    fn mta_thread_rejects_a_later_sta_initialization() {
        std::thread::spawn(|| {
            let mta = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
            assert_eq!(mta, 0, "MTA の初期化: {mta}");
            let sta = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
            assert!(is_com_changed_mode(sta), "STA の初期化: {sta}");
            unsafe { CoUninitialize() };
        })
        .join()
        .unwrap();
    }
}
