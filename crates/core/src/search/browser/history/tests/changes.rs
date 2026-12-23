//! 履歴の写しを作り直す条件と、写し始めない条件のテスト。

use std::time::Instant;

use super::*;

/// 読み取り元の状態には、`History` の変更カウンターを含める（大きさが同じ書き込みも分かる）。
// [IDX-021]
#[test]
fn a_write_of_the_same_size_changes_the_state_of_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("Default");
    let conn = write_history(&profile, &[("https://a.example/", "title-0", NOW, 1)]);
    let before = stamp(&profile).unwrap();
    conn.execute("UPDATE urls SET title = 'title-1'", [])
        .unwrap();
    let after = stamp(&profile).unwrap();
    assert_eq!(after.sizes, before.sizes);
    assert!(after != before);
}

/// 写し直すときは、間をおく。
// [IDX-021]
#[test]
fn a_history_is_copied_again_after_a_wait() {
    let dir = tempfile::tempdir().unwrap();
    let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
    std::fs::create_dir_all(&profile).unwrap();
    // 作成の途中の空のファイルは、写し直す
    std::fs::write(profile.join("History"), b"").unwrap();
    let mut copies = Vec::new();
    let result = read_with(&profile, &work, NOW, || copies.push(Instant::now()), |_| {});
    assert_eq!((result, copies.len()), (Err(ReadFailure::Writing), 3));
    for pair in copies.windows(2) {
        assert!(pair[1] - pair[0] >= RETRY_WAIT, "{:?}", pair[1] - pair[0]);
    }
}

/// 付随ファイルの状態を確かめられないときは、`History` を写し始めない。
// [IDX-021][IDX-025]
#[cfg(unix)]
#[test]
fn a_history_is_not_copied_when_a_side_file_cannot_be_checked() {
    let dir = tempfile::tempdir().unwrap();
    let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
    drop(write_history(&profile, &[]));
    // 自分を指すリンクは、状態を調べられない
    std::os::unix::fs::symlink("History-journal", profile.join("History-journal")).unwrap();
    let mut copies = 0;
    let result = read_with(&profile, &work, NOW, || copies += 1, |_| {});
    assert_eq!((result, copies), (Err(ReadFailure::Unopenable), 0));
}
