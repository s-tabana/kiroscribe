//! 常駐まわり: タスクトレイ、閉じてもトレイに残る動作、Windows 起動時の自動起動、会議検出のポップアップ。

#[cfg(all(test, feature = "e2e"))]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use kiroscribe_core::debug_log::{ConfirmWithdrawReason, ExitReason, LogEvent};
use kiroscribe_core::settings::{RevisedSettings, Settings};
use serde::Serialize;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    Emitter, Manager, PhysicalPosition, PhysicalSize, State, WebviewUrl, WebviewWindowBuilder,
};

use crate::error::CmdResult;
use crate::recording::{
    stop_by_user, stop_now, stop_now_with_timeout, RecorderState, RecordingState, StopOutcome,
    StopReason,
};
use crate::runtime::{AppHandle, Runtime};
use crate::state::AppState;

pub const MAIN_LABEL: &str = "main";
pub const POPUP_LABEL: &str = "meeting-popup";
pub const EVENT_POPUP: &str = "meeting-popup";
pub const EVENT_OPEN_NOTE: &str = "open-note";
pub const EVENT_OPEN_SETTINGS: &str = "open-settings";
/// メインウィンドウを表示した（閉じてトレイにいた間の知らせを、画面が出せるように）
pub const EVENT_MAIN_SHOWN: &str = "main-shown";
/// 設定が、設定画面の外（タスクトレイのメニュー）で変わった（開いている設定画面が追従できるように）
pub const EVENT_SETTINGS_CHANGED: &str = "settings-changed";
/// Windows 起動時の自動起動で付ける引数。付いていればウィンドウを出さずトレイで起動する
pub const AUTOSTART_ARG: &str = "--autostart";

const TRAY_ID: &str = "kiroscribe";
pub const POPUP_WIDTH: f64 = 380.0;
pub const POPUP_HEIGHT: f64 = 128.0;
/// ポップアップと、モニターの右端・下端とのあいだ（下は、タスクバーにかからないように広くとる）
pub const POPUP_MARGIN_RIGHT: f64 = 16.0;
pub const POPUP_MARGIN_BOTTOM: f64 = 64.0;

/// 主モニターの物理座標・物理サイズ・作業領域（タスクバーを除く）・拡大率。
#[derive(Debug, Clone, Copy)]
pub(crate) struct MonitorGeometry {
    pub position: PhysicalPosition<i32>,
    pub size: PhysicalSize<u32>,
    pub work_position: PhysicalPosition<i32>,
    pub work_size: PhysicalSize<u32>,
    pub scale: f64,
}
/// Windows のシャットダウン・サインアウトなど `RunEvent::Exit` 直接終了時に、
/// 録音の停止と残りの文字起こしを待つ時間の上限。
/// Windows は `WM_ENDSESSION` への応答に 5 秒を超えると強制終了または阻止画面の表示を行うため、
/// 後処理と `app.exit` の記録を含めて 5 秒未満に収める。
pub(crate) const EXIT_RECORDING_WAIT: std::time::Duration = std::time::Duration::from_secs(4);
/// `RunEvent::Exit` で待機タスクの完了通知を受ける際の追加猶予（内側タイムアウト後の片づけ待ち）。
const EXIT_WAIT_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

fn is_false(value: &bool) -> bool {
    !*value
}

/// ポップアップに表示する内容。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum PopupPayload {
    /// 自動で録音を始めた
    #[serde(rename_all = "camelCase")]
    Recording {
        app: String,
        note_id: String,
        title: String,
        /// 録音セッションだけを根拠にした会議（終了猶予 5 分）の録音か
        #[serde(default, skip_serializing_if = "is_false")]
        capture_only: bool,
    },
    /// 会議が終わったので録音を止めている（文字起こしの仕上げ中）
    #[serde(rename_all = "camelCase")]
    Finishing {
        app: String,
        note_id: String,
        title: String,
    },
    /// 録音を止めた
    #[serde(rename_all = "camelCase")]
    Stopped {
        app: String,
        note_id: String,
        title: String,
    },
    /// 自動で録音できなかった
    #[serde(rename_all = "camelCase")]
    Error { app: String, message: String },
    /// 録音セッションだけを根拠に会議を検出したとき、録音を始めるかを聞いている
    #[serde(rename_all = "camelCase")]
    ConfirmStart { app: String, request_id: u64 },
    /// 会議終了の確認。期限 `deadline` は回答の照合にだけ使う。
    #[serde(rename_all = "camelCase")]
    ConfirmEnd {
        app: String,
        note_id: String,
        title: String,
        deadline: i64,
    },
    /// 会議が終わったかの確認に答えがなかったので、録音を止めた
    #[serde(rename_all = "camelCase")]
    StoppedUnanswered {
        app: String,
        note_id: String,
        title: String,
    },
}

impl BackgroundState {
    pub(crate) fn register_auto_item(&self, item: CheckMenuItem<Runtime>, checked: bool) {
        self.tray_auto_checked.store(checked, Ordering::SeqCst);
        self.tray_auto_saved.store(checked, Ordering::SeqCst);
        *self.tray_auto_item.lock().unwrap() = Some(item);
    }

