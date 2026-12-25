//! Windows の実トップレベルウィンドウを用いた `windows_session` の結合テスト。
//! サブクラスの登録・`DefSubclassProc` による転送・`WM_QUERYENDSESSION` の戻り値維持・
//! 配送順序にかかわらない `ending` の記録および解放を確かめる。

#![cfg(windows)]

use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kiroscribe_core::debug_log::{SessionEndKind, SessionEndPhase};
use kiroscribe_core::windows_session::{
    collect_session_end_targets, find_thread_windows_by_class, install_session_end_subclass,
    install_session_end_subclasses, TAO_EVENT_TARGET_CLASS,
};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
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
    hinstance: HINSTANCE,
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
        assert!(
            !hwnd.is_null(),
            "CreateWindowExW が失敗しました ({class_name})"
        );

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
// [LOG-080][TRY-015]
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
    assert!(install_session_end_subclass(
        window.hwnd_isize(),
        move |phase, flags| {
            let _ = &guard_first;
            trace_first
                .lock()
                .unwrap()
                .push(format!("cb1:{phase:?}:{:?}", flags.kind));
        }
    ));

    // WM_QUERYENDSESSION: DefWindowProcW の既定戻り値 TRUE（1）を変えず、コールバック後に元プロシージャへ転送する
    let query_res = unsafe { SendMessageW(window.hwnd, WM_QUERYENDSESSION, 0, 0) };
    assert_eq!(
        query_res, 1,
        "WM_QUERYENDSESSION の戻り値 TRUE を変えてはならない"
    );

    // WM_ENDSESSION (wParam = 0): 取り消し通知を観測し、元プロシージャへ転送する
    let cancel_res =
        unsafe { SendMessageW(window.hwnd, WM_ENDSESSION, 0, 0x0000_0001_u32 as isize) };
    assert_eq!(cancel_res, 0);

    // 同じウィンドウへ再登録すると、古いコールバックが解放され新しいコールバックへ差し替わる
    let guard_second = DropCounter(Arc::clone(&dropped));
    let trace_second = Arc::clone(&trace);
    assert!(install_session_end_subclass(
        window.hwnd_isize(),
        move |phase, flags| {
            let _ = &guard_second;
            trace_second
                .lock()
                .unwrap()
                .push(format!("cb2:{phase:?}:{:?}", flags.kind));
        }
    ));
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        2,
        "再登録時に古いコールバックが解放されていない"
    );

    let end_res = unsafe { SendMessageW(window.hwnd, WM_ENDSESSION, 1, 0x8000_0000_u32 as isize) };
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
// [LOG-080]
#[test]
fn watcher_records_ending_before_event_target_exits_regardless_of_order() {
    let trace = Arc::new(Mutex::new(Vec::<String>::new()));
    let dropped = Arc::new(AtomicUsize::new(0));
    let target_class = unique_class("tao_target");
    let main_class = unique_class("main");

    let tao_window = TestWindow::create(&target_class, "tao", Arc::clone(&trace), true);
    let main_window = TestWindow::create(&main_class, "main", Arc::clone(&trace), false);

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
        assert_eq!(
            unsafe { SendMessageW(tao_window.hwnd, WM_ENDSESSION, 1, 0) },
            0
        );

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
        assert_eq!(
            unsafe { SendMessageW(main_window.hwnd, WM_ENDSESSION, 1, 0) },
            0
        );
        assert_eq!(
            unsafe { SendMessageW(tao_window.hwnd, WM_ENDSESSION, 1, 0) },
            0
        );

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
// [LOG-080]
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
        let main_window = TestWindow::create(
            &unique_class("fallback_main"),
            "main",
            Arc::clone(&trace),
            false,
        );

        let targets =
            collect_session_end_targets(Some(main_window.hwnd_isize()), "NoSuchEventTargetClass");
        assert!(targets.contains(&renamed_target.hwnd_isize()));
        assert!(targets.contains(&main_window.hwnd_isize()));

        let recorded = Arc::new(Mutex::new(Vec::<(SessionEndPhase, SessionEndKind)>::new()));
        let recorded_cb = Arc::clone(&recorded);
        assert!(
            install_session_end_subclasses(&targets, move |phase, flags| {
                recorded_cb.lock().unwrap().push((phase, flags.kind));
            }) >= 2
        );

        assert_eq!(
            unsafe { SendMessageW(renamed_target.hwnd, WM_ENDSESSION, 1, 0) },
            0
        );
        assert_eq!(
            *recorded.lock().unwrap(),
            vec![(SessionEndPhase::Ending, SessionEndKind::Shutdown)]
        );
    }
}
