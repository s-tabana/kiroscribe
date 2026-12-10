//! Windows のセッション終了通知（`WM_QUERYENDSESSION`・`WM_ENDSESSION`）を観測する。
//!
//! ウィンドウプロシージャへの割り込みは `ComCtl32` の `SetWindowSubclass` を使い、
//! 既定の応答（`DefSubclassProc`）は変えず、記録だけを行う。

use crate::debug_log::{SessionEndFlags, SessionEndPhase};

/// Win32 の `WM_QUERYENDSESSION`（0x0011）。
pub const WM_QUERYENDSESSION_MSG: u32 = 0x0011;
/// Win32 の `WM_ENDSESSION`（0x0016）。
pub const WM_ENDSESSION_MSG: u32 = 0x0016;

/// `WM_QUERYENDSESSION`・`WM_ENDSESSION` を、ログ用の段階と終了区分へ変換する。
/// 対象外のメッセージでは `None` を返す。
pub fn classify_session_end_message(
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> Option<(SessionEndPhase, SessionEndFlags)> {
    let phase = match msg {
        WM_QUERYENDSESSION_MSG => SessionEndPhase::Query,
        WM_ENDSESSION_MSG => {
            if wparam != 0 {
                SessionEndPhase::Ending
            } else {
                SessionEndPhase::Cancelled
            }
        }
        _ => return None,
    };
    Some((phase, SessionEndFlags::from_lparam(lparam)))
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Shell::{
        DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_NCDESTROY;

    /// サブクラスを識別する固定 ID（"KSSE"）。
    const SUBCLASS_ID: usize = 0x4B53_5345;

    struct Callback(Box<dyn Fn(SessionEndPhase, SessionEndFlags) + Send + Sync>);

    /// 指定したトップレベルウィンドウ（`hwnd`）にサブクラスを登録し、
    /// `WM_QUERYENDSESSION` と `WM_ENDSESSION` を受けたときに `on_event` を呼ぶ。
    ///
    /// ウィンドウを作ったスレッド（メインスレッド）から呼ぶこと。
    /// ウィンドウが破棄されるとき（`WM_NCDESTROY`）に自動で解除してコールバックを解放する。
    pub fn install_session_end_subclass<F>(hwnd: isize, on_event: F) -> bool
    where
        F: Fn(SessionEndPhase, SessionEndFlags) + Send + Sync + 'static,
    {
        if hwnd == 0 {
            return false;
        }
        let hwnd_ptr = hwnd as HWND;
        let mut prev_data: usize = 0;
        // SAFETY: 既存の登録がある場合だけ `prev_data` に古いコールバックのポインタを受け取る。
        let had_prev = unsafe {
            GetWindowSubclass(hwnd_ptr, Some(session_end_proc), SUBCLASS_ID, &mut prev_data)
        } != 0;

        let boxed = Box::new(Callback(Box::new(on_event)));
        let raw = Box::into_raw(boxed);

        // SAFETY: `hwnd_ptr` はメインウィンドウのハンドルで、`raw` は `WM_NCDESTROY` または再登録時に 1 回だけ解放する。
        let ok = unsafe {
            SetWindowSubclass(hwnd_ptr, Some(session_end_proc), SUBCLASS_ID, raw as usize)
        } != 0;
        if !ok {
            // 登録に失敗したときは、確保したコールバックをすぐ解放する
            // SAFETY: `raw` は直前に `Box::into_raw` で作り、OS へ渡せていない。
            unsafe {
                drop(Box::from_raw(raw));
            }
            return false;
        }
        if had_prev && prev_data != 0 {
            // 同じ ID で再登録して差し替えたときは、古いコールバックを解放する
            // SAFETY: `prev_data` は以前の `install_session_end_subclass` が `Box::into_raw` で登録した値。
            unsafe {
                drop(Box::from_raw(prev_data as *mut Callback));
            }
        }
        true
    }

    unsafe extern "system" fn session_end_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        dw_ref_data: usize,
    ) -> LRESULT {
        if let Some((phase, flags)) = classify_session_end_message(msg, wparam, lparam) {
            if dw_ref_data != 0 {
                // FFI 境界をまたぐパニックを防ぐため、コールバック呼び出しを `catch_unwind` で囲む
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // SAFETY: `dw_ref_data` は `WM_NCDESTROY` で解放されるまで有効な `Callback`。
                    let callback = unsafe { &*(dw_ref_data as *const Callback) };
                    (callback.0)(phase, flags);
                }));
            }
        } else if msg == WM_NCDESTROY {
            // SAFETY: ウィンドウ破棄の最終メッセージで、自身のサブクラスを外してから `Callback` を解放する。
            unsafe {
                RemoveWindowSubclass(hwnd, Some(session_end_proc), uid_subclass);
                if dw_ref_data != 0 {
                    drop(Box::from_raw(dw_ref_data as *mut Callback));
                }
            }
        }
        // SAFETY: 元のウィンドウプロシージャ（tao）の動作を変えずに処理を委譲する。
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(windows)]
pub use win::install_session_end_subclass;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug_log::SessionEndKind;

    // [LOG-013]
    #[test]
    fn session_end_messages_classify_phase_and_flags() {
        assert_eq!(classify_session_end_message(0x0010, 0, 0), None);

        let (phase, flags) = classify_session_end_message(WM_QUERYENDSESSION_MSG, 0, 0).unwrap();
        assert_eq!(phase, SessionEndPhase::Query);
        assert_eq!(flags.kind, SessionEndKind::Shutdown);
        assert!(!flags.logoff && !flags.close_app && !flags.critical);

        let (phase, flags) =
            classify_session_end_message(WM_ENDSESSION_MSG, 1, 0x8000_0000_u32 as isize).unwrap();
        assert_eq!(phase, SessionEndPhase::Ending);
        assert_eq!(flags.kind, SessionEndKind::Logoff);
        assert!(flags.logoff);

        let (phase, flags) =
            classify_session_end_message(WM_ENDSESSION_MSG, 0, 0x0000_0001_u32 as isize).unwrap();
        assert_eq!(phase, SessionEndPhase::Cancelled);
        assert_eq!(flags.kind, SessionEndKind::CloseApp);
        assert!(flags.close_app);

        let (phase, flags) =
            classify_session_end_message(WM_ENDSESSION_MSG, 1, 0x4000_0001_u32 as isize).unwrap();
        assert_eq!(phase, SessionEndPhase::Ending);
        assert_eq!(flags.kind, SessionEndKind::CloseApp);
        assert!(flags.close_app && flags.critical);

        let (phase, flags) =
            classify_session_end_message(WM_ENDSESSION_MSG, 1, 0x4000_0000_u32 as isize).unwrap();
        assert_eq!(phase, SessionEndPhase::Ending);
        assert_eq!(flags.kind, SessionEndKind::Critical);
        assert!(flags.critical);
    }
}
