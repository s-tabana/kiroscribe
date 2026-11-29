//! ホストを起動したブラウザのプロセス。親が `cmd.exe` のときは、その親を使う。

use crate::HostError;

/// 信号の行に付ける、ブラウザの実行ファイルの名前とプロセス ID と起動時刻。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserProcess {
    pub exe: String,
    pub pid: u32,
    pub started_at: String,
}

/// 親が `cmd.exe` なら、その親をブラウザにする。それ以外は親をそのまま使う。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn select_browser(
    parent_pid: u32,
    parent_exe: &str,
    grandparent: Option<(u32, &str)>,
) -> Result<(u32, String), HostError> {
    let parent_name = exe_file_name(parent_exe).ok_or(HostError::message(
        "ブラウザの実行ファイルの名前が分かりません",
    ))?;
    if parent_name.eq_ignore_ascii_case("cmd.exe") {
        let (pid, exe) =
            grandparent.ok_or(HostError::message("ブラウザのプロセスが分かりません"))?;
        let name = exe_file_name(exe).ok_or(HostError::message(
            "ブラウザの実行ファイルの名前が分かりません",
        ))?;
        return Ok((pid, name));
    }
    Ok((parent_pid, parent_name))
}

/// フルパスから、実行ファイルの名前だけを取り出す。
pub fn exe_file_name(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    if name.is_empty() || name == "." || name == ".." || name.len() > 260 {
        return None;
    }
    Some(name.to_string())
}

/// `FILETIME`（1601-01-01 UTC からの 100 ナノ秒）を、UTC の文字列にする。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn filetime_to_rfc3339(ticks: u64) -> Option<String> {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    if ticks < EPOCH_DIFF {
        return None;
    }
    let unix_100ns = ticks - EPOCH_DIFF;
    let secs = (unix_100ns / 10_000_000) as i64;
    let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
    let time = chrono::DateTime::from_timestamp(secs, nanos)?;
    Some(time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// このプロセスの親（`cmd.exe` ならその親）を、ブラウザとして返す。
pub fn current_browser() -> Result<BrowserProcess, HostError> {
    #[cfg(windows)]
    {
        windows::current_browser()
    }
    #[cfg(not(windows))]
    {
        Err(HostError::message(
            "Native Messaging のホストは Windows で動きます",
        ))
    }
}

#[cfg(windows)]
mod windows {
    use std::collections::HashMap;

    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{exe_file_name, filetime_to_rfc3339, select_browser, BrowserProcess};
    use crate::HostError;

    struct Snapshot(HANDLE);

    impl Drop for Snapshot {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct Proc {
        parent: u32,
        exe: String,
    }

    pub fn current_browser() -> Result<BrowserProcess, HostError> {
        let map = snapshot()?;
        let self_pid = std::process::id();
        let parent_pid = map
            .get(&self_pid)
            .map(|proc| proc.parent)
            .ok_or(HostError::message("ブラウザのプロセスが分かりません"))?;
        let parent_exe = map
            .get(&parent_pid)
            .map(|proc| proc.exe.clone())
            .ok_or(HostError::message("ブラウザのプロセスが分かりません"))?;
        let grand_pid = map.get(&parent_pid).map(|proc| proc.parent);
        let grand_exe = grand_pid.and_then(|pid| map.get(&pid).map(|proc| proc.exe.clone()));
        let grandparent = grand_pid.zip(grand_exe.as_deref());
        let (pid, fallback_name) = select_browser(parent_pid, &parent_exe, grandparent)?;
        let exe = image_name(pid).unwrap_or(fallback_name);
        let started_at = started_at(pid)?;
        Ok(BrowserProcess {
            exe,
            pid,
            started_at,
        })
    }

    fn snapshot() -> Result<HashMap<u32, Proc>, HostError> {
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(HostError::message("ブラウザのプロセスが分かりません"));
        }
        let _guard = Snapshot(handle);
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut map = HashMap::new();
        unsafe {
            if Process32FirstW(handle, &mut entry) == 0 {
                return Err(HostError::message("ブラウザのプロセスが分かりません"));
            }
            loop {
                let exe = utf16_name(&entry.szExeFile);
                map.insert(
                    entry.th32ProcessID,
                    Proc {
                        parent: entry.th32ParentProcessID,
                        exe,
                    },
                );
                if Process32NextW(handle, &mut entry) == 0 {
                    break;
                }
            }
        }
        Ok(map)
    }

    fn utf16_name(buf: &[u16]) -> String {
        let end = buf.iter().position(|unit| *unit == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn image_name(pid: u32) -> Option<String> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
            CloseHandle(handle);
            if ok == 0 {
                return None;
            }
            exe_file_name(&String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    fn started_at(pid: u32) -> Result<String, HostError> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return Err(HostError::message("ブラウザの起動時刻が分かりません"));
            }
            let mut created = FILETIME::default();
            let mut exit_time = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let ok = GetProcessTimes(handle, &mut created, &mut exit_time, &mut kernel, &mut user);
            CloseHandle(handle);
            if ok == 0 {
                return Err(HostError::message("ブラウザの起動時刻が分かりません"));
            }
            let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
            filetime_to_rfc3339(ticks).ok_or(HostError::message("ブラウザの起動時刻が分かりません"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [MTG-044]
    #[test]
    fn cmd_exe_uses_its_parent_and_keeps_only_the_file_name() {
        let (pid, exe) = select_browser(
            4,
            r"C:\Windows\System32\cmd.exe",
            Some((9, r"C:\Program Files\Zen\zen.exe")),
        )
        .unwrap();
        assert_eq!(pid, 9);
        assert_eq!(exe, "zen.exe");
        let (pid, exe) = select_browser(8, r"C:\Program Files\Brave\brave.exe", None).unwrap();
        assert_eq!(pid, 8);
        assert_eq!(exe, "brave.exe");
        assert!(select_browser(4, "cmd.exe", None).is_err());
    }

    // [MTG-044]
    #[test]
    fn filetime_epoch_is_utc() {
        assert_eq!(
            filetime_to_rfc3339(116_444_736_000_000_000).as_deref(),
            Some("1970-01-01T00:00:00.000Z")
        );
        assert_eq!(filetime_to_rfc3339(0), None);
    }
}
