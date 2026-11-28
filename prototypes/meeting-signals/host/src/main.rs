//! 標準入力の Native Messaging を読み、出来事を 1 行ずつ追記する。
//! 標準出力には書かない。

use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use kiroscribe_meeting_signals_host::{
    append_signal, default_signals_path, frame_len_ok, normalize,
};

fn main() -> ExitCode {
    let path = match default_signals_path() {
        Ok(path) => path,
        Err(_) => {
            eprintln!("kiroscribe-meeting-signals-host: LOCALAPPDATA がありません");
            return ExitCode::from(1);
        }
    };
    match read_frames(&path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(code) => code,
    }
}

fn read_frames(path: &Path) -> Result<(), ExitCode> {
    let mut input = io::stdin();
    loop {
        let mut len_buf = [0u8; 4];
        match read_exact_or_eof(&mut input, &mut len_buf) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(_) => {
                eprintln!("kiroscribe-meeting-signals-host: 読み取りに失敗しました");
                return Err(ExitCode::from(1));
            }
        }
        let len = u32::from_le_bytes(len_buf);
        if !frame_len_ok(len) {
            eprintln!("kiroscribe-meeting-signals-host: 長さが範囲外です");
            return Err(ExitCode::from(1));
        }
        let mut body = vec![0u8; len as usize];
        if read_full(&mut input, &mut body).is_err() {
            eprintln!("kiroscribe-meeting-signals-host: 読み取りに失敗しました");
            return Err(ExitCode::from(1));
        }
        let Some(signal) = normalize(&body) else {
            continue;
        };
        if let Err(err) = append_signal(path, &signal) {
            if err.kind() == io::ErrorKind::TimedOut {
                eprintln!("kiroscribe-meeting-signals-host: ロックを取れなかったため、1件を書きませんでした");
            } else {
                eprintln!("kiroscribe-meeting-signals-host: 書き込みに失敗しました");
            }
        }
    }
}

fn read_full(input: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(count) => filled += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn read_exact_or_eof(input: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(count) => filled += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}
