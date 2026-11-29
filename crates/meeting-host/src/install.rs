//! 起動のたびに行うホストの登録と、アンインストールでの削除。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::ids::{chromium_extension_id, firefox_extension_id};
use crate::registry::HostRegistry;
use crate::store::{marked_temp, remove_marked_temps, replace_file};
use crate::{
    failed, HostError, CHROMIUM_MANIFEST, DATA_DIR, FIREFOX_MANIFEST, HOST_DIR, HOST_EXE_NAME,
    HOST_NAME,
};

const HOST_DESCRIPTION: &str =
    "Kiroscribe が、会議のページのマイクの数を受け取るためのプログラムです。";

#[derive(Clone, Copy)]
enum ManifestKind {
    Chromium,
    Firefox,
}

const REGISTRY_KEYS: &[(&str, ManifestKind)] = &[
    (
        r"Software\Google\Chrome\NativeMessagingHosts\dev.kiroscribe.meeting_signals",
        ManifestKind::Chromium,
    ),
    (
        r"Software\Microsoft\Edge\NativeMessagingHosts\dev.kiroscribe.meeting_signals",
        ManifestKind::Chromium,
    ),
    (
        r"Software\Chromium\NativeMessagingHosts\dev.kiroscribe.meeting_signals",
        ManifestKind::Chromium,
    ),
    (
        r"Software\Mozilla\NativeMessagingHosts\dev.kiroscribe.meeting_signals",
        ManifestKind::Firefox,
    ),
];

/// 同梱のホストを写し、マニフェストと 4 つのキーを、今の値と違うときだけ書く。
pub fn register(
    bundled_exe: &Path,
    version: &str,
    local_app_data: &Path,
    registry: &mut dyn HostRegistry,
) -> Result<(), HostError> {
    if !valid_version(version) {
        return Err(HostError::message("ホストの版の名前が使えません"));
    }
    if !bundled_exe.is_file() {
        return Err(HostError::message("同梱のホストがありません"));
    }
    let root = host_root(local_app_data);
    fs::create_dir_all(&root).map_err(|err| failed("ホストのフォルダを作れませんでした", err))?;
    remove_marked_temps(&root)?;
    let dest = root.join(version).join(HOST_EXE_NAME);
    copy_exe(bundled_exe, &dest)?;
    let chromium = manifest_bytes(ManifestKind::Chromium, &dest)?;
    let firefox = manifest_bytes(ManifestKind::Firefox, &dest)?;
    write_if_changed(&root.join(CHROMIUM_MANIFEST), &chromium)?;
    write_if_changed(&root.join(FIREFOX_MANIFEST), &firefox)?;
    let chromium_path = path_text(&root.join(CHROMIUM_MANIFEST));
    let firefox_path = path_text(&root.join(FIREFOX_MANIFEST));
    for (key, kind) in REGISTRY_KEYS {
        let value = match kind {
            ManifestKind::Chromium => &chromium_path,
            ManifestKind::Firefox => &firefox_path,
        };
        if registry.read_default(key)?.as_deref() == Some(value.as_str()) {
            continue;
        }
        registry.write_default(key, value)?;
    }
    remove_old_versions(&root, version)?;
    Ok(())
}

/// 4 つのキーと、2 つのマニフェストと、写したホストを消す。信号のファイルは残す。
pub fn uninstall(local_app_data: &Path, registry: &mut dyn HostRegistry) -> Result<(), HostError> {
    for (key, _) in REGISTRY_KEYS {
        registry.delete_key(key)?;
    }
    let root = host_root(local_app_data);
    for name in [CHROMIUM_MANIFEST, FIREFOX_MANIFEST] {
        remove_file_if_present(&root.join(name))?;
    }
    if root.is_dir() {
        let entries =
            fs::read_dir(&root).map_err(|err| failed("ホストのフォルダを読めませんでした", err))?;
        for entry in entries {
            let entry = entry.map_err(|err| failed("ホストのフォルダを読めませんでした", err))?;
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                remove_dir_best_effort(&entry.path())?;
            }
        }
        remove_marked_temps(&root)?;
        let _ = fs::remove_dir(&root);
    }
    Ok(())
}

