//! 入力デバイスの録音セッション。
//!
//! Core Audio の `IAudioSessionManager2` で、有効な入力デバイスのセッションを読む。
//! 判定とログに残すのは、プロセスの実行ファイルの名前と状態だけ。
//! 表示名、デバイスの ID、フルパスは読んでも捨てる。
//!
//! 呼び出しごとに COM を初期化し、戻るときに戻す。
//! デバイス、列挙、セッションの参照は、成功しても失敗しても解放する。

use std::collections::HashMap;

use windows_sys::core::GUID;
use windows_sys::Win32::Media::Audio::{eCapture, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::meetings::windows_observer::process_image_path;
use crate::mic_store::{capture_report, capture_unavailable, CaptureReport, CaptureSample};

/// 有効な入力デバイスを読む上限。
const DEVICE_LIMIT: u32 = 16;
/// 読むセッションの上限。超えた分は `truncated` にする。
const SESSION_LIMIT: usize = 64;

const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xA95664D2_9614_4F35_A746_DE8DB63617E6);
const IID_I_AUDIO_SESSION_MANAGER_2: GUID = GUID::from_u128(0x77AA99A0_1BD6_484F_8BC7_2C654C9A9B6F);
const IID_I_AUDIO_SESSION_CONTROL_2: GUID = GUID::from_u128(0xBFB7FF88_7239_4FC9_8FA2_07C950BE9C6D);

/// 別のスレッドモデルで既に初期化されている。
const RPC_E_CHANGED_MODE: i32 = 0x80010106u32 as i32;

struct SampleBatch {
    samples: Vec<CaptureSample>,
    /// 件数の上限で打ち切った。
    truncated: bool,
    /// デバイスかセッションの読み取りに失敗した、または件数の上限で打ち切った。
    /// 読み切れていない一覧は、会議の終了の判定に使わない。
    incomplete: bool,
}

/// 入力デバイスの録音セッションを、判定に使う形とログの形で読む。失敗してもパニックしない。
pub fn read_signal_and_report() -> (crate::meetings::CaptureSignal, CaptureReport) {
    match read_samples() {
        Ok(batch) => signal_and_report(&batch),
        Err(error) => (
            crate::meetings::CaptureSignal::failed(),
            capture_unavailable(error),
        ),
    }
}

/// 読んだ一覧から、判定の信号とログの報告を作る。
fn signal_and_report(batch: &SampleBatch) -> (crate::meetings::CaptureSignal, CaptureReport) {
    (
        crate::meetings::CaptureSignal::from_samples(&batch.samples, batch.incomplete),
        capture_report(&batch.samples, batch.truncated, batch.incomplete),
    )
}

/// 入力デバイスの録音セッションを、ログの形で読む。失敗してもパニックしない。
pub fn read() -> CaptureReport {
    read_signal_and_report().1
}

struct ComApartment(bool);

impl ComApartment {
    fn enter() -> Result<Self, &'static str> {
        // S_OK は 0、S_FALSE は 1。どちらも CoUninitialize で戻す。
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
        if hr == 0 || hr == 1 {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err("com")
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct Com(*mut std::ffi::c_void);

impl Com {
    fn new(ptr: *mut std::ffi::c_void) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    /// `index` は、IUnknown を 0 とした仮想関数の番号。
    unsafe fn vfunc<T: Copy>(&self, index: usize) -> T {
        let table = *(self.0 as *const *const T);
        *table.add(index)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0.is_null() {
            return;
        }
        unsafe {
            let release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 = self.vfunc(2);
            release(self.0);
            self.0 = std::ptr::null_mut();
        }
    }
}

fn read_samples() -> Result<SampleBatch, &'static str> {
    let _apartment = ComApartment::enter()?;
    let enumerator = create_enumerator()?;
    let devices = enum_endpoints(&enumerator)?;
    let device_count = collection_count(&devices)?;
    let mut samples = Vec::new();
    let mut truncated = device_count > DEVICE_LIMIT;
    let mut incomplete = truncated;
    let mut names = HashMap::new();
    let limit = device_count.min(DEVICE_LIMIT);
    for index in 0..limit {
        if samples.len() >= SESSION_LIMIT {
            truncated = true;
            incomplete = true;
            break;
        }
        let Some(device) = collection_item(&devices, index) else {
            incomplete = true;
            continue;
        };
        let Some(manager) = activate_manager(&device) else {
            incomplete = true;
            continue;
        };
        let Some(sessions) = session_enumerator(&manager) else {
            incomplete = true;
            continue;
        };
        let Ok(count) = session_count(&sessions) else {
            incomplete = true;
            continue;
        };
        for session_index in 0..count {
            if samples.len() >= SESSION_LIMIT {
                truncated = true;
                incomplete = true;
                break;
            }
            match read_session(&sessions, session_index, &mut names) {
                Some(sample) => {
                    // プロセスが取れないセッションは、誰の録音か分からない。
                    if sample.pid.is_none() {
                        incomplete = true;
                    }
                    samples.push(sample);
                }
                None => incomplete = true,
            }
        }
    }
    Ok(SampleBatch {
        samples,
        truncated,
        incomplete,
    })
}

fn create_enumerator() -> Result<Com, &'static str> {
    let mut ptr = std::ptr::null_mut();
    let hr = unsafe {
        CoCreateInstance(
            &MMDeviceEnumerator,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut ptr,
        )
    };
    if hr < 0 {
        drop(Com::new(ptr));
        return Err("com");
    }
    Com::new(ptr).ok_or("com")
}