    /// 会議が終わったかの確認（POP-014）または録音前の確認（POP-016）を出している。
    pub fn confirming_meeting(&self) -> bool {
        matches!(
            self.popup.lock().unwrap().as_ref(),
            Some(PopupPayload::ConfirmEnd { .. } | PopupPayload::ConfirmStart { .. })
        )
    }
}

impl PopupPayload {
    /// 録音中のノートについての表示（録音中・会議が終わったかの確認）なら、その見出しとノート。
    fn live_recording(&self) -> Option<(&str, &str, &str)> {
        match self {
            PopupPayload::Recording {
                app,
                note_id,
                title,
                ..
            }
            | PopupPayload::ConfirmEnd {
                app,
                note_id,
                title,
                ..
            } => Some((app, note_id, title)),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct BackgroundState {
    popup: Mutex<Option<PopupPayload>>,
    pub(crate) companion_window: Mutex<crate::companion::window::CompanionWindowState>,
    tray_auto_item: Mutex<Option<CheckMenuItem<Runtime>>>,
    /// メインスレッドで最後に読み取ったか、反映したチェック。
    pub(crate) tray_auto_checked: AtomicBool,
    /// クリックの処理で読み込みに失敗したときの復元先。
    tray_auto_saved: AtomicBool,
    tray_completed: tokio::sync::watch::Sender<u64>,
    exit_started: tokio::sync::Notify,
    tray_stop_item: Mutex<Option<MenuItem<Runtime>>>,
    /// 出した Windows の通知の文（テストで確かめる）
    notices: Mutex<Vec<String>>,
    /// トレイの「録音を停止」を選べるようにしているか（トレイを作れない環境とテストでも、録音の状態に合わせて持つ）
    tray_stop_enabled: AtomicBool,
    /// ポップアップのウィンドウを閉じた回数（テストで close_popup_window の呼び出しを確かめる）
    #[cfg(all(test, feature = "e2e"))]
    popup_close_count: AtomicUsize,
    quitting: AtomicBool,
    exit_waiting: AtomicBool,
}

impl BackgroundState {
    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    pub(crate) fn is_exit_waiting(&self) -> bool {
        self.exit_waiting.load(Ordering::SeqCst)
    }

    /// 保存が完了した最後のトレイ操作の番号。
    #[cfg(all(test, feature = "e2e"))]
    pub fn completed_tray_revision(&self) -> u64 {
        *self.tray_completed.borrow()
    }

    /// トレイの保存完了を待つ処理の数。
    #[cfg(all(test, feature = "e2e"))]
    pub fn tray_waiter_count(&self) -> usize {
        self.tray_completed.receiver_count()
    }

    /// これまでに出した Windows の通知の文。
    #[cfg(all(test, feature = "e2e"))]
    pub fn notices(&self) -> Vec<String> {
        self.notices.lock().unwrap().clone()
    }

    /// トレイの「録音を停止」を選べるようにしているか。
    #[cfg(all(test, feature = "e2e"))]
    pub fn tray_stop_enabled(&self) -> bool {
        self.tray_stop_enabled.load(Ordering::SeqCst)
    }

    /// ポップアップのウィンドウを閉じた回数。
    #[cfg(all(test, feature = "e2e"))]
    pub fn popup_close_count(&self) -> usize {
        self.popup_close_count.load(Ordering::SeqCst)
    }
}

/// Windows の通知を出す（アクション センターにも残る）。E2E テスト用のビルドとテストでは、出さずに記録だけする。
pub fn notify(app: &AppHandle, body: &str) {
    app.state::<BackgroundState>()
        .notices
        .lock()
        .unwrap()
        .push(body.to_string());
    #[cfg(not(any(test, feature = "e2e")))]
    {
        use tauri_plugin_notification::NotificationExt;
        if let Err(err) = app
            .notification()
            .builder()
            .title("Kiroscribe")
            .body(body)
            .show()
        {
            eprintln!("通知を出せませんでした: {err}");
        }
    }
}

/// 録音の状態が変わった: トレイの「録音を停止」を、録音中・一時停止中だけ選べるようにする。
pub fn recording_changed(app: &AppHandle, state: RecordingState) {
    let Some(background) = app.try_state::<BackgroundState>() else {
        return;
    };
    let enabled = can_stop_from_tray(state);
    background
        .tray_stop_enabled
        .store(enabled, Ordering::SeqCst);
    // メインスレッドが終了処理を待つ間は、同期待ちを伴うメニュー更新を行わない。
    if background.is_exit_waiting() {
        return;
    }
    let item = background.tray_stop_item.lock().unwrap().clone();
    if let Some(item) = item {
        let _ = item.set_enabled(enabled);
    }
}

pub fn show_main(app: &AppHandle) {
    // 起動に失敗して、理由を知らせるダイアログを出しているあいだは、使えない画面を出さない
    if app.try_state::<AppState>().is_none() {
        return;
    }
    if let Some(window) = app.get_webview_window(MAIN_LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        let _ = app.emit_to(MAIN_LABEL, EVENT_MAIN_SHOWN, ());
    }
}

/// OS が見ているメインウィンドウの表示。`None` は判定できない（ウィンドウが無い、または問い合わせに失敗した）。
pub fn main_window_visibility(app: &AppHandle) -> Option<bool> {
    let window = app.get_webview_window(MAIN_LABEL)?;
    window.is_visible().ok()
}

/// メインウィンドウを表示しているか（閉じてトレイにいる間は `false`）。
/// 判定できないときは、表示しているものとして扱う。
pub fn main_window_visible(app: &AppHandle) -> bool {
    main_window_visibility(app).unwrap_or(true)
}

/// ポップアップを表示する（既にあれば内容を差し替える）。会議中の画面からフォーカスを奪わないよう、作るときに focus しない。
pub fn show_popup(app: &AppHandle, payload: PopupPayload) {
    *app.state::<BackgroundState>().popup.lock().unwrap() = Some(payload.clone());
    present_popup(app, payload, true);
}

/// ポップアップの内容を画面に送る。ウィンドウがなければ、`open` のときだけ作る。
fn present_popup(app: &AppHandle, payload: PopupPayload, open: bool) {
    if app.get_webview_window(POPUP_LABEL).is_some() {
        let _ = app.emit_to(POPUP_LABEL, EVENT_POPUP, payload);
        return;
    }
    // メインスレッドが終了処理を待つ間は、新しいウィンドウを作らない。
    if !open
        || app
            .try_state::<BackgroundState>()
            .is_some_and(|background| background.is_exit_waiting())
    {
        return;
    }

    // 主モニターの右下（タスクバーの少し上）に出す。位置は、見えている部分の左上で決める
    let monitor = primary_monitor_geometry(app);
    let target = monitor
        .as_ref()
        .map(|m| popup_position(&m.position, &m.size, m.scale));
    let (x, y) = match (&monitor, target) {
        (Some(m), Some(target)) => {
            let logical = target.to_logical::<f64>(m.scale);
            (logical.x, logical.y)
        }
        _ => (80.0, 80.0),
    };

    #[allow(unused_mut)]
    let mut builder = WebviewWindowBuilder::new(
        app,
        POPUP_LABEL,
        WebviewUrl::App("index.html#/popup".into()),
    )
    .title("Kiroscribe")
    .inner_size(POPUP_WIDTH, POPUP_HEIGHT)
    .position(x, y)
    .resizable(false)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .focused(false);
    // E2E テスト用のビルドでだけ、メインウィンドウと同じウェブビューの引数を渡す（src/e2e.rs の browser_args）
    #[cfg(feature = "e2e")]
    if let Some(args) = crate::e2e::browser_args() {
        builder = builder.additional_browser_args(&args);
    }
    match builder.build() {
        Ok(window) => {
            if let Some(target) = target {
                set_visible_position(&window, target, true);
            }
        }
        Err(err) => eprintln!("ポップアップを表示できませんでした: {err}"),
    }
}

/// 主モニターの物理領域・作業領域・拡大率を取得する。
pub(crate) fn primary_monitor_geometry(app: &AppHandle) -> Option<MonitorGeometry> {
    // テスト用の MockRuntime は primary_monitor() を未実装のため、位置計算の単体テスト以外では既定値を使う。
    #[cfg(test)]
    {
        let _ = app;
        None
    }
    #[cfg(not(test))]
    {
        let monitor = app.primary_monitor().ok().flatten()?;
        let work = monitor.work_area();
        Some(MonitorGeometry {
            position: *monitor.position(),
            size: *monitor.size(),
            work_position: work.position,
            work_size: work.size,
            scale: monitor.scale_factor(),
        })
    }
}

/// 見えている部分の左上が `target`（物理ピクセル）になるようウィンドウの位置を合わせる。
/// Windows ではウィンドウの位置が見えない枠（左右と下に数 px）を含めた外側で決まるため、
/// その枠のぶんだけ戻す。`only_if_framed` が真なら枠が無いときは位置を変えない。
pub(crate) fn set_visible_position(
    window: &tauri::WebviewWindow<Runtime>,
    target: PhysicalPosition<i32>,
    only_if_framed: bool,
) {
    let frame = match (window.outer_position(), window.inner_position()) {
        (Ok(outer), Ok(inner)) => (inner.x - outer.x, inner.y - outer.y),
        _ => (0, 0),
    };
    if only_if_framed && frame == (0, 0) {
        return;
    }
    let _ = window.set_position(PhysicalPosition::new(
        target.x - frame.0,
        target.y - frame.1,
    ));
}

/// 主モニターの右端から `margin_right`、下端から `margin_bottom` 内側に、
/// 論理サイズ `(width, height)` のウィンドウを置いたときの左上（物理ピクセル）。
/// px は表示の拡大率を掛ける前の値（拡大率 150% なら 1.5 倍になる）。
pub(crate) fn bottom_right_position(
    monitor_position: &PhysicalPosition<i32>,
    monitor_size: &PhysicalSize<u32>,
    scale: f64,
    width: f64,
    height: f64,
    margin_right: f64,
    margin_bottom: f64,
) -> PhysicalPosition<i32> {
    let from_right = ((width + margin_right) * scale).round() as i32;
    let from_bottom = ((height + margin_bottom) * scale).round() as i32;
    PhysicalPosition::new(
        monitor_position.x + monitor_size.width as i32 - from_right,
        monitor_position.y + monitor_size.height as i32 - from_bottom,
    )
}

/// ポップアップの見えている部分の左上の位置（物理ピクセル）: モニターの右端から 16px、下端から 64px 内側に、
/// 幅 380px・高さ 128px のポップアップが収まる位置。px は、表示の拡大率を掛ける前の値（拡大率 150% なら 1.5 倍になる）。
pub(crate) fn popup_position(
    monitor_position: &PhysicalPosition<i32>,
    monitor_size: &PhysicalSize<u32>,
    scale: f64,
) -> PhysicalPosition<i32> {
    bottom_right_position(
        monitor_position,
        monitor_size,
        scale,
        POPUP_WIDTH,
        POPUP_HEIGHT,
        POPUP_MARGIN_RIGHT,
        POPUP_MARGIN_BOTTOM,
    )
}

/// ポップアップに出すノートのタイトル（空なら「無題のノート」）。ノートがなければ `None`。
pub fn popup_note_title(app: &AppHandle, note_id: &str) -> Option<String> {
    let title = app.state::<AppState>().db().get_note(note_id).ok()?.title;
    Some(display_title(&title))
}

fn display_title(title: &str) -> String {
    match title.trim() {
        "" => UNTITLED.to_string(),
        title => title.to_string(),
    }
}

/// タイトルが空のノートの呼び名（画面の notes.ts の UNTITLED と同じ）。
const UNTITLED: &str = "無題のノート";

/// ポップアップがいま出している内容を、`replace` が返すものに入れ替える（`None` を返したら、そのまま）。
/// 確かめてから入れ替えるまでの間に、ほかの知らせが割り込まないよう、1 回のロックで行う。
/// 入れ替えたら、その内容を返す（`Some(None)` は、ポップアップを閉じる）。
fn replace_popup(
    app: &AppHandle,
    replace: impl FnOnce(&PopupPayload) -> Option<Option<PopupPayload>>,
) -> Option<Option<PopupPayload>> {
    let background = app.state::<BackgroundState>();
    let mut popup = background.popup.lock().unwrap();
    let next = replace(popup.as_ref()?)?;
    *popup = next.clone();
    Some(next)
}

/// 自動で始めた録音が、会議の終了を待たずに止まった（利用者がメインウィンドウで止めた）ときに、
/// ポップアップを停止の表示に変える。録音中の表示のまま残さない
/// （残ると、その「停止」が、あとから始めた別の録音を止めてしまう）。
pub fn popup_recording_stopped(app: &AppHandle, note_id: &str) {
    // 録音のあいだにタイトルを直していたら、いまのタイトルを出す
    let current_title = popup_note_title(app, note_id);
    let replaced = replace_popup(app, |shown| {
        let (label, shown_id, title) = shown.live_recording()?;
        (shown_id == note_id).then(|| {
            Some(PopupPayload::Stopped {
                app: label.to_string(),
                note_id: shown_id.to_string(),
                title: current_title.unwrap_or_else(|| display_title(title)),
            })
        })
    });
    // 利用者がポップアップを閉じていたら、出し直さない（自分で止めたことは分かっている）
    if let Some(Some(payload)) = replaced {
        present_popup(app, payload, false);
    }
}

/// ポップアップが `note_id` の録音についての確認を出していたら、取り下げる。
/// 自動で始めた録音なら録音中の表示に戻し、手動の録音ならポップアップを閉じる。
/// 利用者がポップアップを閉じていたら、出し直さない。
pub fn withdraw_confirm_end(app: &AppHandle, note_id: &str, auto: Option<&str>) {
    let capture_only = app
        .try_state::<crate::meeting_watch::MeetingState>()
        .is_some_and(|state| state.is_current_capture_only());
    let replaced = replace_popup(app, |shown| match shown {
        PopupPayload::ConfirmEnd {
            note_id: shown_id,
            title,
            ..
        } if shown_id == note_id => Some(auto.map(|label| PopupPayload::Recording {
            app: label.to_string(),
            note_id: shown_id.clone(),
            title: title.clone(),
            capture_only,
        })),
        _ => None,
    });
    match replaced {
        Some(Some(payload)) => present_popup(app, payload, false),
        Some(None) => close_popup_window(app),
        None => {}
    }
}

/// 録音セッションだけの会議に別の根拠が加わったとき、録音中のポップアップから 5 分猶予の案内を外す。
/// 利用者がポップアップを閉じていた場合は出し直さない。
pub fn clear_popup_capture_only(app: &AppHandle, app_label: &str) {
    let replaced = replace_popup(app, |shown| match shown {
        PopupPayload::Recording {
            app: shown_app,
            note_id,
            title,
            capture_only: true,
        } if shown_app == app_label => Some(Some(PopupPayload::Recording {
            app: shown_app.clone(),
            note_id: note_id.clone(),
            title: title.clone(),
            capture_only: false,
        })),
        _ => None,
    });
    if let Some(Some(payload)) = replaced {
        present_popup(app, payload, false);
    }
}

/// ポップアップが `request_id` の録音前の確認を出していたら、取り下げてポップアップを閉じる。
pub fn withdraw_confirm_start(app: &AppHandle, request_id: u64) {
    let replaced = replace_popup(app, |shown| match shown {
        PopupPayload::ConfirmStart {
            request_id: shown_id,
            ..
        } if *shown_id == request_id => Some(None),
        _ => None,
    });
    if matches!(replaced, Some(None)) {
        close_popup_window(app);
    }
}

pub fn close_popup_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(POPUP_LABEL) {
        let _ = window.close();
        #[cfg(all(test, feature = "e2e"))]
        if let Some(background) = app.try_state::<BackgroundState>() {
            background.popup_close_count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tauri::command]
pub fn get_popup_state(background: State<'_, BackgroundState>) -> Option<PopupPayload> {
    background.popup.lock().unwrap().clone()
}

#[tauri::command]
pub fn close_popup(app: AppHandle) {
    crate::meeting_watch::cancel_pending_confirm(&app, ConfirmWithdrawReason::PopupClosed);
    close_popup_window(&app);
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenNoteEvent {
    note_id: String,
    enhance: bool,
}

/// メインウィンドウを表示し、指定したノートを開く通知を送る。
pub(crate) fn open_note_in_main(app: &AppHandle, note_id: String, enhance: bool) {
    show_main(app);
    let _ = app.emit_to(
        MAIN_LABEL,
        EVENT_OPEN_NOTE,
        OpenNoteEvent { note_id, enhance },
    );
}

/// ポップアップからノートを開く（`enhance` なら議事録の作成も始める）。
#[tauri::command]
pub fn open_note_from_popup(app: AppHandle, note_id: String, enhance: bool) {
    open_note_in_main(&app, note_id, enhance);
    close_popup_window(&app);
}

#[tauri::command]
pub fn open_settings_from_popup(app: AppHandle) {
    show_main(&app);
    let _ = app.emit_to(MAIN_LABEL, EVENT_OPEN_SETTINGS, ());
    close_popup_window(&app);
}

fn tray_auto_item(app: &AppHandle) -> Option<CheckMenuItem<Runtime>> {
    // メニューの操作はメインスレッドを待つので、先にロックを外す。
    app.state::<BackgroundState>()
        .tray_auto_item
        .lock()
        .unwrap()
        .clone()
}

async fn set_tray_checked(app: &AppHandle, checked: bool) {
    let background = app.state::<BackgroundState>();
    background.tray_auto_saved.store(checked, Ordering::SeqCst);
    let Some(item) = tray_auto_item(app) else {
        background
            .tray_auto_checked
            .store(checked, Ordering::SeqCst);
        return;
    };
    dispatch_tray_check(&background, |tx| {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let state = handle.state::<BackgroundState>();
            // 反転済みでまだ通知を処理していないクリックを上書きしない。
            if item.is_checked().ok() == Some(state.tray_auto_checked.load(Ordering::SeqCst))
                && item.set_checked(checked).is_ok()
            {
                state.tray_auto_checked.store(checked, Ordering::SeqCst);
            }
            let _ = tx.send(());
        });
    })
    .await;
}

async fn dispatch_tray_check(
    background: &BackgroundState,
    dispatch: impl FnOnce(tokio::sync::oneshot::Sender<()>),
) {
    // 直接終了ではメインスレッドが録音停止を待つので、反映待ちを解除する。
    let exiting = background.exit_started.notified();
    if background.is_exit_waiting() {
        return;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    dispatch(tx);
    tokio::select! {
        _ = rx => {}
        _ = exiting => {}
    }
}

/// トレイのチェックを反映するまで、次の保存を待たせる。
pub(crate) async fn apply_settings(
    app: &AppHandle,
    settings: &Settings,
    _save: &tokio::sync::MutexGuard<'_, ()>,
) {
    set_tray_checked(app, settings.auto_record_meetings).await;
    apply_autostart(app, settings);
}

pub(crate) fn apply_autostart(app: &AppHandle, settings: &Settings) {
    if registers_autostart() {
        if let Err(err) = set_launch_at_login(app, settings.launch_at_login) {
            eprintln!("自動起動の設定を変更できませんでした: {err}");
        }
    }
}

/// 自動起動の登録の名前。アンインストーラ（NSIS）が消す名前（製品名）と同じにする。
#[cfg(windows)]
const AUTOSTART_NAME: &str = "Kiroscribe";

/// Windows の起動時に起動するよう登録する（`enabled` が false なら解除する）。
/// Windows では、利用者ごとの場所にだけ、引用符で囲んだパスで登録する（kiroscribe_core::autostart）。
/// 自動起動のライブラリは、管理者として動いていると全ユーザー共通の場所に書いてしまうため使わない。
fn set_launch_at_login(app: &AppHandle, enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = app;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        kiroscribe_core::autostart::set_enabled(AUTOSTART_NAME, &exe, &[AUTOSTART_ARG], enabled)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        use tauri_plugin_autostart::ManagerExt;
        let autolaunch = app.autolaunch();
        let result = if enabled {
            autolaunch.enable()
        } else {
            autolaunch.disable()
        };
        result.map_err(|e| e.to_string())
    }
}

/// Windows の自動起動に登録するか。開発中の実行ファイルを登録しないよう、リリースビルドだけで行う。
/// E2E テスト用のビルドは、作業フォルダの設定（`registerAutostart`）で求められたときだけ行う
/// （インストールしたアプリで、登録と解除を確かめるテスト用）。
fn registers_autostart() -> bool {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::register_autostart()
    }
    #[cfg(not(feature = "e2e"))]
    {
        !cfg!(debug_assertions)
    }
}

/// 保存中に届いたクリックは、メインスレッドを止めずにチェックの反映を待つ。
pub(crate) async fn save_tray_choice(
    app: &AppHandle,
    checked: bool,
    revision: u64,
) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let save = state.settings_save.lock().await;
    if revision != state.tray_revision() {
        return Ok(());
    }
    // 保存した値と自動録音の通し番号は、同じ排他の中で読む。
    let result = {
        let db = state.db();
        crate::debug::load_settings(app, &db).map(|before| {
            let saved = db.save_tray_settings(Settings {
                auto_record_meetings: checked,
                ..before.clone()
            });
            (before, saved, db.auto_record_revision())
        })
    };
    let (before, saved, revision) = match result {
        Ok((before, Ok(saved), revision)) => (before, saved, revision),
        Ok((before, Err(err), revision)) => {
            set_tray_checked(app, before.auto_record_meetings).await;
            let _ = app.emit(
                EVENT_SETTINGS_CHANGED,
                &RevisedSettings {
                    settings: before,
                    auto_record_revision: revision,
                },
            );
            return Err(tray_save_failed(app, err));
        }
        Err(err) => {
            let saved = app
                .state::<BackgroundState>()
                .tray_auto_saved
                .load(Ordering::SeqCst);
            set_tray_checked(app, saved).await;
            return Err(tray_save_failed(app, err));
        }
    };
    apply_settings(app, &saved, &save).await;
    let _ = app.emit(
        EVENT_SETTINGS_CHANGED,
        &RevisedSettings {
            settings: saved.clone(),
            auto_record_revision: revision,
        },
    );
    crate::meeting_watch::settings_changed(app, before.auto_record_meetings, &saved);
    Ok(())
}

fn tray_save_failed(
    app: &AppHandle,
    err: kiroscribe_core::CoreError,
) -> crate::error::CommandError {
    let diagnostic = kiroscribe_core::error::ErrorDiagnostic::from_core(&err);
    crate::debug::record(app, LogEvent::TraySaveFailed { diagnostic });
    err.into()
}

#[cfg(all(test, feature = "e2e"))]
pub(crate) fn toggle_auto_record(app: &AppHandle) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let checked = !state.db().load_settings()?.auto_record_meetings;
    tauri::async_runtime::block_on(save_tray_choice(app, checked, state.next_tray_revision()))
}

