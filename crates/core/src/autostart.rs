//! Windows の起動時の自動起動（利用者ごとの「スタートアップ アプリ」）の登録。
//!
//! Kiroscribe は利用者ごとにインストールするので、自動起動も利用者ごとの場所
//! （`HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run`）にだけ登録する。
//! 管理者として動いていても、全ユーザー共通の場所（`HKEY_LOCAL_MACHINE`）には書かない
//! （書くと、ほかの利用者のサインインでも起動しようとし、アンインストールしても残る）。
//! 実行ファイルのパスは引用符で囲む（利用者のフォルダの名前に空白があっても、取り違えないように）。
//! タスクマネージャーの「スタートアップ アプリ」で無効にした設定（StartupApproved）には触れない。

use std::path::Path;

/// 登録する値（コマンドライン）。実行ファイルのパスを引用符で囲み、引数を続ける。
pub fn command_line(exe: &Path, args: &[&str]) -> String {
    let mut command = format!("\"{}\"", exe.display());
    for arg in args {
        command.push(' ');
        command.push_str(arg);
    }
    command
}

#[cfg(windows)]
mod registry {
    use std::path::Path;

    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};
    use winreg::RegKey;

    use super::command_line;
    use crate::error::{CoreError, Result};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn error(context: &str, err: std::io::Error) -> CoreError {
        CoreError::Other(format!("{context}: {err}"))
    }

    /// 利用者ごとの自動起動に、`name` の名前で登録する（`enabled` が false なら消す）。
    pub fn set_enabled(name: &str, exe: &Path, args: &[&str], enabled: bool) -> Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if enabled {
            let (run, _) = hkcu
                .create_subkey(RUN_KEY)
                .map_err(|e| error("自動起動の登録先を開けません", e))?;
            run.set_value(name, &command_line(exe, args))
                .map_err(|e| error("自動起動に登録できません", e))?;
        } else if let Ok(run) = hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_WRITE) {
            match run.delete_value(name) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(error("自動起動の登録を消せません", e)),
            }
        }
        remove_machine_wide(name, exe);
        Ok(())
    }

    /// 利用者ごとの自動起動に登録されているコマンド（なければ `None`）。
    pub fn registered(name: &str) -> Option<String> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(RUN_KEY)
            .ok()?
            .get_value::<String, _>(name)
            .ok()
    }

    /// 以前の版が、管理者として動いたときに全ユーザー共通の場所に書いた登録を消す。
    /// このアプリの実行ファイルを指すものだけを消す。権限がなければ（ふつうの起動では）何もしない。
    fn remove_machine_wide(name: &str, exe: &Path) {
        let Ok(run) = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_WRITE)
        else {
            return;
        };
        let Ok(value) = run.get_value::<String, _>(name) else {
            return;
        };
        let target = exe.to_string_lossy().to_lowercase();
        if value.to_lowercase().contains(&target) {
            let _ = run.delete_value(name);
        }
    }
}

#[cfg(windows)]
pub use registry::{registered, set_enabled};

#[cfg(test)]
mod tests {
    use super::*;

    /// 実行ファイルのパスは引用符で囲む（空白を含む利用者のフォルダでも、取り違えない）。
    // [TRY-009]
    #[test]
    fn the_command_quotes_the_executable() {
        let exe = Path::new(r"C:\Users\Taro Yamada\AppData\Local\Kiroscribe\kiroscribe.exe");
        assert_eq!(
            command_line(exe, &["--autostart"]),
            r#""C:\Users\Taro Yamada\AppData\Local\Kiroscribe\kiroscribe.exe" --autostart"#
        );
        assert_eq!(command_line(Path::new("/opt/k"), &[]), r#""/opt/k""#);
    }

    /// テスト用の名前でレジストリに書いた値を、テストの終了時（失敗やパニックを含む）に消す。
    #[cfg(windows)]
    struct RemoveTestValues<'a>(&'a str);

    #[cfg(windows)]
    impl Drop for RemoveTestValues<'_> {
        fn drop(&mut self) {
            use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
            use winreg::RegKey;

            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            for path in [
                r"Software\Microsoft\Windows\CurrentVersion\Run",
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run",
            ] {
                if let Ok(key) = hkcu.open_subkey_with_flags(path, KEY_WRITE) {
                    let _ = key.delete_value(self.0);
                }
            }
        }
    }

    /// 本物のレジストリ（利用者ごとの場所）に登録・解除する。テスト用の名前を使う。
    // [TRY-009]
    #[cfg(windows)]
    #[test]
    fn registers_and_unregisters_for_the_current_user() {
        let name = format!("Kiroscribe-test-{}", uuid::Uuid::new_v4());
        let exe = Path::new(r"C:\Users\Taro Yamada\AppData\Local\Kiroscribe\kiroscribe.exe");
        assert_eq!(registered(&name), None);
        let _cleanup = RemoveTestValues(&name);
        set_enabled(&name, exe, &["--autostart"], true).unwrap();
        assert_eq!(registered(&name), Some(command_line(exe, &["--autostart"])));
        set_enabled(&name, exe, &["--autostart"], false).unwrap();
        assert_eq!(registered(&name), None);
        // 登録していないものを消しても、エラーにしない
        set_enabled(&name, exe, &["--autostart"], false).unwrap();
    }

    /// タスクマネージャーで無効にした印（StartupApproved の値）は、登録しても解除しても変えない。
    // [TRY-017]
    #[cfg(windows)]
    #[test]
    fn keeps_the_choice_made_in_the_task_manager() {
        use winreg::enums::{RegType, HKEY_CURRENT_USER};
        use winreg::{RegKey, RegValue};

        let name = format!("Kiroscribe-test-{}", uuid::Uuid::new_v4());
        let exe = Path::new(r"C:\Users\Taro Yamada\AppData\Local\Kiroscribe\kiroscribe.exe");
        let (approved, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run",
            )
            .unwrap();
        // 先頭の 3 は、タスクマネージャーで無効にしたことを表す
        let disabled = RegValue {
            bytes: vec![3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8].into(),
            vtype: RegType::REG_BINARY,
        };
        let _cleanup = RemoveTestValues(&name);
        approved.set_raw_value(&name, &disabled).unwrap();
        for enabled in [true, false] {
            set_enabled(&name, exe, &["--autostart"], enabled).unwrap();
            assert_eq!(approved.get_raw_value(&name).unwrap().bytes, disabled.bytes);
        }
    }
}