/// 本体の起動から呼ぶ。Windows では HKCU に書く。
pub fn install_bundled_host(
    bundled_exe: &Path,
    version: &str,
    local_app_data: &Path,
) -> Result<(), HostError> {
    #[cfg(windows)]
    {
        let mut registry = crate::registry::WindowsRegistry;
        register(bundled_exe, version, local_app_data, &mut registry)
    }
    #[cfg(not(windows))]
    {
        let _ = (bundled_exe, version, local_app_data);
        Err(HostError::message(
            "Native Messaging の登録は Windows で行います",
        ))
    }
}

/// アンインストーラと `--uninstall` から呼ぶ。
pub fn uninstall_installed_host() -> Result<(), HostError> {
    #[cfg(windows)]
    {
        let local = dirs::data_local_dir().ok_or(HostError::message(
            "ローカルのアプリデータの場所が分かりません",
        ))?;
        let mut registry = crate::registry::WindowsRegistry;
        uninstall(&local, &mut registry)
    }
    #[cfg(not(windows))]
    {
        Err(HostError::message(
            "Native Messaging の登録の削除は Windows で行います",
        ))
    }
}

fn host_root(local_app_data: &Path) -> PathBuf {
    local_app_data.join(DATA_DIR).join(HOST_DIR)
}

fn valid_version(version: &str) -> bool {
    let bytes = version.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
    {
        return false;
    }
    let mut parts = Path::new(version).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn copy_exe(src: &Path, dest: &Path) -> Result<(), HostError> {
    if dest.is_file() && same_bytes(src, dest)? {
        return Ok(());
    }
    let parent = dest
        .parent()
        .ok_or(HostError::message("ホストの置き場所が分かりません"))?;
    fs::create_dir_all(parent).map_err(|err| failed("ホストのフォルダを作れませんでした", err))?;
    remove_marked_temps(parent)?;
    let tmp = marked_temp(dest);
    let result = (|| -> std::io::Result<()> {
        fs::copy(src, &tmp)?;
        replace_file(&tmp, dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|err| failed("ホストを写せませんでした", err))
}

fn same_bytes(left: &Path, right: &Path) -> Result<bool, HostError> {
    let left = fs::read(left).map_err(|err| failed("同梱のホストを読めませんでした", err))?;
    let right = fs::read(right).map_err(|err| failed("ホストを読めませんでした", err))?;
    Ok(left == right)
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), HostError> {
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| failed("マニフェストのフォルダを作れませんでした", err))?;
        remove_marked_temps(parent)?;
    }
    let tmp = marked_temp(path);
    let result = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        replace_file(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|err| failed("マニフェストを書けませんでした", err))
}

fn manifest_bytes(kind: ManifestKind, exe: &Path) -> Result<Vec<u8>, HostError> {
    let path = path_text(exe);
    let body = match kind {
        ManifestKind::Chromium => {
            let origin = format!("chrome-extension://{}/", chromium_extension_id());
            serde_json::to_vec(&HostManifest {
                name: HOST_NAME,
                description: HOST_DESCRIPTION,
                path: &path,
                transport: "stdio",
                allowed_origins: Some(vec![origin]),
                allowed_extensions: None,
            })
        }
        ManifestKind::Firefox => serde_json::to_vec(&HostManifest {
            name: HOST_NAME,
            description: HOST_DESCRIPTION,
            path: &path,
            transport: "stdio",
            allowed_origins: None,
            allowed_extensions: Some(vec![firefox_extension_id().to_string()]),
        }),
    }
    .map_err(|_| HostError::message("マニフェストを作れませんでした"))?;
    let mut bytes = body;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(Serialize)]
struct HostManifest<'a> {
    name: &'a str,
    description: &'a str,
    path: &'a str,
    #[serde(rename = "type")]
    transport: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_extensions: Option<Vec<String>>,
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

fn remove_old_versions(root: &Path, current: &str) -> Result<(), HostError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(failed("ホストのフォルダを読めませんでした", err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| failed("ホストのフォルダを読めませんでした", err))?;
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        if entry.file_name() == current {
            continue;
        }
        remove_dir_best_effort(&entry.path())?;
    }
    Ok(())
}

fn remove_dir_best_effort(path: &Path) -> Result<(), HostError> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if is_busy(&err) => Ok(()),
        Err(err) => Err(failed("古い版のホストを消せませんでした", err)),
    }
}

fn remove_file_if_present(path: &Path) -> Result<(), HostError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) if is_busy(&err) => Ok(()),
        Err(err) => Err(failed("マニフェストを消せませんでした", err)),
    }
}