/// アプリの終了処理に入ったことを記録する。
/// ここから先は、メインウィンドウを閉じる操作を「隠す」に読み替えない。
pub(crate) fn mark_quitting(app: &AppHandle) {
    if let Some(background) = app.try_state::<BackgroundState>() {
        background.quitting.store(true, Ordering::SeqCst);
    }
}

pub(crate) struct ExitWaitGuard<'a>(&'a AtomicBool);

impl Drop for ExitWaitGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// `RunEvent::Exit` の処理が戻るまで、メインスレッドを待つ UI 操作を抑止する。
pub(crate) fn begin_exit_wait(app: &AppHandle) -> Option<ExitWaitGuard<'_>> {
    let background = app.try_state::<BackgroundState>()?.inner();
    background.exit_waiting.store(true, Ordering::SeqCst);
    background.exit_started.notify_waiters();
    Some(ExitWaitGuard(&background.exit_waiting))
}

/// 通知を処理済みで、保存のロックをまだ待ち始めていないクリックも含める。
pub(crate) async fn wait_for_settings(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let revision = state.tray_revision();
    let wait = async {
        let mut completed = app.state::<BackgroundState>().tray_completed.subscribe();
        let _ = completed.wait_for(|last| *last >= revision).await;
        drop(state.settings_save.lock().await);
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), wait).await;
}

