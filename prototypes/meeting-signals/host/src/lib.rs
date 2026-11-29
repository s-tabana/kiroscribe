//! 会議のページから届いた出来事を、1 行 1 件で追記する。
//! 種類、タブの ID、ホスト名、時刻以外は書かない。

use std::fs::{self, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Chrome、Edge、Brave、Zen が接続する Native Messaging のホスト名。
pub const HOST_NAME: &str = "com.kiroscribe.proto.meeting_signals";

/// Chromium 系の拡張機能の ID。`manifest.json` の公開鍵から決まる。
pub const EXTENSION_ID: &str = "cpmmoclnjpoikamdegnghkpjaoodjofd";

/// 書き込みと表示が共有する Windows のミューテックス名。
pub const LOCK_NAME: &str = "Local\\KiroscribeProtoMeetingSignals";

/// Native Messaging が許す、1 件の最大バイト数。
pub const MAX_FRAME_LEN: u32 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub kind: String,
    pub tab_id: u32,
    pub host: String,
    pub time: String,
}

#[derive(Serialize)]
struct Line<'a> {
    kind: &'a str,
    #[serde(rename = "tabId")]
    tab_id: u32,
    host: &'a str,
    time: &'a str,
}

pub fn frame_len_ok(len: u32) -> bool {
    (1..=MAX_FRAME_LEN).contains(&len)
}

pub fn signals_path_from(local_app_data: &Path) -> PathBuf {
    local_app_data
        .join("kiroscribe-proto")
        .join("signals.jsonl")
}

pub fn default_signals_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA"))?;
    Ok(signals_path_from(Path::new(&base)))
}

/// 4 つのフィールドだけを残す。形が違うメッセージは捨てる。
pub fn normalize(bytes: &[u8]) -> Option<Signal> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let obj = value.as_object()?;
    let kind = obj.get("kind")?.as_str()?;
    if !is_kind(kind) {
        return None;
    }
    let tab_id = obj.get("tabId")?.as_u64()?;
    if tab_id > i32::MAX as u64 {
        return None;
    }
    let host = obj.get("host")?.as_str()?.to_ascii_lowercase();
    if !is_host(&host) {
        return None;
    }
    let time = obj.get("time")?.as_str()?;
    if !is_time(time) {
        return None;
    }
    Some(Signal {
        kind: kind.to_string(),
        tab_id: tab_id as u32,
        host,
        time: time.to_string(),
    })
}

pub fn to_line(signal: &Signal) -> io::Result<String> {
    let text = serde_json::to_string(&Line {
        kind: &signal.kind,
        tab_id: signal.tab_id,
        host: &signal.host,
        time: &signal.time,
    })
    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "json"))?;
    // 種類、ホスト名、時刻は、エスケープが要らない文字だけを通している。
    if text.bytes().any(|byte| byte < 0x20 || byte == b'\\') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "json"));
    }
    Ok(format!("{text}\n"))
}

/// 改行で終わっていない末尾は、書き込みの途中として捨てる。
pub fn complete_lines(text: &str) -> Vec<&str> {
    let end = if text.ends_with('\n') {
        text.len()
    } else {
        match text.rfind('\n') {
            Some(index) => index + 1,
            None => 0,
        }
    };
    text[..end]
        .lines()
        .filter(|line| !line.is_empty())
        .collect()
}

pub fn append_signal(path: &Path, signal: &Signal) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let line = to_line(signal)?;
    let _guard = acquire(path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;
    let start = file.seek(SeekFrom::End(0))?;
    if let Err(err) = file.write_all(line.as_bytes()) {
        let _ = file.set_len(start);
        return Err(err);
    }
    if let Err(err) = file.flush() {
        let _ = file.set_len(start);
        return Err(err);
    }
    Ok(())
}

fn is_kind(kind: &str) -> bool {
    let bytes = kind.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn is_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(is_label)
}

