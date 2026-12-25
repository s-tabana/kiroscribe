//! 起動のたびに行うホストの登録と、アンインストールでの削除。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::ids::{chromium_extension_id, firefox_extension_id};
use crate::registry::HostRegistry;
use crate::store::{marked_temp, remove_marked_temps, replace_file};
use crate::{
    failed_op, HostError, CHROMIUM_MANIFEST, DATA_DIR, FIREFOX_MANIFEST, HOST_DIR, HOST_EXE_NAME,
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

/// 古い版のホストを消した結果。版の名前だけを持ち、パスは持たない。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostCleanup {
    pub removed: Vec<String>,
    pub deferred: Vec<DeferredHost>,
    pub failed: Vec<FailedHost>,
}

/// いまは消せない古い版（実行中など）。あとで消し直す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredHost {
    pub version: String,
    /// `permissionDenied`（権限がない）か `busy`（使用中）
    pub kind: &'static str,
}

/// 権限や使用中以外の理由で消せなかった古い版。この版だけが残ったときは、起動したままの消し直しをしない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedHost {
    pub version: String,
    /// `other`
    pub kind: &'static str,
}

impl HostCleanup {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.deferred.is_empty() && self.failed.is_empty()
    }
}

/// 前回と同じ結果なら、ログに書かない。何も消していない空の結果も書かない。
pub fn cleanup_should_log(previous: &HostCleanup, next: &HostCleanup) -> bool {
    !next.is_empty() && previous != next
}

/// 同梱のホストを写し、マニフェストと 4 つのキーを、今の値と違うときだけ書く。
/// 古い版を消せなくても、写しと登録は成功のまま返す（消し残しは [`HostCleanup`]）。
pub fn register(
    bundled_exe: &Path,
    version: &str,
    local_app_data: &Path,
    registry: &mut dyn HostRegistry,
) -> Result<HostCleanup, HostError> {
    if !valid_version(version) {
        return Err(HostError::with_codes(
            "validateVersion",
            "invalidInput",
            "ホストの版の名前が使えません",
        ));
    }
    if !bundled_exe.is_file() {
        return Err(HostError::with_codes(
            "locateBundledHost",
            "notFound",
            "同梱のホストがありません",
        ));
    }
    let root = host_root(local_app_data);
    fs::create_dir_all(&root)
        .map_err(|err| failed_op("createHostDir", "ホストのフォルダを作れませんでした", err))?;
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
    remove_old_versions(&root, version)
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
        let entries = fs::read_dir(&root)
            .map_err(|err| failed_op("readHostDir", "ホストのフォルダを読めませんでした", err))?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                failed_op("readHostDir", "ホストのフォルダを読めませんでした", err)
            })?;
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
) -> Result<HostCleanup, HostError> {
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

/// いまの版以外のホストを消す。起動のたびに、および起動したあとの消し直しから呼ぶ。
/// 登録の書き直しはしない。
pub fn cleanup_old_hosts(local_app_data: &Path, version: &str) -> Result<HostCleanup, HostError> {
    if !valid_version(version) {
        return Err(HostError::with_codes(
            "validateVersion",
            "invalidInput",
            "ホストの版の名前が使えません",
        ));
    }
    remove_old_versions(&host_root(local_app_data), version)
}

/// アンインストーラと `--uninstall` から呼ぶ。
pub fn uninstall_installed_host() -> Result<(), HostError> {
    #[cfg(windows)]
    {
        let local = dirs::data_local_dir().ok_or_else(|| {
            HostError::with_codes(
                "locateLocalDataDir",
                "notFound",
                "ローカルのアプリデータの場所が分かりません",
            )
        })?;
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
    let parent = dest.parent().ok_or_else(|| {
        HostError::with_codes(
            "locateHostDir",
            "notFound",
            "ホストの置き場所が分かりません",
        )
    })?;
    fs::create_dir_all(parent)
        .map_err(|err| failed_op("createHostDir", "ホストのフォルダを作れませんでした", err))?;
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
    result.map_err(|err| failed_op("copyHost", "ホストを写せませんでした", err))
}

fn same_bytes(left: &Path, right: &Path) -> Result<bool, HostError> {
    let left = fs::read(left)
        .map_err(|err| failed_op("readBundledHost", "同梱のホストを読めませんでした", err))?;
    let right =
        fs::read(right).map_err(|err| failed_op("readHost", "ホストを読めませんでした", err))?;
    Ok(left == right)
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), HostError> {
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            failed_op(
                "createManifestDir",
                "マニフェストのフォルダを作れませんでした",
                err,
            )
        })?;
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
    result.map_err(|err| failed_op("writeManifest", "マニフェストを書けませんでした", err))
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
    .map_err(|_| {
        HostError::with_codes(
            "buildManifest",
            "invalidData",
            "マニフェストを作れませんでした",
        )
    })?;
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

fn remove_old_versions(root: &Path, current: &str) -> Result<HostCleanup, HostError> {
    remove_old_versions_with(root, current, |path| fs::remove_dir_all(path))
}

/// 古い版のフォルダを `delete` で消す。いまの版は渡さない。
/// 権限がない・使用中は失敗にせず、消し残しとして返す。
fn remove_old_versions_with(
    root: &Path,
    current: &str,
    mut delete: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<HostCleanup, HostError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HostCleanup::default()),
        Err(err) => {
            return Err(failed_op(
                "readHostDir",
                "ホストのフォルダを読めませんでした",
                err,
            ))
        }
    };
    let mut cleanup = HostCleanup::default();
    for entry in entries {
        let entry = entry
            .map_err(|err| failed_op("readHostDir", "ホストのフォルダを読めませんでした", err))?;
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        if entry.file_name() == current {
            continue;
        }
        let label = version_label(&entry.file_name());
        match delete(&entry.path()) {
            Ok(()) => cleanup.removed.push(label),
            Err(err) => match classify_remove_error(&err) {
                RemoveClass::Removed => cleanup.removed.push(label),
                RemoveClass::Deferred(kind) => cleanup.deferred.push(DeferredHost {
                    version: label,
                    kind,
                }),
                RemoveClass::Failed(kind) => cleanup.failed.push(FailedHost {
                    version: label,
                    kind,
                }),
            },
        }
    }
    cleanup.removed.sort();
    cleanup
        .deferred
        .sort_by(|left, right| left.version.cmp(&right.version));
    cleanup
        .failed
        .sort_by(|left, right| left.version.cmp(&right.version));
    Ok(cleanup)
}