/// 終了の前の片づけ: 録音中なら止めて、最後の発話の文字起こしが終わるまで待つ。
/// すでに停止して仕上げ中のときも、完了を待つ。
/// ここから先は、メインウィンドウを閉じる操作を「隠す」に読み替えない（本当に終了する）。
pub(crate) async fn prepare_quit(app: &AppHandle) {
    mark_quitting(app);
    crate::lifecycle::set_exit_reason(app, ExitReason::TrayQuit);
    crate::meeting_watch::shutdown(app);
    crate::companion::window::close_on_quit(app);
    tokio::join!(stop_now(app, StopReason::AppQuit), wait_for_settings(app));
}

/// `RunEvent::Exit`（メインスレッド）から呼び、録音中・仕上げ中なら上限時間まで停止と保存を待つ。
/// 非同期ランタイム側で実行することで、メインスレッド上でのイベントループ・WebView 再入を避ける。
pub(crate) fn stop_recording_on_exit(
    app: &AppHandle,
    timeout: std::time::Duration,
    prepared: bool,
) -> StopOutcome {
    if app.try_state::<RecorderState>().is_none() {
        return StopOutcome::Idle;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let (outcome, ()) = tokio::join!(
            stop_now_with_timeout(&handle, StopReason::AppQuit, timeout),
            async {
                if !prepared {
                    wait_for_settings(&handle).await;
                }
            },
        );
        let _ = tx.send(outcome);
    });
    rx.recv_timeout(timeout.saturating_add(EXIT_WAIT_GRACE))
        .unwrap_or(StopOutcome::TimedOut)
}

