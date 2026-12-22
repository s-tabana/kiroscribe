//! 見張りの知らせと再試行で、変更を反映する処理。

use super::*;

// [IDX-009][IDX-010]
#[test]
fn folder_lost_during_a_scan_is_unwatched_on_the_next_change() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    let (_indexer, mut worker, _rx) = queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    assert!(worker.watched.contains_key(&root));
    // 見張り始めたあとの走査で、フォルダが見つからなくなる。
    std::fs::rename(&root, root.with_extension("old")).unwrap();
    assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
    assert!(worker.missing.contains(&root) && worker.watched.contains_key(&root));

    worker.apply_changes(BTreeSet::from([root.join("a.txt")]));

    assert!(!worker.watched.contains_key(&root), "見張りを外す");
    assert!(worker.polled.contains(&root), "戻るまで見直す");
}
