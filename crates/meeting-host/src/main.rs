//! Native Messaging のホスト。標準入力の通知を信号のファイルへ書く。
//! 標準出力には書かない。

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::{self, Write};
use std::process::ExitCode;

use kiroscribe_meeting_host::{
    consume, current_browser, now_rfc3339_millis, uninstall_installed_host, SignalStore,
};

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "kiroscribe-meeting-host: {err}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch() -> Result<(), kiroscribe_meeting_host::HostError> {
    set_binary_stdio();
    if std::env::args().skip(1).any(|arg| arg == "--uninstall") {
        return uninstall_installed_host();
    }
    let browser = current_browser()?;
    let local = dirs::data_local_dir().ok_or(kiroscribe_meeting_host::HostError::message(
        "ローカルのアプリデータの場所が分かりません",
    ))?;
    let store = SignalStore::open(&local);
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    consume(
        &mut input,
        &mut output,
        &store,
        &browser,
        now_rfc3339_millis,
    )
}

#[cfg(windows)]
fn set_binary_stdio() {
    unsafe {
        extern "C" {
            fn _setmode(fd: i32, mode: i32) -> i32;
        }
        const O_BINARY: i32 = 0x8000;
        let _ = _setmode(0, O_BINARY);
        let _ = _setmode(1, O_BINARY);
    }
}

#[cfg(not(windows))]
fn set_binary_stdio() {}