fn version_label(name: &std::ffi::OsStr) -> String {
    match name.to_str() {
        Some(text) if valid_version(text) => text.to_string(),
        _ => "other".to_string(),
    }
}

enum RemoveClass {
    Removed,
    Deferred(&'static str),
    Failed(&'static str),
}

/// フォルダを消せなかった理由。
/// Windows では、実行中のホストを `remove_dir_all` で消すと、共有違反（32・33）ではなく
/// アクセス拒否（5、`PermissionDenied`）になることが多い。どちらもあとで消し直す。
fn classify_remove_error(err: &std::io::Error) -> RemoveClass {
    if err.kind() == std::io::ErrorKind::NotFound {
        return RemoveClass::Removed;
    }
    match err.raw_os_error() {
        Some(32) | Some(33) => return RemoveClass::Deferred("busy"),
        Some(5) => return RemoveClass::Deferred("permissionDenied"),
        _ => {}
    }
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return RemoveClass::Deferred("permissionDenied");
    }
    RemoveClass::Failed("other")
}

fn remove_dir_best_effort(path: &Path) -> Result<(), HostError> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if is_busy(&err) => Ok(()),
        Err(err) => Err(failed_op(
            "removeOldHost",
            "古い版のホストを消せませんでした",
            err,
        )),
    }
}

fn remove_file_if_present(path: &Path) -> Result<(), HostError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) if is_busy(&err) => Ok(()),
        Err(err) => Err(failed_op(
            "removeManifest",
            "マニフェストを消せませんでした",
            err,
        )),
    }
}

