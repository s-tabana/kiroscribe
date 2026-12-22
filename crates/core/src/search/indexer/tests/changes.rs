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

// [IDX-001][IDX-035]
#[test]
fn counts_are_reported_before_applying_a_change_between_retries() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    std::fs::write(root.join("b.txt"), "初回版").unwrap();
    let (indexer, mut worker, rx) = queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    assert!(worker.defer_file_writes(&root, &[root.join("a.txt"), root.join("b.txt")]));
    worker.emit_file_counts(1, true);
    assert_eq!(indexer.status().files, 0);
    // 同じフォルダの再試行が続く間の通知は、間引かれる。
    worker.last_emit = Instant::now() + Duration::from_secs(60);
    worker.last_file_retry -= worker.intervals.purge_retry;
    let (reader, checked) = (indexer.clone(), root.clone());
    ON_WALK.set(Some((root.clone(), Box::new(move || check_notified_count(&reader, &checked, 1)))));

    // 1 件目の再試行のあと、消えた一時ファイルの知らせを反映して、一覧を取り直す。
    indexer.inner.tx.send(Message::Changed(root.join("~$a.txt"))).unwrap();
    indexer.inner.tx.send(Message::TestFlush).unwrap();
    indexer.inner.tx.send(Message::Shutdown).unwrap();
    worker.run(rx);

    assert!(ON_WALK.take().is_none());
}

// [IDX-001][IDX-003][IDX-035]
#[test]
fn counts_are_reported_before_rescanning_a_full_folder_after_a_retried_removal() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    let [updated, removed, waiting] = ["a.txt", "b.txt", "c.txt"].map(|name| root.join(name));
    std::fs::write(&removed, "初回版").unwrap();
    let (indexer, mut worker, _rx) = queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    worker.limits.max_files = 2;
    std::fs::write(&waiting, "初回版").unwrap();
    worker.apply_changes(BTreeSet::from([waiting]));
    assert!(indexer.status().folders[0].truncated);
    assert!(worker.defer_file_writes(&root, &[updated.clone(), removed.clone()]));
    worker.emit_file_counts(1, true);
    assert_eq!(indexer.status().files, 0);

    assert!(!worker.retry_file(&root, &updated, 1));
    assert_eq!(indexer.status().files, 0);
    std::fs::remove_file(&removed).unwrap();
    let (reader, checked) = (indexer.clone(), root.clone());
    ON_WALK.set(Some((root.clone(), Box::new(move || check_notified_count(&reader, &checked, 1)))));
    assert!(worker.retry_file(&root, &removed, 1));

    assert!(ON_WALK.take().is_none());
    check_notified_count(&indexer, &root, 2);
}
