//! Windows のセッション終了通知（`WM_QUERYENDSESSION`・`WM_ENDSESSION`）を観測する。
//!
//! ウィンドウプロシージャへの割り込みは `ComCtl32` の `SetWindowSubclass` を使い、
//! 既定の応答（`DefSubclassProc`）は変えず、記録だけを行う。
//! メインウィンドウに加えて、イベントループ用の隠しトップレベルウィンドウ
//! （`tao` の `Tao Thread Event Target`）も監視対象とし、複数ウィンドウへの配送順序に
//! かかわらず終了通知を 1 件ずつ記録する。

use crate::debug_log::{ContentProtectionStatus, SessionEndFlags, SessionEndPhase};

/// Win32 の `WDA_EXCLUDEFROMCAPTURE`（0x11 = 17）。
pub const WDA_EXCLUDEFROMCAPTURE_FLAG: u32 = 0x11;

/// `GetWindowDisplayAffinity` が返した値から、画面の取り込み除外が適用されているかを判定する。
pub fn is_capture_excluded_affinity(affinity: u32) -> bool {
    affinity == WDA_EXCLUDEFROMCAPTURE_FLAG
}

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
    pub fn collect_session_end_targets(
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
                GetWindowSubclass(
                    hwnd_ptr,
                    Some(session_end_proc),
                    SUBCLASS_ID,
                    &mut prev_data,
                )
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
    pub fn install_session_end_watchers_for_thread<F>(
        main_hwnd: Option<isize>,
        on_event: F,
    ) -> usize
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

    /// 指定したウィンドウに `WDA_EXCLUDEFROMCAPTURE` が設定されているかを確認し、
    /// 未適用なら再設定して結果を返す。
    pub fn verify_capture_exclusion(hwnd: isize) -> (ContentProtectionStatus, Option<i32>) {
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
        };

        if hwnd == 0 {
            return (ContentProtectionStatus::Failed, None);
        }
        let raw = hwnd as HWND;
        let mut affinity: u32 = 0;
        // SAFETY: `raw` は自プロセスの有効なウィンドウハンドル、`affinity` は書き込み先。
        let ok = unsafe { GetWindowDisplayAffinity(raw, &mut affinity) };
        if ok != 0 && is_capture_excluded_affinity(affinity) {
            return (ContentProtectionStatus::Applied, None);
        }
        // SAFETY: `raw` は自プロセスの有効なウィンドウハンドル。
        let set_ok = unsafe { SetWindowDisplayAffinity(raw, WDA_EXCLUDEFROMCAPTURE) };
        if set_ok == 0 {
            // SAFETY: 直前の Win32 API 呼び出しのエラーコードを取得する。
            let code = unsafe { GetLastError() } as i32;
            return (ContentProtectionStatus::Failed, Some(code));
        }
        affinity = 0;
        // SAFETY: `raw` は自プロセスの有効なウィンドウハンドル、`affinity` は書き込み先。
        let verify_ok = unsafe { GetWindowDisplayAffinity(raw, &mut affinity) };
        if verify_ok != 0 && is_capture_excluded_affinity(affinity) {
            (ContentProtectionStatus::Applied, None)
        } else {
            let code = if verify_ok == 0 {
                // SAFETY: 直前の Win32 API 呼び出しのエラーコードを取得する。
                Some(unsafe { GetLastError() } as i32)
            } else {
                None
            };
            (ContentProtectionStatus::Failed, code)
        }
    }
}

#[cfg(windows)]
pub use win::{
    collect_session_end_targets, find_thread_windows_by_class, install_session_end_subclass,
    install_session_end_subclasses, install_session_end_watchers_for_thread,
    verify_capture_exclusion,
};

#[cfg(not(windows))]
pub fn verify_capture_exclusion(_hwnd: isize) -> (ContentProtectionStatus, Option<i32>) {
    (ContentProtectionStatus::Unsupported, None)
}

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
        assert_eq!(
            normalize_target_hwnds([0, 10, 20, 10, 0, 30]),
            vec![10, 20, 30]
        );
        assert!(normalize_target_hwnds([0, 0]).is_empty());
    }

    // [CMP-053]
    #[test]
    fn capture_exclusion_affinity_matches_only_exclude_from_capture() {
        assert!(is_capture_excluded_affinity(WDA_EXCLUDEFROMCAPTURE_FLAG));
        assert!(!is_capture_excluded_affinity(0));
        assert!(!is_capture_excluded_affinity(1));
        #[cfg(not(windows))]
        assert_eq!(
            verify_capture_exclusion(0),
            (ContentProtectionStatus::Unsupported, None)
        );
    }
}
