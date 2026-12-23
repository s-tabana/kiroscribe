//! ページを検索しない条件のテスト。

use super::*;
use crate::search::store::{remove_index_files, resume_search, suspend_search};

/// 消去待ちの索引と、索引のファイルを消す前に開いた接続からは、ページを検索しない。
// [IDX-028]
#[test]
fn pages_are_not_searched_while_suspended_or_after_the_index_files_were_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(INDEX_FILE);
    let index = SearchIndex::open(&path).unwrap();
    index
        .replace_pages(
            "chrome:Default",
            PageKind::History,
            &[page("https://a.example/", "経費", "", 1, 1)],
        )
        .unwrap();
    let found = || search(&index, &["経費"], &["chrome:Default"]).len();
    assert_eq!(found(), 1);
    suspend_search(&path).unwrap();
    assert_eq!(found(), 0, "消去待ち");
    resume_search(&path).unwrap();
    assert_eq!(found(), 1);
    // Windows では、開いている接続があるとファイルは消せないことがある（世代は進む）
    let _ = remove_index_files(&path);
    assert_eq!(found(), 0, "消す前に開いた接続");
}

/// 空白だけの検索語は、検索語がないものとして、何も返さない。
// [IDX-024]
#[test]
fn blank_terms_find_nothing() {
    let index = SearchIndex::open_in_memory().unwrap();
    index
        .replace_pages(
            "chrome:Default",
            PageKind::History,
            &[page("https://a.example/", "経費", "", 1, 1)],
        )
        .unwrap();
    for blank in [&[][..], &["", " 　"][..]] {
        assert!(
            search(&index, blank, &["chrome:Default"]).is_empty(),
            "{blank:?}"
        );
    }
}
