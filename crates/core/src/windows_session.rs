//! Windows のセッション終了通知（`WM_QUERYENDSESSION`・`WM_ENDSESSION`）を観測する。
//!
//! ウィンドウプロシージャへの割り込みは `ComCtl32` の `SetWindowSubclass` を使い、
//! 既定の応答（`DefSubclassProc`）は変えず、記録だけを行う。
//! メインウィンドウに加えて、イベントループ用の隠しトップレベルウィンドウ
//! （`tao` の `Tao Thread Event Target`）も監視対象とし、複数ウィンドウへの配送順序に
//! かかわらず終了通知を 1 件ずつ記録する。

use crate::debug_log::{SessionEndFlags, SessionEndPhase};

/// Win32 の `WM_QUERYENDSESSION`（0x0011）。
pub const WM_QUERYENDSESSION_MSG: u32 = 0x0011;
/// Win32 の `WM_ENDSESSION`（0x0016）。
pub const WM_ENDSESSION_MSG: u32 = 0x0016;
/// `tao` のイベントループが作成する隠しトップレベルウィンドウのクラス名。
pub const TAO_EVENT_TARGET_CLASS: &str = "Tao Thread Event Target";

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

/// 複数のトップレベルウィンドウへ順に届く同一のセッション終了通知を 1 件にまとめる。
///
/// 直前に記録した `(phase, flags)` と同じ通知が、まだその通知を受けていない別のウィンドウへ
/// 届いたときは重複とみなして抑止する。
/// 段階・フラグが変わったとき、または同じウィンドウへ再度届いたときは新しい通知として通す。
#[derive(Debug, Default)]
pub struct SessionEndDeduplicator {
    last: Option<(SessionEndPhase, SessionEndFlags)>,
    seen_hwnds: Vec<isize>,
}

impl SessionEndDeduplicator {
    pub fn new() -> Self {
        Self::default()
    }

    /// この通知を記録すべきなら `true`、同一通知の別ウィンドウへの重複なら `false` を返す。
    pub fn should_record(
        &mut self,
        hwnd: isize,
        phase: SessionEndPhase,
        flags: SessionEndFlags,
    ) -> bool {
        let event = (phase, flags);
        if self.last == Some(event) && !self.seen_hwnds.contains(&hwnd) {
            self.seen_hwnds.push(hwnd);
            return false;
        }
        self.last = Some(event);
        self.seen_hwnds.clear();
        self.seen_hwnds.push(hwnd);
        true
    }
}

/// 監視対象とするウィンドウハンドルの一覧から、無効値（0）と重複を除いて順序を保って返す。
pub fn normalize_target_hwnds(hwnds: impl IntoIterator<Item = isize>) -> Vec<isize> {
    let mut unique = Vec::new();
    for hwnd in hwnds {
        if hwnd != 0 && !unique.contains(&hwnd) {
            unique.push(hwnd);
        }
    }
    unique
}

#[cfg(windows)]
mod win {
    use std::ptr;
    use std::sync::{Arc, Mutex};

    use super::*;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Shell::{
        DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetClassNameW, GetWindowLongPtrW, GetWindowThreadProcessId,
        GWLP_HINSTANCE, WM_NCDESTROY,
    };

    /// サブクラスを識別する固定 ID（"KSSE"）。
    const SUBCLASS_ID: usize = 0x4B53_5345;
    /// Win32 のウィンドウクラス名上限（256 文字 + NUL 終端）。
    const MAX_CLASS_NAME_BUF: usize = 257;

    struct SharedWatcher {
        dedup: Mutex<SessionEndDeduplicator>,
        on_event: Box<dyn Fn(SessionEndPhase, SessionEndFlags) + Send + Sync>,
    }

    struct SubclassEntry(Arc<SharedWatcher>);

    struct ClassMatchQuery {
        target_utf16: Vec<u16>,
        matches: Vec<isize>,
    }