fn is_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn is_time(time: &str) -> bool {
    let bytes = time.as_bytes();
    if bytes.len() != 24 {
        return false;
    }
    let markers = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'.'),
        (23, b'Z'),
    ];
    if markers
        .iter()
        .any(|&(index, marker)| bytes[index] != marker)
    {
        return false;
    }
    let digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22];
    if digits.iter().any(|&index| !bytes[index].is_ascii_digit()) {
        return false;
    }
    let month = two(bytes[5], bytes[6]);
    let day = two(bytes[8], bytes[9]);
    let hour = two(bytes[11], bytes[12]);
    let minute = two(bytes[14], bytes[15]);
    let second = two(bytes[17], bytes[18]);
    (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour <= 23
        && minute <= 59
        && second <= 59
}

fn two(hi: u8, lo: u8) -> u32 {
    (hi - b'0') as u32 * 10 + (lo - b'0') as u32
}

#[cfg(unix)]
fn lock_file_path(data: &Path) -> PathBuf {
    let mut name = data
        .file_name()
        .unwrap_or(std::ffi::OsStr::new("signals.jsonl"))
        .to_os_string();
    name.push(".lock");
    data.with_file_name(name)
}

fn acquire(data: &Path) -> io::Result<LockGuard> {
    #[cfg(windows)]
    {
        let _ = data;
        lock::acquire()
    }
    #[cfg(unix)]
    {
        lock::acquire(&lock_file_path(data))
    }
}

#[cfg(windows)]
mod lock {
    use std::ffi::OsStr;
    use std::io::{self, ErrorKind};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    use super::LOCK_NAME;

