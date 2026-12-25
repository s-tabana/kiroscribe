//! 信号のファイルへの追記と、1MB を超えたときの回転。

#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::message::Message;
use crate::process::BrowserProcess;
use crate::{failed, failed_op, HostError, DATA_DIR, ROTATED_FILE, SIGNALS_FILE, SIGNAL_DIR};

pub const ROTATE_BYTES: u64 = 1024 * 1024;

pub struct SignalStore {
    dir: PathBuf,
}

impl SignalStore {
    pub fn open(local_app_data: &Path) -> Self {
        Self {
            dir: local_app_data.join(DATA_DIR).join(SIGNAL_DIR),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(SIGNALS_FILE)
    }

    /// 1 行追記する。複数のホストは、ロックを取ってから書く。
    pub fn append(
        &self,
        browser: &BrowserProcess,
        message: &Message,
        received_at: &str,
    ) -> Result<(), HostError> {
        let _lock = SignalLock::acquire(&self.dir)?;
        remove_marked_temps(&self.dir)?;
        let line = format_line(browser, message, received_at)?;
        let path = self.path();
        let len = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        if len > ROTATE_BYTES {
            rotate_and_write(&path, &line)?;
        } else {
            append_line(&path, &line)?;
        }
        Ok(())
    }
}

fn format_line(
    browser: &BrowserProcess,
    message: &Message,
    received_at: &str,
) -> Result<String, HostError> {
    let exe = crate::process::exe_file_name(&browser.exe).ok_or(HostError::message(
        "ブラウザの実行ファイルの名前が分かりません",
    ))?;
    let line = Line {
        received_at,
        browser: BrowserJson {
            exe: &exe,
            pid: browser.pid,
            started_at: &browser.started_at,
        },
        message,
    };
    let mut text = serde_json::to_string(&line)
        .map_err(|_| HostError::message("信号の行を作れませんでした"))?;
    if text.contains('\n') || text.contains('\r') {
        return Err(HostError::message("信号の行を作れませんでした"));
    }
    text.push('\n');
    Ok(text)
}

#[derive(Serialize)]
struct Line<'a> {
    #[serde(rename = "receivedAt")]
    received_at: &'a str,
    browser: BrowserJson<'a>,
    message: &'a Message,
}

#[derive(Serialize)]
struct BrowserJson<'a> {
    exe: &'a str,
    pid: u32,
    #[serde(rename = "startedAt")]
    started_at: &'a str,
}

fn append_line(path: &Path, line: &str) -> Result<(), HostError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| failed("信号のフォルダを作れませんでした", err))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| failed("信号のファイルを開けませんでした", err))?;
    file.write_all(line.as_bytes())
        .map_err(|err| failed("信号のファイルに書けませんでした", err))?;
    file.sync_all()
        .map_err(|err| failed("信号のファイルに書けませんでした", err))?;
    Ok(())
}

fn rotate_and_write(path: &Path, line: &str) -> Result<(), HostError> {
    let old = fs::read(path).map_err(|err| failed("信号のファイルを読めませんでした", err))?;
    let text = String::from_utf8_lossy(&old);
    let mut bytes = Vec::new();
    for hello in last_hellos(&text) {
        bytes.extend_from_slice(hello.as_bytes());
    }
    bytes.extend_from_slice(line.as_bytes());
    let tmp = marked_temp(path);
    let rotated = path.with_file_name(ROTATED_FILE);
    let result = (|| -> std::io::Result<()> {
        fs::write(&tmp, &bytes)?;
        {
            // 読み取りだけで開くと、Windows では sync_all が権限のエラーになる
            let file = OpenOptions::new().write(true).open(&tmp)?;
            file.sync_all()?;
        }
        replace_file(path, &rotated)?;
        replace_file(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|err| failed("信号のファイルを回せませんでした", err))
}

/// ブラウザのプロセスごとに、最後の `hello` の行を、最後に現れた順で返す。
fn last_hellos(text: &str) -> Vec<String> {
    let mut order = Vec::new();
    let mut last = std::collections::BTreeMap::new();
    for raw in text.split('\n') {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value
            .pointer("/message/kind")
            .and_then(|kind| kind.as_str())
            != Some("hello")
        {
            continue;
        }
        let Some(key) = browser_key(&value) else {
            continue;
        };
        order.retain(|existing| existing != &key);
        order.push(key.clone());
        last.insert(key, format!("{line}\n"));
    }
    order
        .into_iter()
        .filter_map(|key| last.remove(&key))
        .collect()
}

fn browser_key(value: &Value) -> Option<String> {
    let exe = value.pointer("/browser/exe").and_then(|exe| exe.as_str())?;
    let pid = value.pointer("/browser/pid").and_then(|pid| pid.as_u64())?;
    let started = value
        .pointer("/browser/startedAt")
        .and_then(|started| started.as_str())?;
    Some(format!("{exe}\n{pid}\n{started}"))
}

pub(crate) fn marked_temp(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    dest.with_file_name(format!(".kiroscribe-{name}-{}.tmp", std::process::id()))
}

pub(crate) fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) => {
            if !to.exists() {
                return Err(err);
            }
            let backup = to.with_file_name(format!(
                ".kiroscribe-{}-{}.bak",
                to.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("file"),
                std::process::id()
            ));
            fs::rename(to, &backup)?;
            if let Err(err) = fs::rename(from, to) {
                let _ = fs::rename(&backup, to);
                return Err(err);
            }
            let _ = fs::remove_file(&backup);
            Ok(())
        }
    }
}

