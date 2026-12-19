//! Native Messaging の登録先。Windows の登録先は HKCU。

#[cfg(test)]
use std::collections::BTreeMap;

#[cfg(windows)]
use winreg::{enums::HKEY_CURRENT_USER, RegKey};

use crate::HostError;

const READ_REGISTRY: &str = "readRegistry";
const CREATE_REGISTRY_KEY: &str = "createRegistryKey";
pub(crate) const WRITE_REGISTRY: &str = "writeRegistry";
const REMOVE_REGISTRY: &str = "removeRegistry";

/// レジストリ操作の失敗をログに記録するコード。
pub const REGISTRY_OP_CODES: [&str; 4] = [
    READ_REGISTRY,
    CREATE_REGISTRY_KEY,
    WRITE_REGISTRY,
    REMOVE_REGISTRY,
];

pub trait HostRegistry {
    fn read_default(&self, key: &str) -> Result<Option<String>, HostError>;
    fn write_default(&mut self, key: &str, value: &str) -> Result<(), HostError>;
    fn delete_key(&mut self, key: &str) -> Result<(), HostError>;
}

/// テスト用の登録先。書き込みの回数を数える。
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MemoryRegistry {
    values: BTreeMap<String, String>,
    pub writes: u32,
}

#[cfg(test)]
impl HostRegistry for MemoryRegistry {
    fn read_default(&self, key: &str) -> Result<Option<String>, HostError> {
        Ok(self.values.get(key).cloned())
    }

    fn write_default(&mut self, key: &str, value: &str) -> Result<(), HostError> {
        self.writes += 1;
        self.values.insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn delete_key(&mut self, key: &str) -> Result<(), HostError> {
        self.values.remove(key);
        Ok(())
    }
}

#[cfg(windows)]
pub struct WindowsRegistry;

#[cfg(windows)]
impl HostRegistry for WindowsRegistry {
    fn read_default(&self, key: &str) -> Result<Option<String>, HostError> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.open_subkey(key) {
            Ok(opened) => match opened.get_value::<String, _>("") {
                Ok(value) => Ok(Some(value)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(crate::failed_op(
                    READ_REGISTRY,
                    "登録を読めませんでした",
                    err,
                )),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(crate::failed_op(
                READ_REGISTRY,
                "登録を読めませんでした",
                err,
            )),
        }
    }

    fn write_default(&mut self, key: &str, value: &str) -> Result<(), HostError> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (opened, _) = hkcu.create_subkey(key).map_err(|err| {
            crate::failed_op(CREATE_REGISTRY_KEY, "登録先を作れませんでした", err)
        })?;
        write_default_value(&opened, value)
    }

    fn delete_key(&mut self, key: &str) -> Result<(), HostError> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.delete_subkey(key) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(crate::failed_op(
                REMOVE_REGISTRY,
                "登録を消せませんでした",
                err,
            )),
        }
    }
}

#[cfg(windows)]
fn write_default_value(key: &RegKey, value: &str) -> Result<(), HostError> {
    key.set_value("", &value.to_string())
        .map_err(|err| crate::failed_op(WRITE_REGISTRY, "登録を書けませんでした", err))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::time::{SystemTime, UNIX_EPOCH};
    use winreg::enums::{KEY_ALL_ACCESS, REG_CREATED_NEW_KEY, REG_OPTION_VOLATILE};

    struct TestRegistryKey<'a> {
        root: &'a RegKey,
        path: &'a str,
    }

    impl Drop for TestRegistryKey<'_> {
        fn drop(&mut self) {
            let _ = self.root.delete_subkey_all(self.path);
        }
    }

    #[test]
    fn windows_registry_failures_report_operation_codes() {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = format!(
            r"Software\KiroscribeRegistryTest-{}-{nonce}",
            std::process::id()
        );
        let (_, disposition) = hkcu
            .create_subkey_with_options_flags(&path, REG_OPTION_VOLATILE, KEY_ALL_ACCESS)
            .unwrap();
        assert_eq!(disposition, REG_CREATED_NEW_KEY);
        let cleanup = TestRegistryKey {
            root: &hkcu,
            path: &path,
        };
        let opened = hkcu.open_subkey_with_flags(&path, KEY_ALL_ACCESS).unwrap();
        let mut registry = WindowsRegistry;

        // 文字列で読む既定値に、数値を設定する。
        opened.set_value("", &1_u32).unwrap();
        assert_eq!(
            registry.read_default(&path).unwrap_err().log_codes().0,
            "readRegistry"
        );

        // 揮発性の親キーの下で、通常の子キーを作ろうとする。
        let child_path = format!(r"{path}\child");
        let error = registry.write_default(&child_path, "sample").unwrap_err();
        assert_eq!(error.log_codes().0, "createRegistryKey");

        let read_only = hkcu.open_subkey(&path).unwrap();
        assert_eq!(
            write_default_value(&read_only, "sample")
                .unwrap_err()
                .log_codes(),
            ("writeRegistry", "permissionDenied")
        );

        opened
            .create_subkey_with_options_flags("child", REG_OPTION_VOLATILE, KEY_ALL_ACCESS)
            .unwrap();
        assert_eq!(
            registry.delete_key(&path).unwrap_err().log_codes().0,
            "removeRegistry"
        );

        drop(read_only);
        drop(opened);
        drop(cleanup);
        assert_eq!(
            hkcu.open_subkey(&path).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }
}