fn enum_endpoints(enumerator: &Com) -> Result<Com, &'static str> {
    // IMMDeviceEnumerator::EnumAudioEndpoints は 3 番。
    type EnumEndpoints = unsafe extern "system" fn(
        *mut std::ffi::c_void,
        i32,
        u32,
        *mut *mut std::ffi::c_void,
    ) -> i32;
    let enumerate: EnumEndpoints = unsafe { enumerator.vfunc(3) };
    let mut devices = std::ptr::null_mut();
    let hr = unsafe { enumerate(enumerator.0, eCapture, DEVICE_STATE_ACTIVE, &mut devices) };
    if hr < 0 {
        drop(Com::new(devices));
        return Err("endpoints");
    }
    Com::new(devices).ok_or("endpoints")
}

fn collection_count(devices: &Com) -> Result<u32, &'static str> {
    // IMMDeviceCollection::GetCount は 3 番。
    type GetCount = unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32;
    let get_count: GetCount = unsafe { devices.vfunc(3) };
    let mut count = 0u32;
    let hr = unsafe { get_count(devices.0, &mut count) };
    if hr < 0 {
        Err("endpoints")
    } else {
        Ok(count)
    }
}

fn collection_item(devices: &Com, index: u32) -> Option<Com> {
    // IMMDeviceCollection::Item は 4 番。
    type Item =
        unsafe extern "system" fn(*mut std::ffi::c_void, u32, *mut *mut std::ffi::c_void) -> i32;
    let item: Item = unsafe { devices.vfunc(4) };
    let mut device = std::ptr::null_mut();
    let hr = unsafe { item(devices.0, index, &mut device) };
    if hr < 0 {
        None
    } else {
        Com::new(device)
    }
}

fn activate_manager(device: &Com) -> Option<Com> {
    // IMMDevice::Activate は 3 番。
    type Activate = unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const GUID,
        u32,
        *mut std::ffi::c_void,
        *mut *mut std::ffi::c_void,
    ) -> i32;
    let activate: Activate = unsafe { device.vfunc(3) };
    let mut manager = std::ptr::null_mut();
    let hr = unsafe {
        activate(
            device.0,
            &IID_I_AUDIO_SESSION_MANAGER_2,
            CLSCTX_ALL,
            std::ptr::null_mut(),
            &mut manager,
        )
    };
    if hr < 0 {
        None
    } else {
        Com::new(manager)
    }
}

fn session_enumerator(manager: &Com) -> Option<Com> {
    // IAudioSessionManager2::GetSessionEnumerator は 5 番（IUnknown の 3 と IAudioSessionManager の 2 の次）。
    type GetEnumerator =
        unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut std::ffi::c_void) -> i32;
    let get: GetEnumerator = unsafe { manager.vfunc(5) };
    let mut enumerator = std::ptr::null_mut();
    let hr = unsafe { get(manager.0, &mut enumerator) };
    if hr < 0 {
        None
    } else {
        Com::new(enumerator)
    }
}

fn session_count(enumerator: &Com) -> Result<i32, ()> {
    // IAudioSessionEnumerator::GetCount は 3 番。
    type GetCount = unsafe extern "system" fn(*mut std::ffi::c_void, *mut i32) -> i32;
    let get_count: GetCount = unsafe { enumerator.vfunc(3) };
    let mut count = 0i32;
    let hr = unsafe { get_count(enumerator.0, &mut count) };
    if hr < 0 || count < 0 {
        Err(())
    } else {
        Ok(count)
    }
}