/// 終了する。録音中または仕上げ中なら、最後の発話の文字起こしを待ってから終わる。
pub fn quit(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        prepare_quit(&app).await;
        app.exit(0);
    });
}

/// トレイのメニューの項目が選ばれた。
pub(crate) fn on_tray_menu(app: &AppHandle, id: &str) {
    match id {
        "open" => show_main(app),
        // メインウィンドウの「停止」と同じ（ポップアップが知らせている録音なら、停止の表示にする）
        "stop-recording" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                stop_by_user(&app, StopReason::UserTray).await;
            });
        }
        "auto-record" => {
            // クリックで反転済みのチェックを、保存を待つ前に読み取る。
            let Some(checked) = tray_auto_item(app).and_then(|item| item.is_checked().ok()) else {
                return;
            };
            app.state::<BackgroundState>()
                .tray_auto_checked
                .store(checked, Ordering::SeqCst);
            let revision = app.state::<AppState>().next_tray_revision();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(err) = save_tray_choice(&app, checked, revision).await {
                    eprintln!("設定を保存できませんでした: {}", err.0);
                }
                app.state::<BackgroundState>()
                    .tray_completed
                    .send_modify(|last| {
                        *last = (*last).max(revision);
                    });
            });
        }
        "quit" => quit(app),
        _ => {}
    }
}