    struct ModuleMatchQuery {
        module_handle: isize,
        matches: Vec<isize>,
    }

    unsafe extern "system" fn collect_matching_class_hwnd(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if lparam == 0 {
                return;
            }
            // SAFETY: `lparam` は `find_thread_windows_by_class` のスタック上にある有効な `ClassMatchQuery`。
            let query = unsafe { &mut *(lparam as *mut ClassMatchQuery) };
            let mut buf = [0u16; MAX_CLASS_NAME_BUF];
            // SAFETY: `buf` は有効な書き込み先バッファ。
            let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
            if len > 0 && (len as usize) < buf.len() && buf[..len as usize] == query.target_utf16 {
                query.matches.push(hwnd as isize);
            }
        }));
        1
    }

    unsafe extern "system" fn collect_current_module_hwnd(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if lparam == 0 {
                return;
            }
            // SAFETY: `lparam` は `find_thread_windows_for_current_module` のスタック上にある有効な `ModuleMatchQuery`。
            let query = unsafe { &mut *(lparam as *mut ModuleMatchQuery) };
            // SAFETY: `EnumThreadWindows` から渡された有効なトップレベルウィンドウハンドル。
            let hinstance = unsafe { GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) };
            if hinstance != 0 && hinstance == query.module_handle {
                query.matches.push(hwnd as isize);
            }
        }));
        1
    }

    /// 現在のスレッドに属する非子ウィンドウ（トップレベルウィンドウ）のうち、
    /// 指定したクラス名に一致するハンドルを返す。
    pub fn find_thread_windows_by_class(class_name: &str) -> Vec<isize> {
        if class_name.is_empty() {
            return Vec::new();
        }
        let mut query = ClassMatchQuery {
            target_utf16: class_name.encode_utf16().collect(),
            matches: Vec::new(),
        };
        // SAFETY: 現在のスレッドの非子ウィンドウを同期的に列挙し、`query` は呼び出し完了まで生存する。
        unsafe {
            EnumThreadWindows(
                GetCurrentThreadId(),
                Some(collect_matching_class_hwnd),
                &mut query as *mut ClassMatchQuery as LPARAM,
            );
        }
        normalize_target_hwnds(query.matches)
    }

    /// 現在のスレッドに属する非子ウィンドウのうち、現在の実行モジュールが作成したハンドルを返す。
    /// イベントループ用ウィンドウのクラス名が変わった場合のフォールバックとして使う。
    fn find_thread_windows_for_current_module() -> Vec<isize> {
        // SAFETY: `NULL` を渡して現在の実行モジュールのハンドルを取得する。
        let module_handle = unsafe { GetModuleHandleW(ptr::null()) } as isize;
        if module_handle == 0 {
            return Vec::new();
        }
        let mut query = ModuleMatchQuery {
            module_handle,
            matches: Vec::new(),
        };
        // SAFETY: 現在のスレッドの非子ウィンドウを同期的に列挙し、`query` は呼び出し完了まで生存する。
        unsafe {
            EnumThreadWindows(
                GetCurrentThreadId(),
                Some(collect_current_module_hwnd),
                &mut query as *mut ModuleMatchQuery as LPARAM,
            );
        }
        normalize_target_hwnds(query.matches)
    }

    /// 監視対象とするトップレベルウィンドウのハンドル一覧を集める。
    /// 指定クラス名のイベントループ用ウィンドウが見つかればそれと `main_hwnd` を対象とし、
    /// 見つからない場合は現在の実行モジュールが作成したスレッド上のトップレベルウィンドウへ広げる。
    pub(super) fn collect_session_end_targets(
        main_hwnd: Option<isize>,
        event_target_class: &str,
    ) -> Vec<isize> {
        let mut targets = find_thread_windows_by_class(event_target_class);
        if targets.is_empty() {
            targets = find_thread_windows_for_current_module();
        }
        if let Some(hwnd) = main_hwnd {
            targets.push(hwnd);
        }
        normalize_target_hwnds(targets)
    }

    /// 指定した複数のトップレベルウィンドウ（`hwnds`）にサブクラスを登録し、
    /// `WM_QUERYENDSESSION` と `WM_ENDSESSION` を受けたときに重複を除いて `on_event` を呼ぶ。
    ///
    /// 各ウィンドウを作ったスレッド（メインスレッド）から呼ぶこと。
    /// 別スレッドのウィンドウや無効なハンドルは登録せずにスキップする。
    /// 登録に成功したウィンドウの件数を返す。
    pub fn install_session_end_subclasses<F>(hwnds: &[isize], on_event: F) -> usize
    where
        F: Fn(SessionEndPhase, SessionEndFlags) + Send + Sync + 'static,
    {
        let targets = normalize_target_hwnds(hwnds.iter().copied());
        if targets.is_empty() {
            return 0;
        }
        // SAFETY: 現在スレッドの ID を取得する。
        let current_tid = unsafe { GetCurrentThreadId() };
        let watcher = Arc::new(SharedWatcher {
            dedup: Mutex::new(SessionEndDeduplicator::new()),
            on_event: Box::new(on_event),
        });
        let mut installed = 0;

        for hwnd in targets {
            let hwnd_ptr = hwnd as HWND;
            // SAFETY: サブクラス登録はウィンドウを作成した同一スレッドからのみ許可される。
            let owner_tid = unsafe { GetWindowThreadProcessId(hwnd_ptr, ptr::null_mut()) };
            if owner_tid == 0 || owner_tid != current_tid {
                continue;
            }

            let mut prev_data: usize = 0;
            // SAFETY: 既存の登録がある場合だけ `prev_data` に古いエントリのポインタを受け取る。
            let had_prev = unsafe {
                GetWindowSubclass(hwnd_ptr, Some(session_end_proc), SUBCLASS_ID, &mut prev_data)
            } != 0;

            let raw = Box::into_raw(Box::new(SubclassEntry(Arc::clone(&watcher))));
            // SAFETY: `hwnd_ptr` は現在スレッドのウィンドウハンドルで、`raw` は `WM_NCDESTROY` または再登録時に 1 回だけ解放する。
            let ok = unsafe {
                SetWindowSubclass(hwnd_ptr, Some(session_end_proc), SUBCLASS_ID, raw as usize)
            } != 0;
            if !ok {
                // 登録に失敗したときは、確保したエントリをすぐ解放する
                // SAFETY: `raw` は直前に `Box::into_raw` で作り、OS へ渡せていない。
                unsafe {
                    drop(Box::from_raw(raw));
                }
                continue;
            }
            if had_prev && prev_data != 0 {
                // 同じ ID で再登録して差し替えたときは、古いエントリを解放する
                // SAFETY: `prev_data` は以前の登録で `Box::into_raw` により作成した `SubclassEntry`。
                unsafe {
                    drop(Box::from_raw(prev_data as *mut SubclassEntry));
                }
            }
            installed += 1;
        }
        installed
    }

    /// 指定したトップレベルウィンドウ（`hwnd`）にサブクラスを登録し、
    /// `WM_QUERYENDSESSION` と `WM_ENDSESSION` を受けたときに `on_event` を呼ぶ。
    ///
    /// ウィンドウを作ったスレッド（メインスレッド）から呼ぶこと。
    /// ウィンドウが破棄されるとき（`WM_NCDESTROY`）に自動で解除してコールバックを解放する。
    pub fn install_session_end_subclass<F>(hwnd: isize, on_event: F) -> bool
    where
        F: Fn(SessionEndPhase, SessionEndFlags) + Send + Sync + 'static,
    {
        install_session_end_subclasses(&[hwnd], on_event) == 1
    }

    /// メインスレッド上の `tao` イベントループ用隠しウィンドウおよびメインウィンドウに
    /// セッション終了通知の監視サブクラスをまとめて登録する。
    /// 登録に成功したウィンドウの件数を返す。
    pub fn install_session_end_watchers_for_thread<F>(main_hwnd: Option<isize>, on_event: F) -> usize
    where
        F: Fn(SessionEndPhase, SessionEndFlags) + Send + Sync + 'static,
    {
        let targets = collect_session_end_targets(main_hwnd, TAO_EVENT_TARGET_CLASS);
        install_session_end_subclasses(&targets, on_event)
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
                    // SAFETY: `dw_ref_data` は `WM_NCDESTROY` で解放されるまで有効な `SubclassEntry`。
                    let entry = unsafe { &*(dw_ref_data as *const SubclassEntry) };
                    let should_emit = {
                        let mut dedup = entry
                            .0
                            .dedup
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        dedup.should_record(hwnd as isize, phase, flags)
                    };
                    if should_emit {
                        (entry.0.on_event)(phase, flags);
                    }
                }));
            }
        } else if msg == WM_NCDESTROY {
            // SAFETY: ウィンドウ破棄の最終メッセージで、自身のサブクラスを外してから `SubclassEntry` を解放する。
            unsafe {
                RemoveWindowSubclass(hwnd, Some(session_end_proc), uid_subclass);
                if dw_ref_data != 0 {
                    drop(Box::from_raw(dw_ref_data as *mut SubclassEntry));
                }
            }
        }
        // SAFETY: 元のウィンドウプロシージャ（tao）の動作を変えずに処理を委譲する。
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(windows)]
pub use win::{
    find_thread_windows_by_class, install_session_end_subclass, install_session_end_subclasses,
    install_session_end_watchers_for_thread,
};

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

    // [LOG-013]
    #[test]
    fn session_end_deduplicator_handles_both_orders_cancel_and_retry() {
        let shutdown = SessionEndFlags::from_lparam(0);
        let critical = SessionEndFlags::from_lparam(0x4000_0000_u32 as isize);
        let tao_hwnd = 100;
        let main_hwnd = 200;

        // 1. 隠しウィンドウ先行で WM_ENDSESSION が届き、メインウィンドウへ届く前に終了する順
        let mut dedup = SessionEndDeduplicator::new();
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Query, shutdown));
        assert!(!dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Ending, shutdown));

        // 2. メインウィンドウ先行で WM_ENDSESSION が届き、次に隠しウィンドウへ届く順
        let mut dedup = SessionEndDeduplicator::new();
        assert!(dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
        assert!(!dedup.should_record(tao_hwnd, SessionEndPhase::Query, shutdown));
        assert!(dedup.should_record(main_hwnd, SessionEndPhase::Ending, shutdown));
        assert!(!dedup.should_record(tao_hwnd, SessionEndPhase::Ending, shutdown));

        // 3. 一度取り消されたあとに再度シャットダウンが始まった場合は再び記録する
        let mut dedup = SessionEndDeduplicator::new();
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Query, shutdown));
        assert!(!dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Cancelled, shutdown));
        assert!(!dedup.should_record(main_hwnd, SessionEndPhase::Cancelled, shutdown));
        assert!(dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
        assert!(!dedup.should_record(tao_hwnd, SessionEndPhase::Query, shutdown));
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Ending, shutdown));

        // 4. 通常シャットダウンから強制シャットダウン（ENDSESSION_CRITICAL）へ切り替わった場合は記録する
        let mut dedup = SessionEndDeduplicator::new();
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Query, shutdown));
        assert!(!dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Query, critical));
        assert!(!dedup.should_record(main_hwnd, SessionEndPhase::Query, critical));
        assert!(dedup.should_record(tao_hwnd, SessionEndPhase::Ending, critical));

        // 5. 同じウィンドウへ同じ段階が再度届いた場合は新しい通知として通す
        let mut dedup = SessionEndDeduplicator::new();
        assert!(dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
        assert!(dedup.should_record(main_hwnd, SessionEndPhase::Query, shutdown));
    }

    // [LOG-013]
    #[test]
    fn normalize_target_hwnds_removes_zero_and_duplicates() {
        assert_eq!(normalize_target_hwnds([0, 10, 20, 10, 0, 30]), vec![10, 20, 30]);
        assert!(normalize_target_hwnds([0, 0]).is_empty());
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use std::ptr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::win::collect_session_end_targets;
    use super::*;
    use crate::debug_log::SessionEndKind;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, RegisterClassExW,
        SendMessageW, SetWindowLongPtrW, UnregisterClassW, GWLP_USERDATA, GWL_STYLE, WM_ENDSESSION,
        WM_NCDESTROY, WM_QUERYENDSESSION, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_OVERLAPPED, WS_POPUP, WS_VISIBLE,
    };

    static CLASS_SEQ: AtomicUsize = AtomicUsize::new(1);

    fn encode_wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct DropCounter(Arc<AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct TestWndState {
        trace: Arc<Mutex<Vec<String>>>,
        label: String,
        simulate_tao_exit: bool,
    }

    unsafe extern "system" fn test_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TestWndState;
        if !state_ptr.is_null() {
            if msg == WM_NCDESTROY {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_ptr));
                }
            } else {
                // SAFETY: `state_ptr` は `WM_NCDESTROY` で解放されるまで有効。
                let state = unsafe { &*state_ptr };
                if msg == WM_QUERYENDSESSION {
                    state
                        .trace
                        .lock()
                        .unwrap()
                        .push(format!("{}:wndproc_query", state.label));
                } else if msg == WM_ENDSESSION {
                    if state.simulate_tao_exit && wparam == 1 {
                        state
                            .trace
                            .lock()
                            .unwrap()
                            .push(format!("{}:loop_destroyed", state.label));
                        return 0;
                    }
                    state
                        .trace
                        .lock()
                        .unwrap()
                        .push(format!("{}:wndproc_end:{wparam}", state.label));
                    return 0;
                }
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    struct TestWindow {
        hwnd: HWND,
        class_name_wide: Vec<u16>,
        hinstance: windows_sys::Win32::Foundation::HINSTANCE,
    }

    impl TestWindow {
        fn create(
            class_name: &str,
            label: &str,
            trace: Arc<Mutex<Vec<String>>>,
            simulate_tao_target: bool,
        ) -> Self {
            let class_name_wide = encode_wide(class_name);
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            assert!(!hinstance.is_null(), "GetModuleHandleW が失敗しました");

            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name_wide.as_ptr(),
                ..WNDCLASSEXW::default()
            };
            let atom = unsafe { RegisterClassExW(&class) };
            assert!(atom != 0, "RegisterClassExW が失敗しました ({class_name})");

            let ex_style = if simulate_tao_target {
                WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW
            } else {
                0
            };
            let hwnd = unsafe {
                CreateWindowExW(
                    ex_style,
                    class_name_wide.as_ptr(),
                    ptr::null(),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                )
            };
            assert!(!hwnd.is_null(), "CreateWindowExW が失敗しました ({class_name})");

            if simulate_tao_target {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_VISIBLE | WS_POPUP) as isize);
                }
            }
            let state = Box::new(TestWndState {
                trace,
                label: label.to_string(),
                simulate_tao_exit: simulate_tao_target,
            });
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
            }
            Self {
                hwnd,
                class_name_wide,
                hinstance,
            }
        }

        fn hwnd_isize(&self) -> isize {
            self.hwnd as isize
        }

        fn destroy(mut self) {
            if !self.hwnd.is_null() {
                unsafe {
                    DestroyWindow(self.hwnd);
                }
                self.hwnd = ptr::null_mut();
            }
            unsafe {
                UnregisterClassW(self.class_name_wide.as_ptr(), self.hinstance);
            }
            self.class_name_wide.clear();
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            if !self.hwnd.is_null() {
                unsafe {
                    DestroyWindow(self.hwnd);
                }
                self.hwnd = ptr::null_mut();
            }
            if !self.class_name_wide.is_empty() {
                unsafe {
                    UnregisterClassW(self.class_name_wide.as_ptr(), self.hinstance);
                }
                self.class_name_wide.clear();
            }
        }
    }

    fn unique_class(prefix: &str) -> String {
        let id = CLASS_SEQ.fetch_add(1, Ordering::SeqCst);
        format!("KiroscribeTest_{prefix}_{}_{id}", std::process::id())
    }

    /// Win32 サブクラスの登録・元のウィンドウプロシージャへの転送・戻り値の維持・再登録および破棄時の解放を確かめる。
    // [LOG-013]
    #[test]
    fn subclass_forwards_messages_preserves_return_values_and_cleans_up() {
        let trace = Arc::new(Mutex::new(Vec::<String>::new()));
        let dropped = Arc::new(AtomicUsize::new(0));

        // 無効なハンドル（0）では登録に失敗し、コールバックを即座に解放する
        {
            let guard = DropCounter(Arc::clone(&dropped));
            assert!(!install_session_end_subclass(0, move |_, _| {
                let _ = &guard;
            }));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        }

        let window = TestWindow::create(&unique_class("single"), "main", Arc::clone(&trace), false);
        let guard_first = DropCounter(Arc::clone(&dropped));
        let trace_first = Arc::clone(&trace);
        assert!(install_session_end_subclass(window.hwnd_isize(), move |phase, flags| {
            let _ = &guard_first;
            trace_first
                .lock()
                .unwrap()
                .push(format!("cb1:{phase:?}:{:?}", flags.kind));
        }));

        // WM_QUERYENDSESSION: DefWindowProcW の既定戻り値 TRUE（1）を変えず、コールバック後に元プロシージャへ転送する
        let query_res = unsafe { SendMessageW(window.hwnd, WM_QUERYENDSESSION, 0, 0) };
        assert_eq!(query_res, 1, "WM_QUERYENDSESSION の戻り値 TRUE を変えてはならない");

        // WM_ENDSESSION (wParam = 0): 取り消し通知を観測し、元プロシージャへ転送する
        let cancel_res = unsafe {
            SendMessageW(
                window.hwnd,
                WM_ENDSESSION,
                0,
                0x0000_0001_u32 as isize,
            )
        };
        assert_eq!(cancel_res, 0);

        // 同じウィンドウへ再登録すると、古いコールバックが解放され新しいコールバックへ差し替わる
        let guard_second = DropCounter(Arc::clone(&dropped));
        let trace_second = Arc::clone(&trace);
        assert!(install_session_end_subclass(window.hwnd_isize(), move |phase, flags| {
            let _ = &guard_second;
            trace_second
                .lock()
                .unwrap()
                .push(format!("cb2:{phase:?}:{:?}", flags.kind));
        }));
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            2,
            "再登録時に古いコールバックが解放されていない"
        );

        let end_res = unsafe {
            SendMessageW(
                window.hwnd,
                WM_ENDSESSION,
                1,
                0x8000_0000_u32 as isize,
            )
        };
        assert_eq!(end_res, 0);

        assert_eq!(
            *trace.lock().unwrap(),
            vec![
                "cb1:Query:Shutdown",
                "main:wndproc_query",
                "cb1:Cancelled:CloseApp",
                "main:wndproc_end:0",
                "cb2:Ending:Logoff",
                "main:wndproc_end:1",
            ]
        );

        // ウィンドウ破棄（WM_NCDESTROY）でサブクラスが解除され、コールバックが解放される
        window.destroy();
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            3,
            "WM_NCDESTROY でコールバックが解放されていない"
        );
    }

    /// 隠しイベントターゲットとメインウィンドウの両方を監視し、
    /// どちらへ先に WM_ENDSESSION が届いても終了処理の前に ending を 1 回だけ記録することを確かめる。
    // [LOG-013]
    #[test]
    fn watcher_records_ending_before_event_target_exits_regardless_of_order() {
        let trace = Arc::new(Mutex::new(Vec::<String>::new()));
        let dropped = Arc::new(AtomicUsize::new(0));
        let target_class = unique_class("tao_target");
        let main_class = unique_class("main");

        let tao_window =
            TestWindow::create(&target_class, "tao", Arc::clone(&trace), true);
        let main_window =
            TestWindow::create(&main_class, "main", Arc::clone(&trace), false);

        let targets = collect_session_end_targets(Some(main_window.hwnd_isize()), &target_class);
        assert_eq!(targets.len(), 2);
        assert!(targets.contains(&tao_window.hwnd_isize()));
        assert!(targets.contains(&main_window.hwnd_isize()));

        // ケース 1: 隠しウィンドウへ先に WM_ENDSESSION が届き、メインウィンドウへ届く前に終了する順
        {
            let guard = DropCounter(Arc::clone(&dropped));
            let trace_cb = Arc::clone(&trace);
            assert_eq!(
                install_session_end_subclasses(&targets, move |phase, flags| {
                    let _ = &guard;
                    trace_cb
                        .lock()
                        .unwrap()
                        .push(format!("cb:{phase:?}:{:?}", flags.kind));
                }),
                2
            );

            assert_eq!(
                unsafe { SendMessageW(tao_window.hwnd, WM_QUERYENDSESSION, 0, 0) },
                1
            );
            assert_eq!(
                unsafe { SendMessageW(main_window.hwnd, WM_QUERYENDSESSION, 0, 0) },
                1
            );
            // tao の隠しウィンドウへ WM_ENDSESSION が先に届き、ここで終了する想定（main には送らない）
            assert_eq!(unsafe { SendMessageW(tao_window.hwnd, WM_ENDSESSION, 1, 0) }, 0);

            assert_eq!(
                *trace.lock().unwrap(),
                vec![
                    "cb:Query:Shutdown",
                    "tao:wndproc_query",
                    "main:wndproc_query",
                    "cb:Ending:Shutdown",
                    "tao:loop_destroyed",
                ]
            );
        }

        // ケース 2: メインウィンドウへ先に WM_ENDSESSION が届き、次に隠しウィンドウへ届く順
        trace.lock().unwrap().clear();
        {
            let guard = DropCounter(Arc::clone(&dropped));
            let trace_cb = Arc::clone(&trace);
            assert_eq!(
                install_session_end_subclasses(&targets, move |phase, flags| {
                    let _ = &guard;
                    trace_cb
                        .lock()
                        .unwrap()
                        .push(format!("cb:{phase:?}:{:?}", flags.kind));
                }),
                2
            );
            assert_eq!(
                dropped.load(Ordering::SeqCst),
                1,
                "両ウィンドウの再登録完了後に古い共有ウォッチャーが解放される"
            );

            assert_eq!(
                unsafe { SendMessageW(main_window.hwnd, WM_QUERYENDSESSION, 0, 0) },
                1
            );
            assert_eq!(
                unsafe { SendMessageW(tao_window.hwnd, WM_QUERYENDSESSION, 0, 0) },
                1
            );
            assert_eq!(unsafe { SendMessageW(main_window.hwnd, WM_ENDSESSION, 1, 0) }, 0);
            assert_eq!(unsafe { SendMessageW(tao_window.hwnd, WM_ENDSESSION, 1, 0) }, 0);

            assert_eq!(
                *trace.lock().unwrap(),
                vec![
                    "cb:Query:Shutdown",
                    "main:wndproc_query",
                    "tao:wndproc_query",
                    "cb:Ending:Shutdown",
                    "main:wndproc_end:1",
                    "tao:loop_destroyed",
                ]
            );
        }

        // ケース 3: 取り消し後に再度シャットダウンが来た場合も重複なく記録する
        trace.lock().unwrap().clear();
        let logoff = 0x8000_0000_u32 as isize;
        assert_eq!(
            unsafe { SendMessageW(tao_window.hwnd, WM_QUERYENDSESSION, 0, logoff) },
            1
        );
        assert_eq!(
            unsafe { SendMessageW(main_window.hwnd, WM_QUERYENDSESSION, 0, logoff) },
            1
        );
        assert_eq!(
            unsafe { SendMessageW(tao_window.hwnd, WM_ENDSESSION, 0, logoff) },
            0
        );
        assert_eq!(
            unsafe { SendMessageW(main_window.hwnd, WM_ENDSESSION, 0, logoff) },
            0
        );
        assert_eq!(
            unsafe { SendMessageW(main_window.hwnd, WM_QUERYENDSESSION, 0, logoff) },
            1
        );
        assert_eq!(
            unsafe { SendMessageW(tao_window.hwnd, WM_QUERYENDSESSION, 0, logoff) },
            1
        );
        assert_eq!(
            unsafe { SendMessageW(tao_window.hwnd, WM_ENDSESSION, 1, logoff) },
            0
        );
        assert_eq!(
            *trace.lock().unwrap(),
            vec![
                "cb:Query:Logoff",
                "tao:wndproc_query",
                "main:wndproc_query",
                "cb:Cancelled:Logoff",
                "tao:wndproc_end:0",
                "main:wndproc_end:0",
                "cb:Query:Logoff",
                "main:wndproc_query",
                "tao:wndproc_query",
                "cb:Ending:Logoff",
                "tao:loop_destroyed",
            ]
        );

        tao_window.destroy();
        main_window.destroy();
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            2,
            "すべての監視ウィンドウ破棄後に共有ウォッチャーが解放されていない"
        );
    }

    /// `TAO_EVENT_TARGET_CLASS` の探索と、クラス名が見つからないときの実行モジュール単位のフォールバックを確かめる。
    // [LOG-013]
    #[test]
    fn watcher_finds_tao_class_and_falls_back_to_current_module_windows() {
        let trace = Arc::new(Mutex::new(Vec::<String>::new()));

        // 1. 既定のクラス名（Tao Thread Event Target）で作成された隠しウィンドウを検出できる
        {
            let tao_window =
                TestWindow::create(TAO_EVENT_TARGET_CLASS, "tao", Arc::clone(&trace), true);
            let found = find_thread_windows_by_class(TAO_EVENT_TARGET_CLASS);
            assert_eq!(found, vec![tao_window.hwnd_isize()]);
            tao_window.destroy();
        }

        // 2. 指定クラス名が見つからない場合でも、同じスレッド上で現在の実行モジュールが作成したウィンドウを拾える
        {
            let renamed_target = TestWindow::create(
                &unique_class("renamed_target"),
                "renamed",
                Arc::clone(&trace),
                true,
            );
            let main_window =
                TestWindow::create(&unique_class("fallback_main"), "main", Arc::clone(&trace), false);

            let targets =
                collect_session_end_targets(Some(main_window.hwnd_isize()), "NoSuchEventTargetClass");
            assert!(targets.contains(&renamed_target.hwnd_isize()));
            assert!(targets.contains(&main_window.hwnd_isize()));

            let recorded = Arc::new(Mutex::new(Vec::<(SessionEndPhase, SessionEndKind)>::new()));
            let recorded_cb = Arc::clone(&recorded);
            assert!(install_session_end_subclasses(&targets, move |phase, flags| {
                recorded_cb.lock().unwrap().push((phase, flags.kind));
            }) >= 2);

            assert_eq!(unsafe { SendMessageW(renamed_target.hwnd, WM_ENDSESSION, 1, 0) }, 0);
            assert_eq!(
                *recorded.lock().unwrap(),
                vec![(SessionEndPhase::Ending, SessionEndKind::Shutdown)]
            );
        }
    }
}
