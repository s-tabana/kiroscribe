//! 見つけた Chrome と Edge のプロファイルの一覧（IDX-029・IDX-066）。

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{is_plain_name, BrowserKind, BrowserRoots, ReadFailure};
use crate::search::walk::is_link;

/// 一覧に出さない、ゲスト用とシステム用のプロファイルのフォルダ。
const HIDDEN_DIRS: [&str; 2] = ["Guest Profile", "System Profile"];

/// 見つけたプロファイル。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserProfile {
    pub browser: BrowserKind,
    /// ユーザーデータのフォルダの中の、フォルダの名前
    pub dir: String,
    /// 画面に出す名前（表示名が同じプロファイルには、フォルダの名前を添える）
    pub name: String,
}

/// ブラウザごとの一覧。読めなければ理由を持つ（IDX-025）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserListing {
    pub browser: BrowserKind,
    pub profiles: Vec<BrowserProfile>,
    pub failure: Option<ReadFailure>,
}

/// Chrome と Edge のプロファイルを、`Local State` の `profile.info_cache` から調べる。
pub fn list_profiles(roots: &BrowserRoots) -> Vec<BrowserListing> {
    BrowserKind::ALL
        .into_iter()
        .map(|browser| {
            let listed = roots
                .get(browser)
                .ok_or(ReadFailure::Missing)
                .and_then(|root| list_one(browser, root));
            match listed {
                Ok(profiles) => BrowserListing {
                    browser,
                    profiles,
                    failure: None,
                },
                Err(failure) => BrowserListing {
                    browser,
                    profiles: Vec::new(),
                    failure: Some(failure),
                },
            }
        })
        .collect()
}

fn list_one(browser: BrowserKind, root: &Path) -> Result<Vec<BrowserProfile>, ReadFailure> {
    let bytes = std::fs::read(root.join("Local State")).map_err(|e| ReadFailure::from_io(&e))?;
    let state: Value = serde_json::from_slice(&bytes).map_err(|_| ReadFailure::Unsupported)?;
    let cache = state
        .pointer("/profile/info_cache")
        .and_then(Value::as_object)
        .ok_or(ReadFailure::Unsupported)?;
    let mut profiles: Vec<BrowserProfile> = cache
        .iter()
        .filter(|(dir, info)| {
            is_plain_name(dir)
                && !HIDDEN_DIRS.contains(&dir.as_str())
                && info.get("is_ephemeral").and_then(Value::as_bool) != Some(true)
                // ユーザーデータのフォルダの外を指すリンクは読まない
                && !is_link(&root.join(dir))
        })
        .map(|(dir, info)| {
            let name = info
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(dir);
            BrowserProfile {
                browser,
                dir: dir.clone(),
                name: name.to_string(),
            }
        })
        .collect();
    profiles.sort_by_key(|profile| {
        (
            profile.dir != "Default",
            profile.dir.len(),
            profile.dir.clone(),
        )
    });
    disambiguate(&mut profiles);
    Ok(profiles)
}

/// 表示名が同じプロファイルには、フォルダの名前を添える。
fn disambiguate(profiles: &mut [BrowserProfile]) {
    let mut counts = std::collections::HashMap::new();
    for profile in profiles.iter() {
        *counts.entry(profile.name.clone()).or_insert(0) += 1;
    }
    for profile in profiles {
        if counts[&profile.name] > 1 {
            profile.name = format!("{}（{}）", profile.name, profile.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_state(root: &Path, info_cache: &str) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join("Local State"),
            format!(r#"{{"profile":{{"info_cache":{info_cache}}}}}"#),
        )
        .unwrap();
    }

    fn roots(dir: &Path) -> BrowserRoots {
        BrowserRoots::from_local_app_data(dir)
    }

    // [IDX-066]
    #[test]
    fn profiles_come_from_info_cache_without_guest_system_and_ephemeral_ones() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        write_state(
            roots.chrome.as_deref().unwrap(),
            r#"{
                "Profile 10":{"name":"仕事"},
                "Profile 2":{"name":"仕事","is_ephemeral":false},
                "Default":{"name":"個人"},
                "Profile 3":{"name":""},
                "Profile 4":{"name":"一時","is_ephemeral":true},
                "Guest Profile":{"name":"ゲスト"},
                "System Profile":{"name":"システム"},
                "..":{"name":"外"},
                "../other":{"name":"外"},
                "C:\\Users\\x":{"name":"外"}
            }"#,
        );
        let listing = list_profiles(&roots);
        let chrome = &listing[0];
        assert_eq!(chrome.failure, None);
        assert_eq!(
            chrome
                .profiles
                .iter()
                .map(|p| (p.dir.as_str(), p.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Default", "個人"),
                ("Profile 2", "仕事（Profile 2）"),
                ("Profile 3", "Profile 3"),
                ("Profile 10", "仕事（Profile 10）"),
            ]
        );
        // Edge は入っていない
        assert_eq!(listing[1].browser, BrowserKind::Edge);
        assert_eq!(listing[1].failure, Some(ReadFailure::Missing));
    }

    #[cfg(unix)]
    #[test]
    fn linked_profile_folders_are_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let root = roots.chrome.clone().unwrap();
        write_state(&root, r#"{"Default":{"name":"a"}}"#);
        std::os::unix::fs::symlink(dir.path(), root.join("Default")).unwrap();
        assert!(list_profiles(&roots)[0].profiles.is_empty());
    }

    // [IDX-025]
    #[test]
    fn a_missing_or_broken_local_state_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let failures = |roots: &BrowserRoots| {
            list_profiles(roots)
                .into_iter()
                .map(|l| l.failure)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            failures(&BrowserRoots::default()),
            [Some(ReadFailure::Missing); 2]
        );
        let roots = roots(dir.path());
        let chrome = roots.chrome.clone().unwrap();
        let edge = roots.edge.clone().unwrap();
        std::fs::create_dir_all(chrome.join("Local State")).unwrap();
        std::fs::create_dir_all(&edge).unwrap();
        std::fs::write(edge.join("Local State"), b"{").unwrap();
        assert_eq!(
            failures(&roots),
            [
                Some(ReadFailure::Unopenable),
                Some(ReadFailure::Unsupported)
            ]
        );
        std::fs::write(edge.join("Local State"), br#"{"profile":{}}"#).unwrap();
        assert_eq!(failures(&roots)[1], Some(ReadFailure::Unsupported));
    }
}
