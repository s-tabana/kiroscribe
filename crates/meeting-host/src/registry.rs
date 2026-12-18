//! Native Messaging の登録先。本番は HKCU、テストはメモリ。

#[cfg(test)]
use std::collections::BTreeMap;

use crate::HostError;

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
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.open_subkey(key) {
            Ok(opened) => match opened.get_value::<String, _>("") {
                Ok(value) => Ok(Some(value)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(crate::failed_op("readRegistry", "登録を読めませんでした", err)),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(crate::failed_op("readRegistry", "登録を読めませんでした", err)),
        }
    }

    fn write_default(&mut self, key: &str, value: &str) -> Result<(), HostError> {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (opened, _) = hkcu.create_subkey(key).map_err(|err| {
            crate::failed_op("createRegistryKey", "登録先を作れませんでした", err)
        })?;
        let value = value.to_string();
        opened
            .set_value("", &value)
            .map_err(|err| crate::failed_op("writeRegistry", "登録を書けませんでした", err))
    }

    fn delete_key(&mut self, key: &str) -> Result<(), HostError> {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.delete_subkey(key) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(crate::failed_op("removeRegistry", "登録を消せませんでした", err)),
        }
    }
}
