//! 読む対象と、読んだ内容の扱いを決める条件の境界のテスト。

use std::time::{Duration, Instant};

use super::bookmarks;
use super::filter::openable_page_url;
use super::sync::BrowserSync;
use super::{merge_by_url, BrowserKind, PageEntry, ProfileRef, ReadFailure, RETRY_WAIT};
use crate::search::url::is_display_url;

/// フォルダの名前が 1 つの名前でないプロファイルは、選んでも読む対象にしない。
// [IDX-029]
#[test]
fn profiles_outside_the_user_data_folder_are_not_selected() {
    let dir = tempfile::tempdir().unwrap();
    let sync = BrowserSync::spawn(dir.path().join("copy"), Duration::from_secs(3600), || {});
    let profile = |name: &str| ProfileRef {
        browser: BrowserKind::Chrome,
        dir: name.into(),
    };
    sync.select(
        ["Default", "", ".", "..", "../外", "a/b", "a\\b", "C:外"]
            .into_iter()
            .map(profile)
            .collect(),
    );
    assert_eq!(sync.selected(), [profile("Default")]);
}

/// 共有違反とロック違反の番号は、Windows でだけ「書き込み中」にする。
// [IDX-021][IDX-025]
#[test]
fn file_errors_are_classified_by_platform() {
    use std::io::{Error, ErrorKind};
    let failure = |err: Error| ReadFailure::from_io(&err);
    assert_eq!(failure(ErrorKind::NotFound.into()), ReadFailure::Missing);
    assert_eq!(
        failure(ErrorKind::PermissionDenied.into()),
        ReadFailure::Unopenable
    );
    let in_use = if cfg!(windows) {
        ReadFailure::Writing
    } else {
        ReadFailure::Unopenable
    };
    for code in [32, 33] {
        assert_eq!(failure(Error::from_raw_os_error(code)), in_use, "{code}");
    }
}

/// 内容がそろわないブックマークは、間をおいて 3 回まで読む。
// [IDX-021]
#[test]
fn incomplete_bookmarks_are_read_again_after_a_wait() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Bookmarks"), r#"{"roots":{"#).unwrap();
    let start = Instant::now();
    assert_eq!(bookmarks::read(dir.path()), Err(ReadFailure::Writing));
    assert!(start.elapsed() >= RETRY_WAIT * 2, "{:?}", start.elapsed());
}

/// 最後に見た日時が同じ行は、先の行の題名を使う。
// [IDX-022]
#[test]
fn rows_visited_at_the_same_time_keep_the_first_title() {
    let entry = |title: &str, visits| PageEntry {
        url: "https://a.example/".into(),
        title: title.into(),
        folder: String::new(),
        last_visit: 0,
        visits,
    };
    assert_eq!(
        merge_by_url(vec![entry("先の名前", 0), entry("後の名前", 0)]),
        [entry("先の名前", 0)]
    );
}

// [IDX-026][SEC-008]
#[test]
fn a_page_url_up_to_the_length_limit_is_opened() {
    let url = |length: usize| {
        let head = "https://a.example/";
        format!("{head}{}", "a".repeat(length - head.len()))
    };
    assert_eq!(openable_page_url(&url(2048)), Some(url(2048)));
    assert_eq!(openable_page_url(&url(2049)), None);
}

/// ページと違うホスト名の題名は、値を持つ形だけを URL の形にする。
// [IDX-024]
#[test]
fn titles_of_another_host_are_url_shaped_only_with_values() {
    let shaped = |title: &str| is_display_url(title, "https://page.example/");
    assert!(
        shaped("other.example/a ?x=1"),
        "「?」の直後の語に「=」がある"
    );
    assert!(
        !shaped("intranet/page?x"),
        "ホスト名にドットがなく、「=」もない"
    );
}
