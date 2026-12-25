//! 見張りの知らせと再試行で、変更を反映する処理。

use super::*;
use crate::search::fault::{Fault, Plan};
use std::cell::Cell;
use std::rc::Rc;

// [IDX-009][IDX-010]
#[test]
fn folder_lost_during_a_scan_is_unwatched_on_the_next_change() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    let (_indexer, mut worker, _rx) =
        queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    assert!(worker.watched.contains_key(&root));
    // 見張り始めたあとの走査で、フォルダが見つからなくなる。
    std::fs::rename(&root, root.with_extension("old")).unwrap();
    assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
    assert!(worker.missing.contains(&root) && worker.watched.contains_key(&root));

    worker.apply_changes(BTreeSet::from([root.join("a.txt")]));

    assert!(!worker.watched.contains_key(&root), "見張りを外す");
    assert!(worker.polled.contains(&root), "戻るまで見直す");
}

// [IDX-044][IDX-035]
#[test]
fn counts_are_reported_before_applying_a_change_between_retries() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    std::fs::write(root.join("b.txt"), "初回版").unwrap();
    let (indexer, mut worker, rx) =
        queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    assert!(worker.defer_file_writes(&root, &[root.join("a.txt"), root.join("b.txt")]));
    worker.emit_file_counts(1, true);
    assert_eq!(indexer.status().files, 0);
    // 同じフォルダの再試行が続く間の通知は、間引かれる。
    worker.last_emit = Instant::now() + Duration::from_secs(60);
    worker.last_file_retry -= worker.intervals.purge_retry;
    let (reader, checked) = (indexer.clone(), root.clone());
    ON_WALK.set(Some((
        root.clone(),
        Box::new(move || check_notified_count(&reader, &checked, 1)),
    )));

    // 1 件目の再試行のあと、消えた一時ファイルの知らせを反映して、一覧を取り直す。
    indexer
        .inner
        .tx
        .send(Message::Changed(root.join("~$a.txt")))
        .unwrap();
    indexer.inner.tx.send(Message::TestFlush).unwrap();
    indexer.inner.tx.send(Message::Shutdown).unwrap();
    worker.run(rx);

    assert!(ON_WALK.take().is_none());
}

// [IDX-044][IDX-062][IDX-035]
#[test]
fn counts_are_reported_before_rescanning_a_full_folder_after_a_retried_removal() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    let [updated, removed, waiting] = ["a.txt", "b.txt", "c.txt"].map(|name| root.join(name));
    std::fs::write(&removed, "初回版").unwrap();
    let (indexer, mut worker, _rx) =
        queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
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
    ON_WALK.set(Some((
        root.clone(),
        Box::new(move || check_notified_count(&reader, &checked, 1)),
    )));
    assert!(worker.retry_file(&root, &removed, 1));

    assert!(ON_WALK.take().is_none());
    check_notified_count(&indexer, &root, 2);
}

/// `root` の一覧を取るたびに数える。
fn count_walks(root: PathBuf, walks: Rc<Cell<usize>>) {
    ON_WALK.set(Some((
        root.clone(),
        Box::new(move || {
            walks.set(walks.get() + 1);
            count_walks(root, walks);
        }),
    )));
}

/// 上限が `limit` 件のフォルダに `total` 件の資料を置いて索引を作り、索引に入った資料を返す。
fn full_folder(
    dir: &Path,
    limit: usize,
    total: usize,
) -> (Indexer, Worker, Receiver<Message>, PathBuf, Vec<PathBuf>) {
    let root = dir.join("資料");
    std::fs::create_dir(&root).unwrap();
    for i in 0..total {
        std::fs::write(root.join(format!("{i:02}.txt")), "予算の資料").unwrap();
    }
    let folders = [SearchFolder::register(&root).unwrap()];
    let (indexer, mut worker, rx) = pending_indexer(&dir.join(INDEX_FILE_FOR_TEST), &folders);
    worker.limits.max_files = limit;
    worker.handle(1, Command::Enable(folders.to_vec()));
    let indexed = indexed_files(&indexer);
    assert_eq!(indexed.len(), limit);
    assert!(indexer.status().folders[0].truncated);
    (indexer, worker, rx, root, indexed)
}

/// 検索に出る資料。
fn indexed_files(indexer: &Indexer) -> Vec<PathBuf> {
    let mut files: Vec<_> = indexer
        .search(&["予算".into()], None, 100)
        .0
        .into_iter()
        .map(|hit| hit.path)
        .collect();
    files.sort();
    files
}