/// ファイルが使用中で消せないときだけ true を返す。
/// Windows では、共有違反（32）とロック違反（33）だけを使用中とする。
/// アクセス拒否（5）は使用中とは限らないので、呼び出し側が失敗として扱う。
fn is_busy(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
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

    // [MTG-045][MTG-184][MTG-185]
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

    /// Chrome・Edge・Chromium のキーには chromium.json、Mozilla のキーには firefox.json のフルパスを書く。
    // [MTG-184]
    #[test]
    fn each_browser_key_points_to_its_manifest() {
        let root = crate::test_dir("keys");
        let _cleanup = crate::RemoveDir(root.clone());
        let local = root.join("local");
        let mut registry = MemoryRegistry::default();
        register(&bundled(&root), "0.5.2", &local, &mut registry).unwrap();
        let host = local.join(DATA_DIR).join(HOST_DIR);
        for (vendor, manifest) in [
            (r"Google\Chrome", CHROMIUM_MANIFEST),
            (r"Microsoft\Edge", CHROMIUM_MANIFEST),
            ("Chromium", CHROMIUM_MANIFEST),
            ("Mozilla", FIREFOX_MANIFEST),
        ] {
            let key =
                format!(r"Software\{vendor}\NativeMessagingHosts\dev.kiroscribe.meeting_signals");
            assert_eq!(
                registry.read_default(&key).unwrap(),
                Some(host.join(manifest).display().to_string()),
                "{key}"
            );
        }
    }

    // [MTG-187][MTG-191]
    #[test]
    fn removes_old_versions_and_temps_and_keeps_the_signal_file_on_uninstall() {
        let root = crate::test_dir("uninstall");
        let local = root.join("local");
        let bundled = bundled(&root);
        let mut registry = MemoryRegistry::default();
        let old = local.join(DATA_DIR).join(HOST_DIR).join("0.4.2");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("old.exe"), b"old").unwrap();
        let cleanup = register(&bundled, "0.4.3", &local, &mut registry).unwrap();
        assert_eq!(cleanup.removed, vec!["0.4.2".to_string()]);
        assert!(cleanup.deferred.is_empty());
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

    /// マニフェストは一時ファイルから置き換える。マニフェストもホストも、成功しても失敗しても一時ファイルを残さない。
    // [MTG-186]
    #[test]
    fn registration_leaves_no_temporary_files() {
        let names = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let root = crate::test_dir("manifest-temp");
        let _cleanup = crate::RemoveDir(root.clone());
        fs::create_dir_all(&root).unwrap();
        let path = root.join(CHROMIUM_MANIFEST);
        fs::write(&path, b"old").unwrap();
        write_if_changed(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(names(&root), [CHROMIUM_MANIFEST]);

        // 一時ファイルを書いた後の置き換えだけを失敗させる
        let blocked = root.join("blocked");
        fs::create_dir_all(&blocked).unwrap();
        let parent = blocked.join("..");
        assert!(write_if_changed(&parent, b"new").is_err());
        assert_eq!(names(&root), ["blocked", CHROMIUM_MANIFEST]);
        let source = blocked.join("source.exe");
        fs::write(&source, b"host").unwrap();
        assert!(copy_exe(&source, &parent).is_err());
        assert_eq!(names(&root), ["blocked", CHROMIUM_MANIFEST]);
        let host = blocked.join("host.exe");
        copy_exe(&source, &host).unwrap();
        assert_eq!(names(&blocked), ["host.exe", "source.exe"]);
    }

    #[test]
    fn deletes_the_temp_file_when_replacing_the_host_fails() {
        let root = crate::test_dir("temp");
        let local = root.join("local");
        fs::create_dir_all(&local).unwrap();
        // データのフォルダの位置をファイルにして、フォルダを作れなくする
        fs::write(local.join(DATA_DIR), b"not-a-directory").unwrap();
        let bundled = bundled(&root);
        let mut registry = MemoryRegistry::default();
        let err = register(&bundled, "0.4.3", &local, &mut registry).unwrap_err();
        assert!(err.to_string().contains("ホスト"));
        assert_eq!(registry.writes, 0);
        let _ = fs::remove_dir_all(root);
    }

    // [MTG-187][MTG-189]
    #[test]
    fn a_busy_old_host_is_left_and_removed_on_the_next_cleanup() {
        let root = crate::test_dir("busy-host");
        let host = root.join(DATA_DIR).join(HOST_DIR);
        let current = host.join("0.5.1");
        let old = host.join("0.5.0");
        fs::create_dir_all(&current).unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join(HOST_EXE_NAME), b"running").unwrap();
        fs::write(current.join(HOST_EXE_NAME), b"new").unwrap();

        let first = remove_old_versions_with(&host, "0.5.1", |_path| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        })
        .unwrap();
        assert_eq!(
            first.deferred,
            vec![DeferredHost {
                version: "0.5.0".into(),
                kind: "permissionDenied"
            }]
        );
        assert!(old.exists(), "消せなかった実行ファイルを消している");
        assert!(
            current.join(HOST_EXE_NAME).is_file(),
            "いまの版まで消している"
        );
        assert!(!cleanup_should_log(
            &HostCleanup::default(),
            &HostCleanup::default()
        ));
        assert!(cleanup_should_log(&HostCleanup::default(), &first));
        assert!(
            !cleanup_should_log(&first, &first),
            "同じ消し残しを繰り返して書いている"
        );

        let second =
            remove_old_versions_with(&host, "0.5.1", |path| fs::remove_dir_all(path)).unwrap();
        assert_eq!(second.removed, vec!["0.5.0".to_string()]);
        assert!(second.deferred.is_empty());
        assert!(cleanup_should_log(&first, &second));
        assert!(!old.exists());
        assert!(current.exists());

        // 実行中の共有違反（32）と、アクセス拒否の OS エラー（5）も、あとで消し直す
        assert!(matches!(
            classify_remove_error(&std::io::Error::from_raw_os_error(32)),
            RemoveClass::Deferred("busy")
        ));
        assert!(matches!(
            classify_remove_error(&std::io::Error::from_raw_os_error(5)),
            RemoveClass::Deferred("permissionDenied")
        ));
        assert!(matches!(
            classify_remove_error(&std::io::Error::from_raw_os_error(33)),
            RemoveClass::Deferred("busy")
        ));
        assert!(matches!(
            classify_remove_error(&std::io::Error::new(std::io::ErrorKind::Other, "x")),
            RemoveClass::Failed("other")
        ));
        let _ = fs::remove_dir_all(root);
    }

    /// 使用中で残した版を消し直すときは、別の理由で失敗した版も消し直す。
    // [MTG-190]
    #[test]
    fn a_version_that_failed_for_another_reason_is_tried_again_with_the_busy_one() {
        let root = crate::test_dir("retry-failed");
        let _cleanup = crate::RemoveDir(root.clone());
        for version in ["0.4.9", "0.5.0", "0.5.1"] {
            fs::create_dir_all(root.join(version)).unwrap();
        }
        let first = remove_old_versions_with(&root, "0.5.1", |path| {
            let busy = path.ends_with("0.5.0");
            Err(std::io::Error::from_raw_os_error(if busy {
                32
            } else {
                1392
            }))
        })
        .unwrap();
        let versions = |cleanup: &HostCleanup| {
            let deferred: Vec<_> = cleanup.deferred.iter().map(|v| v.version.clone()).collect();
            let failed: Vec<_> = cleanup.failed.iter().map(|v| v.version.clone()).collect();
            (deferred, failed)
        };
        assert_eq!(
            versions(&first),
            (vec!["0.5.0".to_string()], vec!["0.4.9".to_string()])
        );

        let second = remove_old_versions_with(&root, "0.5.1", |path| fs::remove_dir_all(path));
        assert_eq!(second.unwrap().removed, ["0.4.9", "0.5.0"]);
    }

    /// 前の起動で残した版は、残した理由を問わず、次の起動の登録で消し直す。
    // [MTG-188][MTG-190]
    #[test]
    fn the_next_startup_removes_every_version_left_behind() {
        let root = crate::test_dir("next-startup");
        let _cleanup = crate::RemoveDir(root.clone());
        let local = root.join("local");
        let host = local.join(DATA_DIR).join(HOST_DIR);
        for version in ["0.4.9", "0.5.0"] {
            fs::create_dir_all(host.join(version)).unwrap();
            fs::write(host.join(version).join(HOST_EXE_NAME), b"old").unwrap();
        }
        let left = remove_old_versions_with(&host, "0.5.1", |path| {
            let busy = path.ends_with("0.5.0");
            Err(std::io::Error::from_raw_os_error(if busy {
                32
            } else {
                1392
            }))
        })
        .unwrap();
        assert_eq!((left.deferred.len(), left.failed.len()), (1, 1));
        assert!(host.join("0.4.9").is_dir() && host.join("0.5.0").is_dir());

        let mut registry = MemoryRegistry::default();
        let cleanup = register(&bundled(&root), "0.5.1", &local, &mut registry).unwrap();
        assert_eq!(cleanup.removed, ["0.4.9", "0.5.0"]);
        assert!(cleanup.deferred.is_empty() && cleanup.failed.is_empty());
        assert!(!host.join("0.4.9").exists() && !host.join("0.5.0").exists());
        assert!(host.join("0.5.1").join(HOST_EXE_NAME).is_file());
    }

    // [MTG-187]
    #[test]
    fn cleanup_does_not_ask_to_delete_the_current_version() {
        let root = crate::test_dir("keep-current");
        let host = root.join("host");
        fs::create_dir_all(host.join("0.5.1")).unwrap();
        fs::create_dir_all(host.join("0.5.0")).unwrap();
        let mut asked = Vec::new();
        let cleanup = remove_old_versions_with(&host, "0.5.1", |path| {
            asked.push(path.file_name().unwrap().to_string_lossy().into_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(asked, vec!["0.5.0".to_string()]);
        assert_eq!(cleanup.removed, vec!["0.5.0".to_string()]);
        assert!(host.join("0.5.1").is_dir());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn host_error_log_codes_match_each_operation() {
        let root = crate::test_dir("error-codes");
        let bundled_path = bundled(&root);
        let mut registry = MemoryRegistry::default();

        // 版名の検証
        let err = register(&bundled_path, "../bad", &root, &mut registry).unwrap_err();
        assert_eq!(err.log_codes(), ("validateVersion", "invalidInput"));
        let err = cleanup_old_hosts(&root, "../bad").unwrap_err();
        assert_eq!(err.log_codes(), ("validateVersion", "invalidInput"));

        // 同梱ホスト不在
        let missing_bundled = root.join("missing.exe");
        let err = register(&missing_bundled, "0.5.1", &root, &mut registry).unwrap_err();
        assert_eq!(err.log_codes(), ("locateBundledHost", "notFound"));

        // ホストフォルダ作成失敗
        let blocked_local = root.join("blocked-local");
        fs::create_dir_all(&blocked_local).unwrap();
        fs::write(blocked_local.join(DATA_DIR), b"file").unwrap();
        let err = register(&bundled_path, "0.5.1", &blocked_local, &mut registry).unwrap_err();
        assert_eq!(err.log_codes().0, "createHostDir");

        // ホスト格納先が空パスで親を取れない
        let err = copy_exe(&bundled_path, Path::new("")).unwrap_err();
        assert_eq!(err.log_codes(), ("locateHostDir", "notFound"));

        // 同梱ホストの読み取り失敗 / 既存ホストの読み取り失敗
        let existing_file = root.join("existing.exe");
        fs::write(&existing_file, b"old").unwrap();
        let err = same_bytes(&missing_bundled, &existing_file).unwrap_err();
        assert_eq!(err.log_codes(), ("readBundledHost", "notFound"));
        let err = same_bytes(&bundled_path, &root.join("missing-dest.exe")).unwrap_err();
        assert_eq!(err.log_codes(), ("readHost", "notFound"));

        // ホストのコピー失敗（コピー元が存在しない）
        let err = copy_exe(&missing_bundled, &root.join("new-host.exe")).unwrap_err();
        assert_eq!(err.log_codes(), ("copyHost", "notFound"));

        // マニフェストのフォルダ作成失敗 / 書き込み失敗
        let blocked_manifest_parent = root.join("not-a-dir");
        fs::write(&blocked_manifest_parent, b"file").unwrap();
        let err = write_if_changed(&blocked_manifest_parent.join("m.json"), b"{}").unwrap_err();
        assert_eq!(err.log_codes().0, "createManifestDir");
        let manifest_dir_as_file = root.join("manifest-dir");
        fs::create_dir_all(&manifest_dir_as_file).unwrap();
        let err = write_if_changed(&root.join("bad\0manifest.json"), b"{}").unwrap_err();
        assert_eq!(err.log_codes().0, "writeManifest");

        // ホストのフォルダ読み取り失敗（ファイルに対して read_dir）
        let err =
            remove_old_versions_with(&blocked_manifest_parent, "0.5.1", |_| Ok(())).unwrap_err();
        assert_eq!(err.log_codes().0, "readHostDir");

        // 一時ファイルの削除失敗（ファイルに対して read_dir）
        let err = remove_marked_temps(&blocked_manifest_parent).unwrap_err();
        assert_eq!(err.log_codes().0, "removeTemp");

        // マニフェストの削除失敗（ディレクトリに対して remove_file）
        let err = remove_file_if_present(&manifest_dir_as_file).unwrap_err();
        assert_eq!(err.log_codes().0, "removeManifest");

        // 古い版のホストの削除失敗（存在しないパス）
        let err = remove_dir_best_effort(&root.join("no-such-old-host")).unwrap_err();
        assert_eq!(err.log_codes(), ("removeOldHost", "notFound"));

        // IO エラー分類と文言変更の独立性
        let custom = HostError::with_codes("buildManifest", "invalidData", "別の文言");
        assert_eq!(custom.log_codes(), ("buildManifest", "invalidData"));
        let io_err = crate::failed_op(
            crate::registry::WRITE_REGISTRY,
            "別の文言",
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        );
        assert_eq!(io_err.log_codes(), ("writeRegistry", "permissionDenied"));

        let _ = fs::remove_dir_all(root);
    }
}