fn is_busy(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32) | Some(33))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::MemoryRegistry;
    use serde_json::Value;

    fn bundled(dir: &Path) -> PathBuf {
        let path = dir.join("bundled.exe");
        fs::write(&path, b"host-bytes").unwrap();
        path
    }

    // [MTG-045]
    #[test]
    fn registers_two_manifests_and_four_keys_without_rewriting_the_same_values() {
        let root = crate::test_dir("register");
        let local = root.join("local");
        let bundled = bundled(&root);
        let mut registry = MemoryRegistry::default();
        register(&bundled, "0.4.3", &local, &mut registry).unwrap();
        let host = local.join(DATA_DIR).join(HOST_DIR);
        let exe = host.join("0.4.3").join(HOST_EXE_NAME);
        assert_eq!(fs::read(&exe).unwrap(), b"host-bytes");
        let chromium: Value =
            serde_json::from_slice(&fs::read(host.join(CHROMIUM_MANIFEST)).unwrap()).unwrap();
        let firefox: Value =
            serde_json::from_slice(&fs::read(host.join(FIREFOX_MANIFEST)).unwrap()).unwrap();
        assert_eq!(chromium["name"], HOST_NAME);
        assert_eq!(chromium["type"], "stdio");
        assert_eq!(chromium["path"], exe.display().to_string());
        assert_eq!(chromium["allowed_origins"].as_array().unwrap().len(), 1);
        assert!(chromium["allowed_origins"][0]
            .as_str()
            .unwrap()
            .starts_with("chrome-extension://"));
        assert!(chromium["allowed_origins"][0]
            .as_str()
            .unwrap()
            .ends_with('/'));
        assert!(chromium.get("allowed_extensions").is_none());
        assert_eq!(firefox["allowed_extensions"][0], firefox_extension_id());
        assert!(firefox.get("allowed_origins").is_none());
        assert_eq!(registry.writes, 4);
        let chromium_bytes = fs::read(host.join(CHROMIUM_MANIFEST)).unwrap();
        register(&bundled, "0.4.3", &local, &mut registry).unwrap();
        assert_eq!(registry.writes, 4, "同じ内容を書き直しました");
        assert_eq!(
            fs::read(host.join(CHROMIUM_MANIFEST)).unwrap(),
            chromium_bytes
        );
        let _ = fs::remove_dir_all(root);
    }

    // [MTG-045]
    #[test]
    fn removes_old_versions_and_temps_and_keeps_the_signal_file_on_uninstall() {
        let root = crate::test_dir("uninstall");
        let local = root.join("local");
        let bundled = bundled(&root);
        let mut registry = MemoryRegistry::default();
        let old = local.join(DATA_DIR).join(HOST_DIR).join("0.4.2");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("old.exe"), b"old").unwrap();
        register(&bundled, "0.4.3", &local, &mut registry).unwrap();
        assert!(!old.exists());
        let signals = local
            .join(DATA_DIR)
            .join(crate::SIGNAL_DIR)
            .join(crate::SIGNALS_FILE);
        fs::create_dir_all(signals.parent().unwrap()).unwrap();
        fs::write(&signals, b"keep\n").unwrap();
        uninstall(&local, &mut registry).unwrap();
        assert!(registry.read_default(REGISTRY_KEYS[0].0).unwrap().is_none());
        assert!(registry.read_default(REGISTRY_KEYS[3].0).unwrap().is_none());
        assert!(!local.join(DATA_DIR).join(HOST_DIR).exists());
        assert_eq!(fs::read(&signals).unwrap(), b"keep\n");
        uninstall(&local, &mut registry).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    // [MTG-045]
    #[test]
    fn deletes_the_temp_file_when_replacing_the_host_fails() {
        let root = crate::test_dir("temp");
        let local = root.join("local");
        let bundled = bundled(&root);
        let version = local.join(DATA_DIR).join(HOST_DIR).join("0.4.3");
        fs::create_dir_all(&version).unwrap();
        let mut perms = fs::metadata(&version).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&version, perms).unwrap();
        let mut registry = MemoryRegistry::default();
        let err = register(&bundled, "0.4.3", &local, &mut registry).unwrap_err();
        assert!(err.to_string().contains("ホスト"));
        let mut perms = fs::metadata(&version).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&version, perms).unwrap();
        for entry in fs::read_dir(&version).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".kiroscribe-"),
                "{name:?}"
            );
        }
        assert_eq!(registry.writes, 0);
        let _ = fs::remove_dir_all(root);
    }
}
