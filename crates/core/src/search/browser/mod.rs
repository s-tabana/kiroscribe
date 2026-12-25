//! Chrome と Edge の履歴とブックマーク（仕様は docs/spec/idx.md の「ブラウザの履歴とブックマーク」）。
//!
//! ブラウザのファイルは読むだけで、変えない。ページの本文は読まない。
//!
//! - [`profiles`]: 見つけたプロファイルの一覧（`Local State`）
//! - [`history`]: 履歴（`History` をアプリのデータのフォルダへ写してから読む）
//! - [`bookmarks`]: ブックマーク（`Bookmarks` と `AccountBookmarks`）
//! - [`filter`]: 索引に入れる URL の条件
//! - `sync`: 読み直しのスレッド

pub mod bookmarks;
#[cfg(test)]
mod boundary_tests;
pub mod filter;
pub mod history;
pub mod profiles;
pub(crate) mod sync;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::settings::Settings;

/// ファイルを読み直すまで待つ時間。
const RETRY_WAIT: Duration = Duration::from_millis(200);

/// 対象のブラウザ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserKind {
    Chrome,
    Edge,
}

impl BrowserKind {
    pub const ALL: [BrowserKind; 2] = [BrowserKind::Chrome, BrowserKind::Edge];

    /// 索引の行で、プロファイルを区別する名前に使う。
    fn key(self) -> &'static str {
        match self {
            BrowserKind::Chrome => "chrome",
            BrowserKind::Edge => "edge",
        }
    }
}

/// 利用者が選んだプロファイル（保存する設定）。表示名は変わることがあるので、フォルダの名前で指す。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRef {
    pub browser: BrowserKind,
    pub dir: String,
}

impl ProfileRef {
    /// 索引の行で、プロファイルを区別する値。
    pub(crate) fn key(&self) -> String {
        format!("{}:{}", self.browser.key(), self.dir)
    }

    /// フォルダの名前が、ユーザーデータのフォルダの直下を指す 1 つの名前か。
    pub(crate) fn has_plain_dir(&self) -> bool {
        is_plain_name(&self.dir)
    }
}

/// パスの区切りや `..` を含まない、1 つのフォルダの名前か。
fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}

/// ブラウザごとのユーザーデータのフォルダ（`User Data`）。指定のないブラウザは読まない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserRoots {
    pub chrome: Option<PathBuf>,
    pub edge: Option<PathBuf>,
}

impl BrowserRoots {
    /// `%LOCALAPPDATA%` の下の、既定の場所。
    pub fn from_local_app_data(local_app_data: &Path) -> Self {
        let user_data = |vendor: &str, product: &str| {
            Some(local_app_data.join(vendor).join(product).join("User Data"))
        };
        Self {
            chrome: user_data("Google", "Chrome"),
            edge: user_data("Microsoft", "Edge"),
        }
    }

    pub fn get(&self, browser: BrowserKind) -> Option<&Path> {
        match browser {
            BrowserKind::Chrome => self.chrome.as_deref(),
            BrowserKind::Edge => self.edge.as_deref(),
        }
    }
}

/// 保存した設定で読むプロファイル。相棒とブラウザの両方がオンのときだけ、選んだプロファイルを返す（IDX-023）。
pub fn selected_profiles(settings: &Settings) -> Vec<ProfileRef> {
    if !(settings.companion && settings.companion_browser) {
        return Vec::new();
    }
    let mut profiles = settings.browser_profiles.clone();
    profiles.sort();
    profiles.dedup();
    profiles
}

/// 読めなかった理由（IDX-084）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadFailure {
    /// 見つからない
    Missing,
    /// 開けない
    Unopenable,
    /// 書き込み中（写しの内容がそろわないか、ブラウザがファイルを使っている）。前に読めた内容を残す
    Writing,
    /// 写しを作れない（写し先に書けないなど）。前に読めた内容を残す
    CopyFailed,
    /// 対応していない形式
    Unsupported,
}

impl ReadFailure {
    /// 前に読めた内容を消す理由か（書き込み中と、写しを作れないときは残す）。
    pub fn discards_previous(self) -> bool {
        !matches!(self, ReadFailure::Writing | ReadFailure::CopyFailed)
    }

    /// 読み取り元のファイルを読めなかった理由。
    fn from_io(err: &std::io::Error) -> Self {
        // Windows の共有違反（32）とロック違反（33）は、ほかのプロセスが使っているあいだだけの失敗
        if cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33)) {
            ReadFailure::Writing
        } else if err.kind() == std::io::ErrorKind::NotFound {
            ReadFailure::Missing
        } else {
            ReadFailure::Unopenable
        }
    }
}

/// 索引に入れる 1 ページ（履歴の 1 件か、ブックマークの 1 件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageEntry {
    /// フラグメントを除いた URL
    pub url: String,
    pub title: String,
    /// ブックマークのフォルダの名前（履歴は空）
    pub folder: String,
    /// 最後に見た日時（UNIX ミリ秒。ブックマークは 0）
    pub last_visit: i64,
    /// 見た回数（ブックマークは 0）
    pub visits: i64,
}

/// 同じ URL の行を 1 つにまとめる（フラグメントだけが違う URL は、同じページになる）。
/// 題名とフォルダは、最後に見た行のうち空でないものを使う。
fn merge_by_url(entries: Vec<PageEntry>) -> Vec<PageEntry> {
    let mut merged: std::collections::BTreeMap<String, PageEntry> = Default::default();
    for entry in entries {
        match merged.get_mut(&entry.url) {
            None => {
                merged.insert(entry.url.clone(), entry);
            }
            Some(current) => {
                let newer = entry.last_visit > current.last_visit;
                if !entry.title.is_empty() && (newer || current.title.is_empty()) {
                    current.title = entry.title;
                }
                if current.folder.is_empty() {
                    current.folder = entry.folder;
                }
                current.last_visit = current.last_visit.max(entry.last_visit);
                current.visits = current.visits.saturating_add(entry.visits);
            }
        }
    }
    merged.into_values().collect()
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    // [IDX-023][IDX-079]
    #[test]
    fn profiles_are_read_only_when_companion_and_browser_are_on_and_a_profile_is_selected() {
        let profile = ProfileRef {
            browser: BrowserKind::Chrome,
            dir: "Default".into(),
        };
        let settings = |companion, companion_browser, browser_profiles| Settings {
            companion,
            companion_browser,
            browser_profiles,
            ..Settings::default()
        };
        assert!(selected_profiles(&Settings::default()).is_empty());
        assert_eq!(
            selected_profiles(&settings(true, true, vec![profile.clone()])),
            [profile.clone()]
        );
        assert!(selected_profiles(&settings(false, true, vec![profile.clone()])).is_empty());
        assert!(selected_profiles(&settings(true, false, vec![profile.clone()])).is_empty());
        assert!(selected_profiles(&settings(true, true, Vec::new())).is_empty());
    }

    #[test]
    fn rows_with_the_same_url_become_one_page() {
        let entry = |url: &str, title: &str, last_visit, visits| PageEntry {
            url: url.into(),
            title: title.into(),
            folder: String::new(),
            last_visit,
            visits,
        };
        assert_eq!(
            merge_by_url(vec![
                entry("https://a.example/", "古い", 1, 2),
                entry("https://a.example/", "新しい", 3, 4),
                entry("https://a.example/", "", 5, 1),
            ]),
            [entry("https://a.example/", "新しい", 5, 7)]
        );
    }
}