    const LOCK_WAIT_MS: u32 = 30_000;

    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x0000_0080;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            attrs: *mut core::ffi::c_void,
            initial: i32,
            name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn WaitForSingleObject(handle: *mut core::ffi::c_void, millis: u32) -> u32;
        fn ReleaseMutex(handle: *mut core::ffi::c_void) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }

    pub struct Guard(*mut core::ffi::c_void);

    pub fn acquire() -> io::Result<Guard> {
        let name: Vec<u16> = OsStr::new(LOCK_NAME)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateMutexW(null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe { WaitForSingleObject(handle, LOCK_WAIT_MS) };
        // 前のプロセスがロックを持ったまま終わったとき、OS は放棄として返す。
        // 放棄されていても、待った側がロックを持っている。
        if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
            return Ok(Guard(handle));
        }
        unsafe {
            CloseHandle(handle);
        }
        if result == WAIT_TIMEOUT {
            Err(io::Error::new(ErrorKind::TimedOut, "lock"))
        } else {
            Err(io::Error::other("lock"))
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(unix)]
mod lock {
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    pub struct Guard(std::fs::File);

    pub fn acquire(path: &Path) -> io::Result<Guard> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;
        let fd = file.as_raw_fd();
        loop {
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        Ok(Guard(file))
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // 解除に失敗しても、ファイルを閉じると OS がロックを外す。
            let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

#[cfg(windows)]
type LockGuard = lock::Guard;
#[cfg(unix)]
type LockGuard = lock::Guard;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "kiroscribe-proto-{}-{}",
                std::process::id(),
                seq
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample() -> Signal {
        Signal {
            kind: "mic-started".to_string(),
            tab_id: 12,
            host: "meet.google.com".to_string(),
            time: "2026-11-29T01:23:45.678Z".to_string(),
        }
    }

    #[test]
    fn line_has_only_four_fields() {
        let line = to_line(&sample()).unwrap();
        assert_eq!(
            line,
            "{\"kind\":\"mic-started\",\"tabId\":12,\"host\":\"meet.google.com\",\"time\":\"2026-11-29T01:23:45.678Z\"}\n"
        );
    }

    #[test]
    fn normalize_drops_url_and_keeps_host() {
        let raw = br#"{"kind":"mic-started","tabId":12,"host":"Meet.Google.com","time":"2026-11-29T01:23:45.678Z","url":"https://meet.google.com/abc-def?x=1","title":"standup"}"#;
        let signal = normalize(raw).unwrap();
        assert_eq!(signal.host, "meet.google.com");
        let line = to_line(&signal).unwrap();
        assert!(!line.contains("url"));
        assert!(!line.contains("abc-def"));
        assert!(!line.contains("standup"));
        assert!(!line.contains('?'));
    }

    #[test]
    fn normalize_rejects_host_with_path_or_space() {
        for host in [
            "meet.google.com/abc",
            "meet.google.com?x=1",
            "meet.google.com#a",
            "bad host",
            "meet.google.com:443",
            "",
            "a..b.com",
            "-bad.com",
        ] {
            let raw = format!(
                r#"{{"kind":"mic-started","tabId":1,"host":"{host}","time":"2026-11-29T01:23:45.678Z"}}"#
            );
            assert!(normalize(raw.as_bytes()).is_none(), "{host}");
        }
    }

    #[test]
    fn normalize_rejects_bad_time_and_kind() {
        assert!(normalize(br#"{"kind":"Mic","tabId":1,"host":"meet.google.com","time":"2026-11-29T01:23:45.678Z"}"#).is_none());
        assert!(normalize(br#"{"kind":"mic-started","tabId":1,"host":"meet.google.com","time":"2026-11-29T01:23:45+09:00"}"#).is_none());
        assert!(normalize(br#"{"kind":"mic-started","tabId":1.5,"host":"meet.google.com","time":"2026-11-29T01:23:45.678Z"}"#).is_none());
        assert!(normalize(br#"{"kind":"mic-started","tabId":-1,"host":"meet.google.com","time":"2026-11-29T01:23:45.678Z"}"#).is_none());
    }

    #[test]
    fn complete_lines_drop_partial_tail() {
        assert_eq!(
            complete_lines("{\"a\":1}\n{\"b\":2}\n"),
            vec!["{\"a\":1}", "{\"b\":2}"]
        );
        assert_eq!(complete_lines("{\"a\":1}\n{\"b\":"), vec!["{\"a\":1}"]);
        assert!(complete_lines("partial").is_empty());
    }

    #[test]
    fn frame_len_rejects_zero_and_over_limit() {
        assert!(!frame_len_ok(0));
        assert!(frame_len_ok(1));
        assert!(frame_len_ok(MAX_FRAME_LEN));
        assert!(!frame_len_ok(MAX_FRAME_LEN + 1));
    }

    #[test]
    fn signals_path_stays_under_proto_dir() {
        let path = signals_path_from(Path::new("/tmp/local"));
        assert_eq!(
            path,
            PathBuf::from("/tmp/local/kiroscribe-proto/signals.jsonl")
        );
    }

    #[test]
    fn append_then_read_round_trips() {
        let dir = TempDir::new();
        let path = dir.0.join("signals.jsonl");
        append_signal(&path, &sample()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let lines = complete_lines(&text);
        assert_eq!(lines.len(), 1);
        assert_eq!(normalize(lines[0].as_bytes()), Some(sample()));
        assert_eq!(dir.0.join("signals.jsonl.lock").exists(), cfg!(unix));
    }

    #[test]
    fn concurrent_appends_keep_one_json_object_per_line() {
        let dir = TempDir::new();
        let path = dir.0.join("signals.jsonl");
        let mut threads = Vec::new();
        for thread_id in 0..8u32 {
            let path = path.clone();
            threads.push(thread::spawn(move || {
                for index in 0..20u32 {
                    let signal = Signal {
                        kind: "mic-started".to_string(),
                        tab_id: thread_id * 100 + index,
                        host: "meet.google.com".to_string(),
                        time: format!("2026-11-29T00:{thread_id:02}:{index:02}.000Z"),
                    };
                    append_signal(&path, &signal).unwrap();
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        let lines = complete_lines(&text);
        assert_eq!(lines.len(), 160);
        let mut ids = Vec::new();
        for line in &lines {
            let signal = normalize(line.as_bytes()).unwrap_or_else(|| panic!("壊れた行: {line}"));
            ids.push(signal.tab_id);
        }
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 160);
    }

    #[test]
    fn scripts_share_host_name_extension_id_and_lock() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let install = fs::read_to_string(root.join("scripts/install.ps1")).unwrap();
        let uninstall = fs::read_to_string(root.join("scripts/uninstall.ps1")).unwrap();
        let show = fs::read_to_string(root.join("scripts/show-signals.ps1")).unwrap();
        let worker = fs::read_to_string(root.join("extension/service-worker.js")).unwrap();
        let manifest = fs::read_to_string(root.join("extension/manifest.json")).unwrap();
        let readme = fs::read_to_string(root.join("README.md")).unwrap();
        for text in [&install, &uninstall, &worker, &readme] {
            assert!(text.contains(HOST_NAME), "{HOST_NAME}");
        }
        let gecko_id = "kiroscribe-proto-meeting-signals@kiroscribe.invalid";
        let firefox_manifest = format!("{HOST_NAME}.firefox.json");
        let setup_lock = "Local\\KiroscribeProtoMeetingSignalsSetup";
        let registry_parents = [
            "Software\\Google\\Chrome\\NativeMessagingHosts",
            "Software\\Microsoft\\Edge\\NativeMessagingHosts",
            "Software\\Chromium\\NativeMessagingHosts",
            "Software\\Mozilla\\NativeMessagingHosts",
            "Software\\Zen Team\\NativeMessagingHosts",
        ];
        for text in [&install, &readme] {
            assert!(text.contains(EXTENSION_ID));
        }
        for text in [&install, &readme, &manifest] {
            assert!(text.contains(gecko_id), "{gecko_id}");
        }
        for parent in registry_parents {
            assert!(install.contains(parent), "{parent}");
            assert!(uninstall.contains(parent), "{parent}");
            assert!(readme.contains(parent), "{parent}");
        }
        assert!(install.contains("allowed_origins"));
        assert!(install.contains("allowed_extensions"));
        assert!(install.contains(".firefox.json"));
        assert!(uninstall.contains(".firefox.json"));
        assert!(readme.contains(&firefox_manifest));
        assert!(install.contains(setup_lock));
        assert!(uninstall.contains(setup_lock));
        assert!(install.contains("WaitOne(60000)"));
        assert!(uninstall.contains("WaitOne(60000)"));
        assert!(manifest.contains("\"world\": \"MAIN\""));
        assert!(manifest.contains("\"scripts\": [\"service-worker.js\"]"));
        assert!(manifest.contains("\"service_worker\": \"service-worker.js\""));
        assert!(manifest.contains("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA"));
        assert!(show.contains(LOCK_NAME));
        assert!(!install.contains("BEGIN PRIVATE"));
    }

    #[test]
    fn normalize_keeps_audio_signal_kind_only() {
        let raw = br#"{"kind":"audio-send-started","tabId":3,"host":"Meet.Google.com","time":"2026-11-29T00:19:00.000Z","packetsSent":10,"address":"dropped-address","sdp":"session-description"}"#;
        let signal = normalize(raw).unwrap();
        assert_eq!(signal.kind, "audio-send-started");
        assert_eq!(signal.host, "meet.google.com");
        let line = to_line(&signal).unwrap();
        assert!(line.contains("audio-send-started"));
        assert!(!line.contains("packetsSent"));
        assert!(!line.contains("dropped-address"));
        assert!(!line.contains("sdp"));
        assert!(!line.contains("session-description"));
    }

    #[test]
    fn extension_lists_audio_signals_and_measurement() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let main = fs::read_to_string(root.join("extension/content-main.js")).unwrap();
        let isolated = fs::read_to_string(root.join("extension/content-isolated.js")).unwrap();
        let worker = fs::read_to_string(root.join("extension/service-worker.js")).unwrap();
        let readme = fs::read_to_string(root.join("README.md")).unwrap();
        let kinds = [
            "audio-track-added",
            "audio-track-removed",
            "audio-send-started",
            "audio-send-stopped",
            "audio-recv-started",
            "audio-recv-stopped",
        ];
        for kind in kinds {
            assert!(main.contains(kind), "{kind}");
            assert!(isolated.contains(kind), "{kind}");
            assert!(worker.contains(kind), "{kind}");
            assert!(readme.contains(kind), "{kind}");
        }
        assert!(main.contains("packetsSent"));
        assert!(main.contains("packetsReceived"));
        assert!(main.contains("STATS_INTERVAL_MS = 3000"));
        assert!(main.contains("WeakRef"));
        assert!(!main.contains("localDescription"));
        assert!(readme.contains("Zen 1.24.3b"));
        assert!(readme.contains("Gecko 160.0.1"));
        assert!(readme.contains("1707998"));
        assert!(readme.contains("3 秒"));
        assert!(!readme.contains("参加前に `RTCPeerConnection` を作らない"));
        assert!(!readme.contains("参加まで `mic-started` が無い"));
    }
}