/// トレイの「録音を停止」を選べるか（録音中・一時停止中だけ）。
fn can_stop_from_tray(state: RecordingState) -> bool {
    matches!(state, RecordingState::Recording | RecordingState::Paused)
}

#[cfg(windows)]
pub(crate) fn set_tray_visible(app: &AppHandle, visible: bool) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Err(err) = tray.set_visible(visible) {
        eprintln!("タスクトレイの表示を切り替えられませんでした: {err}");
    }
}

pub fn setup_tray(app: &AppHandle, settings: &Settings) -> tauri::Result<()> {
    // E2E テスト用のビルドでだけ、トレイを作れない環境のふりができる（src/e2e.rs）
    #[cfg(feature = "e2e")]
    if crate::e2e::tray_unavailable() {
        return Err(tauri::Error::Io(std::io::Error::other(
            "E2E: タスクトレイは使えないことにしています",
        )));
    }
    let open = MenuItem::with_id(app, "open", "Kiroscribe を開く", true, None::<&str>)?;
    let auto = CheckMenuItem::with_id(
        app,
        "auto-record",
        "会議を検出したら自動で録音",
        true,
        settings.auto_record_meetings,
        None::<&str>,
    )?;
    // 録音中・一時停止中だけ選べる（recording_changed）
    let stop = MenuItem::with_id(app, "stop-recording", "録音を停止", false, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Kiroscribe を終了", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &stop, &auto, &separator, &quit_item])?;
    app.state::<BackgroundState>()
        .register_auto_item(auto, settings.auto_record_meetings);
    *app.state::<BackgroundState>()
        .tray_stop_item
        .lock()
        .unwrap() = Some(stop);

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Kiroscribe（会議の自動検出）")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| on_tray_menu(app, event.id.as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// トレイの「録音を停止」は、録音中と一時停止中だけ選べる（仕上げ中・録音していないときは選べない）。
    // [TRY-011]
    #[test]
    fn the_tray_stop_item_is_enabled_only_while_recording() {
        assert!(can_stop_from_tray(RecordingState::Recording));
        assert!(can_stop_from_tray(RecordingState::Paused));
        assert!(!can_stop_from_tray(RecordingState::Finishing));
        assert!(!can_stop_from_tray(RecordingState::Idle));
    }

    /// 開発用のビルドは、Windows の自動起動に登録しない。
    // [TRY-018]
    #[cfg(not(feature = "e2e"))]
    #[test]
    fn only_release_builds_register_the_autostart() {
        assert_eq!(registers_autostart(), !cfg!(debug_assertions));
    }

    /// トレイからの終了で録音の仕上げに入ると、「録音を停止」は選べなくなる。
    // [TRY-011]
    #[test]
    fn tray_quit_disables_the_stop_item_while_finishing() {
        let app = tauri::test::mock_app();
        app.manage(BackgroundState::default());
        let app = app.handle();
        let stop = MenuItem::new(app, "録音を停止", false, None::<&str>).unwrap();
        *app.state::<BackgroundState>()
            .tray_stop_item
            .lock()
            .unwrap() = Some(stop.clone());

        recording_changed(app, RecordingState::Recording);
        assert!(stop.is_enabled().unwrap());

        mark_quitting(app);
        recording_changed(app, RecordingState::Finishing);
        assert!(
            !stop.is_enabled().unwrap(),
            "トレイ終了の仕上げ中は「録音を停止」を選べない"
        );
    }

    /// メインスレッドが終了処理を待つ間は、同期する UI 操作を抑止する。
    #[test]
    fn exit_wait_suppresses_menu_updates_and_popup_creation() {
        let app = tauri::test::mock_app();
        app.manage(BackgroundState::default());
        let app = app.handle();
        let stop = MenuItem::new(app, "録音を停止", true, None::<&str>).unwrap();
        *app.state::<BackgroundState>()
            .tray_stop_item
            .lock()
            .unwrap() = Some(stop.clone());

        {
            let _exit_wait = begin_exit_wait(app);
            recording_changed(app, RecordingState::Finishing);
            assert!(stop.is_enabled().unwrap());
            show_popup(
                app,
                PopupPayload::ConfirmStart {
                    app: "Slack".into(),
                    request_id: 1,
                },
            );
            assert!(app.get_webview_window(POPUP_LABEL).is_none());
        }

        recording_changed(app, RecordingState::Idle);
        assert!(!stop.is_enabled().unwrap());
    }

    #[test]
    fn exit_skips_new_tray_checks() {
        let app = tauri::test::mock_app();
        app.manage(BackgroundState::default());
        let state = app.state::<BackgroundState>();
        let _exit = begin_exit_wait(app.handle()).unwrap();
        tauri::async_runtime::block_on(async {
            tokio::select! {
                biased;
                _ = dispatch_tray_check(&state, |_| panic!("終了待機中に反映を依頼しました")) => {}
                _ = std::future::ready(()) => panic!("終了待機中に反映を待っています"),
            }
        });
    }

    #[test]
    fn exit_releases_the_pending_tray_check() {
        let app = tauri::test::mock_app();
        app.manage(BackgroundState::default());
        let state = app.state::<BackgroundState>();
        // メインスレッドからの応答を保留し、終了の通知だけで待機が解除されることを確かめる。
        let mut reply = None;
        tauri::async_runtime::block_on(async {
            let check = dispatch_tray_check(&state, |tx| reply = Some(tx));
            tokio::pin!(check);
            tokio::select! {
                biased;
                _ = &mut check => panic!("反映前に待機を終了しました"),
                _ = std::future::ready(()) => {}
            }
            let _exit = begin_exit_wait(app.handle());
            tokio::select! {
                biased;
                _ = &mut check => {}
                _ = std::future::ready(()) => panic!("終了の通知後も反映を待っています"),
            }
        });
        assert!(reply.unwrap().is_closed());
        assert!(!state.is_exit_waiting());
    }

    /// ポップアップに出すタイトルは、空白だけなら「無題のノート」にする（一覧の表示と同じ）。
    // [POP-015]
    #[test]
    fn a_blank_title_is_shown_as_untitled() {
        assert_eq!(display_title(" \u{3000}\n"), "無題のノート");
        assert_eq!(display_title(" 週次の定例 "), "週次の定例");
    }

    /// ポップアップの位置は、表示の拡大率が変わっても、見た目で右端から 16px・下端から 64px 内側になる。
    // [POP-001]
    #[test]
    fn the_popup_sits_at_the_bottom_right_of_the_primary_monitor_at_any_scale() {
        let origin = PhysicalPosition::new(0, 0);
        // 100%: 1920x1080
        let at = popup_position(&origin, &PhysicalSize::new(1920, 1080), 1.0);
        assert_eq!((at.x, at.y), (1920 - 380 - 16, 1080 - 128 - 64));
        // 150%: 物理ピクセルでは、ポップアップも余白も 1.5 倍
        let at = popup_position(&origin, &PhysicalSize::new(2880, 1620), 1.5);
        assert_eq!((at.x, at.y), (2880 - 570 - 24, 1620 - 192 - 96));
        let logical = at.to_logical::<f64>(1.5);
        assert_eq!(
            (logical.x, logical.y),
            (1920.0 - 380.0 - 16.0, 1080.0 - 128.0 - 64.0),
            "見た目の位置は 100% のときと同じ"
        );
        // 125%: 端数は丸める（1px 以内）
        let at = popup_position(&origin, &PhysicalSize::new(1920, 1080), 1.25);
        assert_eq!((at.x, at.y), (1920 - 495, 1080 - 240));
        // 主モニターが原点にないとき（左に別のモニターがある、など）
        let at = popup_position(
            &PhysicalPosition::new(-1280, 200),
            &PhysicalSize::new(1280, 720),
            1.0,
        );
        assert_eq!((at.x, at.y), (-1280 + 1280 - 396, 200 + 720 - 192));
    }

    /// 終了時の録音停止待機の上限と、後続の索引停止待ちの予算が 5 秒未満に収まること。
    // [TRY-013][TRY-014]
    #[test]
    fn exit_wait_budget_stays_below_windows_shutdown_limit() {
        use std::time::Duration;

        assert_eq!(EXIT_RECORDING_WAIT, Duration::from_secs(4));
        // 録音中でなければ、設定の保存と索引の停止を合わせて最大 2 秒とする。
        for (elapsed, remaining) in [(0, 2000), (10, 1990), (1500, 500), (2000, 0), (2500, 0)] {
            assert_eq!(
                crate::companion::shutdown_wait_for_exit(
                    false,
                    EXIT_RECORDING_WAIT,
                    Duration::from_millis(elapsed)
                ),
                Duration::from_millis(remaining)
            );
        }
        // 録音停止が上限 4 秒まで達しても、索引待ちは最大 0.5 秒に抑えて合計 4.5 秒以内にする
        assert_eq!(
            crate::companion::shutdown_wait_for_exit(
                true,
                EXIT_RECORDING_WAIT,
                Duration::from_secs(4)
            ),
            Duration::from_millis(500)
        );
        // 録音停止が速く終わった場合は、既定の 2 秒を超えない範囲で残りの予算を使う
        assert_eq!(
            crate::companion::shutdown_wait_for_exit(
                true,
                EXIT_RECORDING_WAIT,
                Duration::from_millis(500)
            ),
            Duration::from_secs(2)
        );
        // 予算を使い切った場合は 0 秒
        assert_eq!(
            crate::companion::shutdown_wait_for_exit(
                true,
                EXIT_RECORDING_WAIT,
                Duration::from_secs(5)
            ),
            Duration::ZERO
        );
    }
}
