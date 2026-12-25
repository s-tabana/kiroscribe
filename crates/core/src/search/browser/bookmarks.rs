//! ブックマーク（IDX-071・IDX-022・IDX-085）。
//!
//! 端末の `Bookmarks` と、アカウントに保存した `AccountBookmarks` を読む。暗号化されたファイルは読まない。

use std::io;
use std::path::Path;

use serde_json::Value;

use super::{filter, merge_by_url, PageEntry, ReadFailure, RETRY_WAIT};

/// 平文のファイルと、同じ内容の暗号化されたファイルの名前。
const FILES: [(&str, &str); 2] = [
    ("Bookmarks", "EncryptedBookmarks2"),
    ("AccountBookmarks", "EncryptedAccountBookmarks2"),
];
/// 内容がそろわないときや、ブラウザがファイルを使っているときに、読む回数。
const ATTEMPTS: usize = 3;

/// 読めた内容。`notice` は、読めたうえで表示する理由（暗号化されたファイルしかない保存先があるとき）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmarks {
    pub pages: Vec<PageEntry>,
    pub notice: Option<ReadFailure>,
}

/// プロファイルのブックマークを読む。平文のファイルも暗号化されたファイルもなければ、0 件にする。
pub fn read(profile_dir: &Path) -> Result<Bookmarks, ReadFailure> {
    let mut pages = Vec::new();
    let mut notice = None;
    for (plain, encrypted) in FILES {
        match read_file(&profile_dir.join(plain))? {
            Some(found) => pages.extend(found),
            None => {
                if profile_dir.join(encrypted).exists() {
                    notice = Some(ReadFailure::Unsupported);
                }
            }
        }
    }
    // プロファイルそのものがないときは、ブックマークがないのではなく、見つからない
    if !profile_dir.is_dir() {
        return Err(ReadFailure::Missing);
    }
    Ok(Bookmarks {
        pages: merge_by_url(pages),
        notice,
    })
}

/// 1 つのファイルを読む。ファイルがなければ None。
fn read_file(path: &Path) -> Result<Option<Vec<PageEntry>>, ReadFailure> {
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RETRY_WAIT);
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => match ReadFailure::from_io(&err) {
                ReadFailure::Writing => continue,
                failure => return Err(failure),
            },
        };
        match serde_json::from_slice(&bytes) {
            Ok(value) => return parse(&value).map(Some),
            // 書き込みの途中で内容がそろっていないときは、読み直す
            Err(err) if err.is_eof() || bytes.is_empty() => {}
            Err(_) => return Err(ReadFailure::Unsupported),
        }
    }
    Err(ReadFailure::Writing)
}

/// `roots` の下のフォルダをたどる。フォルダの名前は、`roots` の直下（ブックマークバーなど）より下のものを持つ。
fn parse(file: &Value) -> Result<Vec<PageEntry>, ReadFailure> {
    if file.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(ReadFailure::Unsupported);
    }
    let roots = file
        .get("roots")
        .and_then(Value::as_object)
        .ok_or(ReadFailure::Unsupported)?;
    let mut pages = Vec::new();
    let mut pending: Vec<(&Value, String)> = Vec::new();
    for root in roots.values() {
        push_children(&mut pending, root, "");
    }
    while let Some((node, folder)) = pending.pop() {
        let name = node.get("name").and_then(Value::as_str).unwrap_or_default();
        match node.get("type").and_then(Value::as_str) {
            Some("url") => {
                let url = node.get("url").and_then(Value::as_str);
                if let Some(url) = url.and_then(filter::admit) {
                    pages.push(PageEntry {
                        url,
                        title: name.trim().to_string(),
                        folder,
                        last_visit: 0,
                        visits: 0,
                    });
                }
            }
            Some("folder") => {
                let folder = match (folder.as_str(), name.trim()) {
                    (_, "") => folder,
                    ("", name) => name.to_string(),
                    (parent, name) => format!("{parent} / {name}"),
                };
                push_children(&mut pending, node, &folder);
            }
            _ => {}
        }
    }
    Ok(pages)
}