pub(crate) fn remove_marked_temps(dir: &Path) -> Result<(), HostError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(failed_op(
                "removeTemp",
                "一時ファイルを消せませんでした",
                err,
            ))
        }
    };
    for entry in entries {
        let entry =
            entry.map_err(|err| failed_op("removeTemp", "一時ファイルを消せませんでした", err))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".kiroscribe-") {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(())
}

struct SignalLock {
    #[cfg(unix)]
    file: File,
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl SignalLock {
    fn acquire(dir: &Path) -> Result<Self, HostError> {
        fs::create_dir_all(dir).map_err(|err| failed("信号のフォルダを作れませんでした", err))?;
        #[cfg(unix)]
        {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(dir.join("signals.lock"))
                .map_err(|err| failed("信号のファイルのロックを取れませんでした", err))?;
            let rc =
                unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
            if rc != 0 {
                return Err(HostError::message(
                    "信号のファイルのロックを取れませんでした",
                ));
            }
            Ok(Self { file })
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
            use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

            let name: Vec<u16> = std::ffi::OsStr::new("Local\\dev.kiroscribe.meeting_signals")
                .encode_wide()
                .chain([0])
                .collect();
            unsafe {
                let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
                if handle.is_null() {
                    return Err(HostError::message(
                        "信号のファイルのロックを取れませんでした",
                    ));
                }
                let wait = WaitForSingleObject(handle, 60_000);
                if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                    CloseHandle(handle);
                    return Err(HostError::message(
                        "信号のファイルのロックを取れませんでした",
                    ));
                }
                Ok(Self { handle })
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = dir;
            Err(HostError::message(
                "信号のファイルのロックを取れませんでした",
            ))
        }
    }
}

impl Drop for SignalLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::flock(
                std::os::unix::io::AsRawFd::as_raw_fd(&self.file),
                libc::LOCK_UN,
            );
        }
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::ReleaseMutex;
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Message;
    use serde_json::json;

    fn browser(exe: &str, pid: u32) -> BrowserProcess {
        BrowserProcess {
            exe: exe.into(),
            pid,
            started_at: "2026-11-29T00:00:00.000Z".into(),
        }
    }

    fn hello(version: &str) -> Message {
        Message::parse(
            serde_json::to_vec(&json!({"kind":"hello","version":version}))
                .unwrap()
                .as_slice(),
        )
        .unwrap()
    }

    /// ほかのホストが書いている間は待ち、終わってから書く。
    /// Windows では製品と同じ名前のミューテックスを取るため、アプリを動かしながら流すと、アプリのホストの書き込みが少し待つ。
    // [MTG-181]
    #[test]
    fn a_host_waits_until_another_host_finishes_writing() {
        /// 値を捨てるときに、スレッドの終了を待つ。
        struct Join(Option<std::thread::JoinHandle<()>>);
        impl Drop for Join {
            fn drop(&mut self) {
                if let Some(thread) = self.0.take() {
                    let _ = thread.join();
                }
            }
        }

        let root = crate::test_dir("lock");
        let _cleanup = crate::RemoveDir(root.clone());
        let store = SignalStore::open(&root);
        let path = store.path();
        // 失敗した場合も、ロックを解放してからスレッドの終了を待つように、ロックより先に宣言する。
        let mut waiting = Join(None);
        let writing = SignalLock::acquire(path.parent().unwrap()).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        waiting.0 = Some(std::thread::spawn(move || {
            store
                .append(
                    &browser("zen.exe", 1),
                    &hello("0.5.2"),
                    "2026-11-29T00:00:01.000Z",
                )
                .unwrap();
            done.send(()).unwrap();
        }));
        assert!(
            finished
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "ほかのホストが書いている間に書いている"
        );
        assert!(!path.exists());
        drop(writing);
        waiting.0.take().unwrap().join().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    // [MTG-182]
    #[test]
    fn rotates_when_the_file_exceeds_one_megabyte_and_keeps_the_last_hello() {
        let root = crate::test_dir("rotate");
        let store = SignalStore::open(&root);
        let path = store.path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::new();
        let first = format_line(
            &browser("zen.exe", 1),
            &hello("0.1.0"),
            "2026-11-29T00:00:01.000Z",
        )
        .unwrap();
        let second = format_line(
            &browser("zen.exe", 1),
            &hello("0.4.3"),
            "2026-11-29T00:00:02.000Z",
        )
        .unwrap();
        let other = format_line(
            &browser("brave.exe", 2),
            &hello("0.4.3"),
            "2026-11-29T00:00:03.000Z",
        )
        .unwrap();
        body.push_str(&first);
        body.push_str(&second);
        body.push_str(&other);
        body.push_str(&"x".repeat((ROTATE_BYTES as usize) + 8));
        body.push('\n');
        fs::write(&path, body.as_bytes()).unwrap();

        let page = Message::parse(
            &serde_json::to_vec(
                &json!({"kind":"page-start","tabId":3,"frameId":0,"host":"meet.google.com"}),
            )
            .unwrap(),
        )
        .unwrap();
        store
            .append(&browser("zen.exe", 1), &page, "2026-11-29T00:00:04.000Z")
            .unwrap();

        let rotated = fs::read_to_string(path.with_file_name(ROTATED_FILE)).unwrap();
        assert!(rotated.contains("0.1.0"));
        let fresh = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = fresh.lines().collect();
        assert!(lines.len() >= 3, "{fresh}");
        assert!(lines[0].contains("0.4.3") && lines[0].contains("zen.exe"));
        assert!(lines[1].contains("brave.exe"));
        assert_eq!(
            serde_json::from_str::<Value>(lines[2]).unwrap()["message"]["kind"],
            "page-start"
        );
        assert!(!fresh.contains("0.1.0"));
        let _ = fs::remove_dir_all(root);
    }
}