fn read_session(
    enumerator: &Com,
    index: i32,
    names: &mut HashMap<u32, String>,
) -> Option<CaptureSample> {
    // IAudioSessionEnumerator::GetSession は 4 番。戻りは IAudioSessionControl。
    type GetSession =
        unsafe extern "system" fn(*mut std::ffi::c_void, i32, *mut *mut std::ffi::c_void) -> i32;
    let get_session: GetSession = unsafe { enumerator.vfunc(4) };
    let mut session = std::ptr::null_mut();
    let hr = unsafe { get_session(enumerator.0, index, &mut session) };
    let session = if hr < 0 { None } else { Com::new(session) }?;
    let state = session_state(&session)?;
    let control = query_control2(&session);
    let (process, pid) = match control.as_ref().and_then(process_id) {
        Some(0) => (String::new(), Some(0)),
        Some(pid) => (process_image_path(pid, names), Some(pid)),
        None => (String::new(), None),
    };
    Some(CaptureSample {
        process,
        pid,
        state,
    })
}

fn session_state(session: &Com) -> Option<i32> {
    // IAudioSessionControl::GetState は 3 番。
    type GetState = unsafe extern "system" fn(*mut std::ffi::c_void, *mut i32) -> i32;
    let get_state: GetState = unsafe { session.vfunc(3) };
    let mut state = 0i32;
    let hr = unsafe { get_state(session.0, &mut state) };
    if hr < 0 {
        None
    } else {
        Some(state)
    }
}

fn query_control2(session: &Com) -> Option<Com> {
    type QueryInterface = unsafe extern "system" fn(
        *mut std::ffi::c_void,
        *const GUID,
        *mut *mut std::ffi::c_void,
    ) -> i32;
    let query: QueryInterface = unsafe { session.vfunc(0) };
    let mut control = std::ptr::null_mut();
    let hr = unsafe { query(session.0, &IID_I_AUDIO_SESSION_CONTROL_2, &mut control) };
    if hr < 0 {
        None
    } else {
        Com::new(control)
    }
}

fn process_id(control: &Com) -> Option<u32> {
    // IAudioSessionControl2::GetProcessId は 14 番。
    type GetProcessId = unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32;
    let get_pid: GetProcessId = unsafe { control.vfunc(14) };
    let mut pid = 0u32;
    let hr = unsafe { get_pid(control.0, &mut pid) };
    if hr < 0 {
        None
    } else {
        Some(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Media::Audio::{
        AudioSessionStateActive, AudioSessionStateExpired, AudioSessionStateInactive,
    };

    use crate::mic_store::{session_state_name, CaptureSample};

    // [LOG-038]
    #[test]
    fn read_limits_have_their_product_values() {
        assert_eq!((DEVICE_LIMIT, SESSION_LIMIT), (16, 64));
    }

    /// デバイスかセッションの読み取りに失敗した一覧は、件数の上限で打ち切った一覧とは別である。
    /// 信号は読み切れていない。ログは incomplete が真、truncated が偽である。
    // [MTG-064][LOG-037][LOG-039]
    #[test]
    fn an_incomplete_read_is_not_marked_truncated() {
        let batch = SampleBatch {
            samples: vec![CaptureSample {
                process: "discord.exe".to_string(),
                pid: Some(1),
                state: 1,
            }],
            truncated: false,
            incomplete: true,
        };
        let (signal, report) = signal_and_report(&batch);
        assert!(!signal.complete, "読み残しでは complete が偽");
        assert!(report.incomplete, "読み残しでは incomplete が真");
        assert!(!report.truncated, "読み残しだけでは truncated が偽");
    }

    /// 状態の番号は、Windows SDK の `AudioSessionState` と一致する。
    #[test]
    fn session_state_codes_match_the_api() {
        assert_eq!(AudioSessionStateInactive, 0);
        assert_eq!(AudioSessionStateActive, 1);
        assert_eq!(AudioSessionStateExpired, 2);
        assert_eq!(session_state_name(AudioSessionStateActive), "active");
    }

    /// 列挙は、デバイスが無くても失敗しても、名前に区切りを残さない。
    #[test]
    fn reading_capture_sessions_does_not_panic() {
        let report = read();
        if report.opened {
            assert!(report.error.is_none());
            assert!(report.sessions.len() <= 8);
            for session in &report.sessions {
                assert!(
                    !session.name.contains('\\') && !session.name.contains('/'),
                    "{}",
                    session.name
                );
                assert!(matches!(
                    session.state.as_str(),
                    "active" | "inactive" | "expired" | "other"
                ));
            }
        } else {
            assert!(
                matches!(report.error, Some("com" | "endpoints")),
                "{:?}",
                report.error
            );
        }
    }
}