fn push_children<'a>(pending: &mut Vec<(&'a Value, String)>, node: &'a Value, folder: &str) {
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        pending.extend(
            children
                .iter()
                .rev()
                .map(|child| (child, folder.to_string())),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Chrome のブックマークと同じ形の、架空のファイルを作る。`bar` はブックマークバーの中身（JSON の配列）。
    pub(crate) fn write_bookmarks(path: &Path, bar: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                r#"{{"checksum":"x","roots":{{
                    "bookmark_bar":{{"type":"folder","name":"ブックマーク バー","children":{bar}}},
                    "other":{{"type":"folder","name":"その他","children":[]}},
                    "synced":{{"type":"folder","name":"モバイル","children":[]}}
                }},"version":1}}"#
            ),
        )
        .unwrap();
    }

    fn summary(bookmarks: &Bookmarks) -> Vec<(&str, &str, &str)> {
        bookmarks
            .pages
            .iter()
            .map(|p| (p.url.as_str(), p.title.as_str(), p.folder.as_str()))
            .collect()
    }

    // [IDX-071][IDX-022][IDX-072][IDX-075]
    #[test]
    fn local_and_account_bookmarks_are_read_with_their_folders() {
        let dir = tempfile::tempdir().unwrap();
        write_bookmarks(
            &dir.path().join("Bookmarks"),
            r#"[
                {"type":"url","name":"直下","url":"https://a.example/#x"},
                {"type":"folder","name":"経理","children":[
                    {"type":"folder","name":"申請","children":[
                        {"type":"url","name":"経費の申請","url":"http://intranet/expense"}
                    ]},
                    {"type":"url","name":"認証","url":"https://a.example/?key=EXAMPLE"},
                    {"type":"url","name":"検索","url":"https://www.google.com/search?q=a"},
                    {"type":"url","name":"設定","url":"chrome://settings"}
                ]}
            ]"#,
        );
        write_bookmarks(
            &dir.path().join("AccountBookmarks"),
            r#"[{"type":"url","name":"アカウント","url":"https://account.example/"}]"#,
        );
        let read = read(dir.path()).unwrap();
        assert_eq!(read.notice, None);
        assert_eq!(
            summary(&read),
            [
                ("http://intranet/expense", "経費の申請", "経理 / 申請"),
                ("https://a.example/", "直下", ""),
                ("https://account.example/", "アカウント", ""),
            ]
        );
    }

    // [IDX-071][IDX-085]
    #[test]
    fn encrypted_files_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        // ブックマークがないプロファイルは、理由を出さずに 0 件
        assert_eq!(
            read(dir.path()),
            Ok(Bookmarks {
                pages: Vec::new(),
                notice: None
            })
        );
        std::fs::write(dir.path().join("EncryptedBookmarks2"), b"encrypted").unwrap();
        assert_eq!(
            read(dir.path()),
            Ok(Bookmarks {
                pages: Vec::new(),
                notice: Some(ReadFailure::Unsupported)
            })
        );
        // 平文のファイルがあれば読む
        write_bookmarks(
            &dir.path().join("Bookmarks"),
            r#"[{"type":"url","name":"a","url":"https://a.example/"}]"#,
        );
        let found = read(dir.path()).unwrap();
        assert_eq!((found.pages.len(), found.notice), (1, None));
        std::fs::write(dir.path().join("EncryptedAccountBookmarks2"), b"encrypted").unwrap();
        let found = read(dir.path()).unwrap();
        assert_eq!(
            (found.pages.len(), found.notice),
            (1, Some(ReadFailure::Unsupported))
        );
    }

    #[test]
    fn unreadable_bookmarks_are_classified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Bookmarks");
        assert_eq!(read(&dir.path().join("ない")), Err(ReadFailure::Missing));
        for (content, failure) in [
            (r#"{"roots":{"#, ReadFailure::Writing),
            ("", ReadFailure::Writing),
            ("abc", ReadFailure::Unsupported),
            (r#"{"version":2,"roots":{}}"#, ReadFailure::Unsupported),
            (r#"{"version":1}"#, ReadFailure::Unsupported),
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(read(dir.path()), Err(failure), "{content}");
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(read(dir.path()), Err(ReadFailure::Unopenable));
    }
}