// [IDX-003][IDX-062][IDX-009][IDX-043]
#[test]
fn a_removal_from_a_full_folder_indexes_a_remaining_file() {
    for (total, truncated) in [(3, false), (4, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root, indexed) = full_folder(dir.path(), 2, total);
        std::fs::remove_file(&indexed[0]).unwrap();
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        let reader = indexer.clone();
        // 一覧を取り直す前に、消した件数を知らせる。
        ON_WALK.set(Some((
            root,
            Box::new(move || assert_eq!(reader.status().files, 1)),
        )));

        worker.apply_changes(BTreeSet::from([indexed[0].clone()]));

        assert!(ON_WALK.take().is_none());
        let files = indexed_files(&indexer);
        assert_eq!(files.len(), 2, "空いた枠に残りの資料を入れる");
        assert!(!files.contains(&indexed[0]));
        let status = indexer.status();
        assert_eq!(
            (status.state, status.files, status.folders[0].truncated),
            (IndexState::Ready, 2, truncated)
        );
    }
}

/// 上限を超えたフォルダの資料を 1 件消し、反映前の件数の取得を失敗させて `apply` で反映する。
fn check_removal_with_a_failed_count(apply: impl FnOnce(&mut Worker, &Path, &Path)) {
    let dir = tempfile::tempdir().unwrap();
    let (indexer, mut worker, _rx, root, indexed) = full_folder(dir.path(), 2, 4);
    std::fs::remove_file(&indexed[0]).unwrap();

    let plan = Plan::new(Fault::Count, 1, 1).run(|| apply(&mut worker, &root, &indexed[0]));

    assert_eq!(plan.failed, ["count_folder_excluding"]);
    let files = indexed_files(&indexer);
    assert_eq!(files.len(), 2, "空いた枠に残りの資料を入れる");
    assert!(!files.contains(&indexed[0]));
}

// [IDX-062][IDX-009]
#[test]
fn a_removal_indexes_a_remaining_file_when_the_count_fails() {
    check_removal_with_a_failed_count(|worker, _root, removed| {
        worker.apply_changes(BTreeSet::from([removed.to_path_buf()]));
    });
}

// [IDX-062]
#[test]
fn a_retried_removal_indexes_a_remaining_file_when_the_count_fails() {
    check_removal_with_a_failed_count(|worker, root, removed| {
        assert!(worker.defer_file_writes(root, &[removed.to_path_buf()]));
        worker.retry_file(root, removed, 1);
    });
}

// [IDX-062][IDX-009]
#[test]
fn many_removals_from_a_full_folder_list_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let (indexer, worker, rx, root, indexed) = full_folder(dir.path(), 4, 10);
    let walks = Rc::new(Cell::new(0));
    count_walks(root, walks.clone());
    // 続けて届いた知らせは、まとめて 1 回で反映する。
    for file in &indexed[..3] {
        std::fs::remove_file(file).unwrap();
        indexer
            .inner
            .tx
            .send(Message::Changed(file.clone()))
            .unwrap();
    }
    indexer.inner.tx.send(Message::TestFlush).unwrap();
    indexer.inner.tx.send(Message::Shutdown).unwrap();

    worker.run(rx);

    ON_WALK.take();
    assert_eq!(walks.get(), 1);
    let files = indexed_files(&indexer);
    assert_eq!(files.len(), 4);
    assert!(indexed[..3].iter().all(|file| !files.contains(file)));
}

// [IDX-062][IDX-009]
#[test]
fn a_full_folder_is_not_listed_while_its_file_count_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (indexer, mut worker, _rx, root, indexed) = full_folder(dir.path(), 2, 3);
    let walks = Rc::new(Cell::new(0));
    count_walks(root.clone(), walks.clone());
    std::fs::write(&indexed[0], "予算の資料の追記").unwrap();
    worker.apply_changes(BTreeSet::from([indexed[0].clone()]));
    let renamed = root.join("renamed.txt");
    std::fs::rename(&indexed[1], &renamed).unwrap();

    worker.apply_changes(BTreeSet::from([indexed[1].clone(), renamed.clone()]));

    ON_WALK.take();
    assert_eq!(walks.get(), 0);
    assert_eq!(indexed_files(&indexer), [indexed[0].clone(), renamed]);
}
