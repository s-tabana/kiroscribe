//! 同じ操作を正常時と障害時に実行し、自動再試行後の検索と表示を比較する。

use super::*;
use crate::search::fault::{Fault, Plan};
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Initial,
    Add,
    Remove,
    Rebuild,
    Change,
    Rescan,
    DeleteNote,
}

#[derive(Debug, PartialEq, Eq)]
struct ResultSet {
    files: Vec<Hit>,
    notes: Vec<NoteHit>,
    status: IndexStatus,
    stored_files: usize,
    stored_notes: Vec<String>,
}

fn observe(dir: &Path, indexer: &Indexer) -> ResultSet {
    let path = &indexer.inner.index_path;
    assert!(!is_search_suspended(path) && !erase_marker(path).exists());
    {
        let shared = indexer.inner.shared.lock().unwrap();
        assert!(shared.hidden_folders.is_empty() && shared.file_retry.is_empty());
        assert!(shared.verified_files.is_empty());
        assert!(!shared.notes_stale && shared.unsynced_notes.is_empty());
    }
    let index = SearchIndex::open_existing(path).unwrap();
    let (mut files, mut notes) = indexer.search(&["記録".into()], None, 10);
    let mut status = indexer.status();
    assert!(status.updated_at.is_some());
    // 試行ごとに異なる一時ディレクトリを除く。
    for hit in &mut files {
        hit.path = hit.path.strip_prefix(dir).unwrap().into();
        hit.folder = hit.folder.strip_prefix(dir).unwrap().into();
    }
    for row in &mut status.folders {
        row.path = Path::new(&row.path)
            .strip_prefix(dir)
            .unwrap()
            .to_str()
            .unwrap()
            .into();
    }
    // [IDX-014] 検索順位を保ち、同順位で隣り合う結果だけ順不同で比べる。
    let rank = |hit: &Hit| (hit.matched_terms, hit.named, hit.modified);
    for tied in files.chunk_by_mut(|a, b| rank(a) == rank(b)) {
        tied.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let rank = |hit: &NoteHit| (hit.matched_terms, hit.in_title, hit.created_at);
    for tied in notes.chunk_by_mut(|a, b| rank(a) == rank(b)) {
        tied.sort_by(|a, b| a.note_id.cmp(&b.note_id));
    }
    let mut stored_notes = index.note_ids().unwrap();
    stored_notes.sort();
    ResultSet {
        files,
        notes,
        status,
        stored_files: index.count().unwrap(),
        stored_notes,
    }
}

fn check_unrelated(indexer: &Indexer) {
    let (files, notes) = indexer.search(&["固定".into()], None, 10);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name, "keep.txt");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note_id, "keep");
}

// 再試行の間隔を短縮する。各回に 1 件ずつ処理する資料 3 件とノート 2 件、
// 連続 2 回の失敗とフォルダの再登録を含め、12 回で打ち切る。
// フォルダの定期確認は、経過時間で動くと `Root::open` の呼び出しの回数が処理の速さで変わるため、
// 見つからないフォルダがある回だけ実行する。
fn retry(
    indexer: &Indexer,
    mut worker: Worker,
    rx: Receiver<Message>,
    check_during: bool,
    follow_up: Option<FollowUp>,
) {
    worker.intervals.purge_retry = Duration::ZERO;
    worker.intervals.root_check = Duration::MAX;
    for _ in 0..12 {
        let reader = indexer.clone();
        let step = move |worker: &mut Worker| {
            // [IDX-027] 索引全体を消したときだけ、固定ノートの再登録を待つ。
            let reset = Plan::failed_at("folders") || Plan::failed_at("unbind");
            if check_during
                && !(reset && (worker.suspended || worker.note_queue.iter().any(|id| id == "keep")))
            {
                check_unrelated(&reader);
            }
            worker.intervals.root_check = if worker.missing.is_empty() {
                Duration::MAX
            } else {
                Duration::ZERO
            };
        };
        indexer
            .inner
            .tx
            .send(Message::TestStep(Box::new(step)))
            .unwrap();
    }
    indexer
        .inner
        .tx
        .send(Message::TestInspect(Box::new(|worker| {
            assert!(worker.scan_retry.is_empty() && !worker.count_retry);
        })))
        .unwrap();
    if let Some(follow_up) = follow_up {
        let reader = indexer.clone();
        let step = move |worker: &mut Worker| {
            worker.intervals.root_check = Duration::MAX;
            follow_up(&reader, worker);
        };
        indexer
            .inner
            .tx
            .send(Message::TestStep(Box::new(step)))
            .unwrap();
    }
    indexer.inner.tx.send(Message::Shutdown).unwrap();
    worker.run(rx);
}

type FollowUp = Box<dyn FnOnce(&Indexer, &mut Worker) + Send>;

// 操作前の更新時刻を過去に固定し、同じミリ秒に処理が終わっても更新を判別する。
const PREVIOUS: i64 = 1_600_000_000_000;

fn write_file(path: &Path, body: &str, seconds: u64) {
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(body.as_bytes()).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

fn run(op: Operation, plan: Plan, follow_up: Option<FollowUp>) -> (ResultSet, Plan) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    let other = dir.path().join("other");
    let file = root.join("report.txt");
    let obsolete = root.join("old.txt");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    write_file(&file, "記録 初版", 1_700_000_000);
    write_file(&obsolete, "記録 旧資料", 1_600_000_000);
    write_file(&other.join("keep.txt"), "固定 記録", 1_800_000_000);
    let folders = [&other, &root].map(|p| SearchFolder::register(p).unwrap());
    let before = if op == Operation::Add {
        &folders[..1]
    } else {
        &folders[..]
    };
    let path = dir.path().join(INDEX_FILE_FOR_TEST);
    let (indexer, mut worker, rx) = pending_indexer(&path, before);
    // 進捗の通知は経過時間で間引かれ、間引かれなかった回の分だけ件数の集計が増える。
    // 処理の速さで集計の回数が変わらないよう、強制しない通知はすべて間引く。
    worker.intervals.emit = Duration::MAX;
    let source = MemoryNotes::with(vec![
        note_doc("keep", "固定 記録"),
        note_doc("remove", "記録 旧ノート"),
    ]);
    indexer.set_note_source(source.clone());
    if op != Operation::Initial {
        Plan::normal().run(|| worker.handle(1, Command::Enable(before.to_vec())));
        worker.reset_notes(indexer.set_notes(true));
        assert!(matches!(rx.try_recv(), Ok(Message::ResetNotes(_))));
        worker.load_next_note();
        worker.load_next_note();
        check_unrelated(&indexer);
        let mut shared = indexer.inner.shared.lock().unwrap();
        assert!(shared.status.updated_at.is_some());
        shared.status.updated_at = Some(PREVIOUS);
    }
    let check_during = !matches!(op, Operation::Initial | Operation::Rebuild);
    let plan = plan.run(|| {
        match op {
            Operation::Initial => {
                indexer.enable(folders.to_vec());
                process_command(&mut worker, &rx);
                indexer.set_notes(true);
            }
            Operation::Add | Operation::Remove => {
                indexer.set_folders(if op == Operation::Add {
                    folders.to_vec()
                } else {
                    folders[..1].to_vec()
                });
                process_command(&mut worker, &rx);
            }
            Operation::Rebuild => {
                let pending = indexer.rebuild().unwrap();
                assert_eq!(pending.files, 0);
                assert!(pending.folders.iter().all(|row| row.files == 0));
                indexer.set_notes(true);
                let reader = indexer.clone();
                worker.on_status = Arc::new(move |status| {
                    if status.state == IndexState::Ready && status.files > 0 {
                        assert!(!reader.search(&["記録".into()], None, 10).0.is_empty());
                    }
                });
                process_command(&mut worker, &rx);
            }
            Operation::Change | Operation::Rescan => {
                write_file(&file, "記録 改訂第二版", 1_900_000_000);
                std::fs::remove_file(&obsolete).unwrap();
                let changes = if op == Operation::Change {
                    BTreeSet::from([file, obsolete])
                } else {
                    BTreeSet::from([root])
                };
                worker.apply_changes(changes);
            }
            Operation::DeleteNote => {
                source
                    .notes
                    .lock()
                    .unwrap()
                    .retain(|n| n.note_id != "remove");
                indexer.note_removed("remove");
                let Message::RemoveNote(id) = rx.try_recv().unwrap() else {
                    panic!()
                };
                worker.remove_note(id);
            }
        }
        retry(&indexer, worker, rx, check_during, follow_up);
    });
    check_unrelated(&indexer);
    (observe(dir.path(), &indexer), plan)
}

// 先のフォルダを読み込んでいる間に次のフォルダの資料が更新され、登録時にロックされる。
fn change_during_scan() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let (indexer, mut worker, rx) =
        pending_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
    worker.intervals.emit = Duration::MAX;
    let next = PathBuf::from(&folders[1].path);
    let observer = indexer.clone();
    ON_CONTENT_READ.set(Some(Box::new(move || {
        std::fs::write(next.join("a.txt"), "改訂版").unwrap();
        ON_OPEN.set(Some((
            next,
            Box::new(move || {
                assert_eq!(observer.status().folders[0].files, 1);
            }),
        )));
    })));
    let plan = Plan::new(Fault::Locked, 3, 1).run(|| {
        worker.handle(1, Command::Enable(folders[..2].to_vec()));
        assert!(ON_CONTENT_READ.take().is_none() && ON_OPEN.take().is_none());
        retry(&indexer, worker, rx, false, None);
    });
    assert_eq!(plan.failed, ["rebind"]);
    assert_eq!(indexer.search(&["改訂版".into()], None, 10).0.len(), 1);
    assert_eq!(indexer.status().files, 2);
}

// 各開始位置で、最初の失敗と、その直後に失敗する処理を照合する。
// 一覧や件数の最後の読み取りが失敗した場合は、自動再試行も対象にする。
fn sites(op: Operation, fault: Fault) -> Vec<(&'static str, Option<&'static str>)> {
    use Operation::*;
    let pair = |a, b| (a, Some(b));
    let locked = fault == Fault::Locked;
    match fault {
        Fault::Locked | Fault::Full | Fault::ReadOnly => match op {
            Initial => {
                let next = if locked { "clear_notes" } else { "rebind" };
                vec![
                    pair("rebind", next),
                    pair("upsert", next),
                    pair("rebind", "clear_notes"),
                    pair("upsert", "clear_notes"),
                    pair("upsert", "clear_notes"),
                    pair("clear_notes", "clear_notes"),
                    pair("upsert_note", "upsert_note"),
                    pair("upsert_note", "upsert_note"),
                ]
            }
            Add => vec![
                pair("rebind", "rebind"),
                pair("upsert", "upsert"),
                pair("upsert", "upsert"),
            ],
            Remove => vec![pair("remove_folder", "unbind")],
            Rebuild => vec![
                pair("clear", "rebind"),
                pair("rebind", if locked { "clear_notes" } else { "rebind" }),
                pair("clear_notes", "upsert"),
                pair("upsert_note", "upsert"),
                pair("upsert", if locked { "upsert_note" } else { "rebind" }),
                pair("rebind", "upsert_note"),
                pair("upsert_note", "upsert"),
                pair("upsert", "upsert"),
                pair("upsert", "upsert"),
            ],
            Change | Rescan => vec![pair("remove_paths", "upsert"), pair("upsert", "upsert")],
            DeleteNote => vec![pair("remove_note", "remove_note")],
        },
        Fault::Read => {
            let binding = pair("binding", "stored_rows");
            let rows = pair("stored_rows", "known_files");
            let files = pair("known_files", "known_files");
            let folders = pair("folders", "binding");

            match op {
                Initial => vec![
                    pair("open", "open"),
                    folders,
                    binding,
                    rows,
                    files,
                    binding,
                    rows,
                    files,
                ],
                Add => vec![folders, binding, binding, files, binding, rows, files],
                Remove => vec![
                    folders,
                    binding,
                    pair("stored_rows", "binding"),
                    binding,
                    files,
                ],
                Rebuild => vec![binding, rows, files, binding, rows, files],
                Change => vec![
                    pair("binding", "binding"),
                    pair("contains", "binding"),
                    ("stamp", None),
                ],
                Rescan => vec![binding, files],
                DeleteNote => vec![],
            }
        }
        Fault::Count => {
            let calls = match op {
                Initial | Rebuild => 12,
                Add => 10,
                Remove => 3,
                Change => 4,
                Rescan => 6,
                DeleteNote => 0,
            };
            let count = "count_folder_excluding";
            vec![pair(count, count); calls]
        }
        Fault::OpenFolder => {
            let calls = match op {
                Initial | Add | Rebuild => 4,
                Remove | Rescan => 2,
                Change => 1,
                DeleteNote => 0,
            };
            vec![pair("Root::open", "Root::open"); calls]
        }
    }
}

fn compare(op: Operation, plan: &Plan, actual: &ResultSet, expected: &ResultSet) {
    let (a, b) = (&actual.status, &expected.status);
    let before = (op != Operation::Initial).then_some(PREVIOUS);
    let context = format!("{op:?} {plan:?}");
    assert_eq!(
        a.updated_at.cmp(&before),
        b.updated_at.cmp(&before),
        "{context}"
    );
    assert_eq!(
        (&actual.notes, &actual.stored_notes),
        (&expected.notes, &expected.stored_notes),
        "{context}"
    );
    assert_eq!(actual.stored_files, actual.files.len(), "{context}");
    assert_eq!(actual.files, expected.files, "{context}");
    assert_eq!(actual.stored_files, expected.stored_files, "{context}");
    assert_eq!(
        (a.state, a.done, a.total),
        (b.state, b.done, b.total),
        "{context}"
    );
    assert_eq!(a.folders, b.folders, "{context}");
    for row in &a.folders {
        assert_eq!(
            row.files,
            actual
                .files
                .iter()
                .filter(|hit| hit.folder == Path::new(&row.path))
                .count(),
            "{context}"
        );
    }
    assert_eq!(
        a.files,
        a.folders.iter().map(|row| row.files).sum::<usize>(),
        "{context}"
    );
    assert_eq!(a.files, b.files, "{context}");
    assert!(plan.failed_counts.is_empty(), "{context}");
}

fn sweep(fault: Fault, baselines: &[(Operation, ResultSet)]) -> usize {
    let mut runs = 0;
    for (op, expected) in baselines {
        let op = *op;
        let sites = sites(op, fault);
        for length in [1, 2] {
            for first in 1.. {
                let (actual, plan) = run(op, Plan::new(fault, first, length), None);
                runs += 1;
                let mut failures = Vec::new();
                if let Some(&(site, next)) = sites.get(first - 1) {
                    failures.push(site);
                    if length == 2 {
                        failures.extend(next);
                    }
                }
                assert_eq!(plan.failed, failures, "{op:?} {plan:?}");
                compare(op, &plan, &actual, expected);
                if plan.failed.is_empty() {
                    assert_eq!(first, plan.calls + 1, "{op:?} {plan:?}");
                    break;
                }
            }
        }
    }
    runs
}

fn elapsed(name: &str, started: Instant) {
    writeln!(
        std::io::stderr(),
        "索引の障害注入テスト {name} {:?}",
        started.elapsed()
    )
    .unwrap();
}

// [IDX-008][IDX-009][IDX-010][IDX-011][IDX-017][IDX-027][IDX-035]
#[test]
fn recovery_after_each_failure() {
    use Operation::*;
    let started = Instant::now();
    change_during_scan();
    let operations = [Initial, Add, Remove, Rebuild, Change, Rescan, DeleteNote];
    let baselines = operations.map(|op| {
        let expected = run(op, Plan::normal(), None).0;
        let time = expected.status.updated_at.unwrap();
        if op == DeleteNote {
            assert_eq!(time, PREVIOUS);
        } else {
            assert!(time > PREVIOUS, "{op:?}");
        }
        (op, expected)
    });

    // 同じ種類の障害は呼び出し順に実行し、種類ごとに独立したスレッドで検証する。
    let faults = [
        Fault::Locked,
        Fault::Full,
        Fault::ReadOnly,
        Fault::Read,
        Fault::OpenFolder,
        Fault::Count,
    ];
    let results = std::thread::scope(|scope| {
        let baselines = &baselines;
        let tests = faults.map(|fault| scope.spawn(move || sweep(fault, baselines)));
        tests.map(|test| test.join().unwrap())
    });
    let runs = results.iter().sum::<usize>();
    elapsed(&format!("{runs} 試行"), started);
}

#[test]
fn count_failure_preserves_previous_count() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let (reader, mut worker, _rx) = queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
    let before = reader.status();
    assert_eq!(before.folders[0].files, 1);
    let plan = Plan::new(Fault::Count, 1, 1).run(|| {
        worker.emit_file_counts(worker.handled_generation, true);
    });
    assert_eq!(plan.failed, ["count_folder_excluding"]);
    assert_eq!(reader.status().folders, before.folders);
    assert_eq!(reader.status().files, before.files);
    assert!(worker.count_retry);
    worker.emit_changed_counts(worker.handled_generation, None);
    assert!(!worker.count_retry);
}

#[test]
fn rescan_retry_reads_current_files() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let (reader, mut worker, rx) = queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
    let root = PathBuf::from(&folders[0].path);
    let plan = Plan::new(Fault::Read, 2, 2).run(|| {
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert!(worker.scan_retry.contains(&root));
        assert_eq!(reader.search(&["初回版".into()], None, 10).0.len(), 3);
        std::fs::remove_file(root.join("a.txt")).unwrap();
        std::fs::write(root.join("b.txt"), "差し替え").unwrap();
        retry(&reader, worker, rx, false, None);
    });
    assert_eq!(plan.failed, ["known_files", "known_files"]);
    assert!(reader
        .inner
        .shared
        .lock()
        .unwrap()
        .verified_files
        .is_empty());
    let hits = reader.search(&["差し替え".into()], None, 10).0;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].file_name, "b.txt");
    assert_eq!(reader.status().folders[0].files, 1);
}

#[test]
fn final_count_recovers_before_next_notification() {
    let started = Instant::now();
    let expected = run(Operation::Initial, Plan::normal(), None).0;
    for first in [11, 12] {
        let counts = (
            expected.status.folders[0].files,
            expected.status.folders[1].files,
        );
        let total = expected.status.files;
        assert_eq!(total, 3);
        let (after, plan) = run(
            Operation::Initial,
            Plan::new(Fault::Count, first, 1),
            Some(Box::new(move |reader, worker| {
                let status = reader.status();
                assert_eq!(reader.search(&["記録".into()], None, 10).0.len(), total);
                assert_eq!(
                    (
                        status.folders[0].files,
                        status.folders[1].files,
                        status.files
                    ),
                    (counts.0, counts.1, total)
                );
                worker.emit(
                    worker.handled_generation,
                    IndexState::Ready,
                    (0, 0),
                    true,
                    None,
                );
            })),
        );
        assert_eq!(plan.failed, ["count_folder_excluding"]);
        assert_eq!(
            (
                after.status.folders[0].files,
                after.status.folders[1].files,
                after.status.files
            ),
            (1, 2, 3)
        );
    }
    elapsed("完了通知", started);
}

#[test]
fn deleted_file_absent_before_next_rescan() {
    let started = Instant::now();
    let expected = run(Operation::Rescan, Plan::normal(), None).0.status;
    let (after, plan) = run(
        Operation::Rescan,
        Plan::new(Fault::Read, 2, 1),
        Some(Box::new(move |reader, worker| {
            let status = reader.status();
            assert!(reader.search(&["旧資料".into()], None, 10).0.is_empty());
            assert_eq!(
                (status.folders[1].files, status.files),
                (expected.folders[1].files, expected.files)
            );
            worker.apply_changes(BTreeSet::from([PathBuf::from(&status.folders[1].path)]));
        })),
    );
    assert_eq!(plan.failed, ["known_files"]);
    assert_eq!(
        after
            .files
            .iter()
            .map(|hit| hit.file_name.as_str())
            .collect::<Vec<_>>(),
        ["report.txt", "keep.txt"]
    );
    assert_eq!(
        (
            after.status.folders[1].files,
            after.status.files,
            after.stored_files
        ),
        (1, 2, 2)
    );
    elapsed("再走査", started);
}

#[test]
fn retried_removal_updates_time_before_next_change() {
    let started = Instant::now();
    let expected = run(Operation::Remove, Plan::normal(), None).0.status;
    let before = Some(PREVIOUS);
    assert!(expected.updated_at > before);
    for fault in [Fault::Locked, Fault::Full, Fault::ReadOnly] {
        let (after, plan) = run(
            Operation::Remove,
            Plan::new(fault, 1, 1),
            Some(Box::new(move |reader, worker| {
                assert_eq!(worker.index.as_ref().unwrap().count().unwrap(), 1);
                assert_eq!(
                    reader.status().updated_at.cmp(&before),
                    expected.updated_at.cmp(&before),
                    "{fault:?}"
                );
                let file = Path::new(&reader.status().folders[0].path).join("keep.txt");
                write_file(&file, "固定 記録 改訂", 1_900_000_000);
                worker.apply_changes(BTreeSet::from([file]));
            })),
        );
        assert_eq!(plan.failed, ["remove_folder"]);
        assert!(after.status.updated_at > Some(PREVIOUS));
        assert_eq!(after.files[0].modified, 1_900_000_000_000);
    }
    elapsed("取り外し", started);
}

// [IDX-035] 一覧を読めなくても、改訂版を反映して未照合の旧資料は検索から外す。
#[test]
fn search_before_rescan_retry() {
    for failures in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let old = root.join("old.txt");
        std::fs::write(&old, "旧資料").unwrap();
        std::fs::write(Path::new(&folders[1].path).join("a.txt"), "固定資料").unwrap();
        let (reader, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let file = root.join("a.txt");
        write_file(&file, "改訂第二版", 1_900_000_000);
        std::fs::remove_file(&old).unwrap();
        let plan = Plan::new(Fault::Read, 2, failures).run(|| {
            worker.apply_changes(BTreeSet::from([root.clone()]));
            let search = |word: &str| reader.search(&[word.into()], None, 10).0;
            assert!(search("初回版").is_empty());
            assert_eq!(search("固定資料").len(), 1);
            assert_eq!(search("改訂第二版")[0].path, file);
            assert!(search("旧資料").is_empty());
            assert_eq!(reader.status().folders[0].files, 1);
            assert_eq!(reader.status().files, 2);
            assert_eq!(worker.scan_retry.contains(&root), failures == 2);
            let index = worker.index.as_ref().unwrap();
            assert!(index.contains(&file).unwrap());
            assert_eq!(index.contains(&old).unwrap(), failures == 2);
            assert!(reader.file_to_open(&file).is_some());
            std::fs::write(&old, "別の資料").unwrap();
            assert!(reader.file_to_open(&old).is_none());
            std::fs::remove_file(&old).unwrap();
            retry(&reader, worker, rx, false, None);
        });
        assert_eq!(plan.failed, vec!["known_files"; failures]);
        assert_eq!(
            SearchIndex::open_existing(&reader.inner.index_path)
                .unwrap()
                .count()
                .unwrap(),
            2
        );
    }
}

// [IDX-008] 取り外しで実際に行を削除したときだけ更新時刻が進む。
#[test]
fn removal_time_tracks_deleted_rows() {
    for fault in [Fault::Locked, Fault::Full, Fault::ReadOnly] {
        for (empty, read_failures) in [(true, 0), (true, 1), (false, 0), (false, 1)] {
            let dir = tempfile::tempdir().unwrap();
            let folders = rebuild_folders(dir.path());
            let root = Path::new(&folders[1].path);
            if empty {
                std::fs::remove_file(root.join("a.txt")).unwrap();
            }
            let (reader, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
            reader.inner.shared.lock().unwrap().status.updated_at = Some(PREVIOUS);
            let plan = Plan::new(fault, 1, 1).run(|| {
                reader.set_folders(folders[..1].to_vec());
                process_command(&mut worker, &rx);
            });
            assert_eq!(plan.failed, ["remove_folder"]);
            assert_eq!(reader.status().updated_at, Some(PREVIOUS));
            let index = worker.index.as_ref().unwrap();
            assert_eq!(index.stored_rows(root).unwrap(), usize::from(!empty));
            assert!(index.binding(root).unwrap().is_none());
            let plan = Plan::new(Fault::Read, 1, read_failures)
                .run(|| retry(&reader, worker, rx, false, None));
            assert_eq!(plan.failed, vec!["stored_rows"; read_failures]);
            assert_eq!(
                SearchIndex::open_existing(&reader.inner.index_path)
                    .unwrap()
                    .stored_rows(root)
                    .unwrap(),
                0
            );
            if empty {
                assert_eq!(reader.status().updated_at, Some(PREVIOUS));
            } else {
                assert!(reader.status().updated_at > Some(PREVIOUS));
            }
        }
    }
}

#[test]
fn retry_stops_after_twelve_attempts() {
    let (after, plan) = run(Operation::DeleteNote, Plan::new(Fault::Full, 1, 12), None);
    assert_eq!(plan.failed, vec!["remove_note"; 12]);
    assert_eq!(plan.calls, 13);
    assert_eq!(after.stored_notes, ["keep"]);
    let (after, plan) = run(Operation::DeleteNote, Plan::new(Fault::Full, 1, 13), None);
    assert_eq!(plan.failed, vec!["remove_note"; 13]);
    assert_eq!(plan.calls, 13);
    assert_eq!(after.stored_notes, ["keep", "remove"]);
}

#[test]
fn idle_timeout_follows_pending_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let (_reader, mut worker, _rx) = pending_indexer(&root.join(INDEX_FILE_FOR_TEST), &[]);
    worker.intervals = file_retry_intervals();
    let retry = Duration::from_millis(100);
    assert_eq!(worker.idle_timeout(), Duration::from_secs(3600));
    worker.scan_retry.insert(root.clone());
    assert_eq!(worker.idle_timeout(), retry);
    worker.count_retry = true;
    assert_eq!(worker.idle_timeout(), retry);
    worker.scan_retry.clear();
    assert_eq!(worker.idle_timeout(), retry);
    worker.count_retry = false;

    worker.erasure = Erasure::Pending;
    assert_eq!(worker.idle_timeout(), retry);
    worker.erasure = Erasure::Unknown;
    worker.unverified.insert(root.clone());
    assert_eq!(worker.idle_timeout(), retry);
    worker.unverified.clear();
    worker.suspended = true;
    assert_eq!(worker.idle_timeout(), retry);
    worker.suspended = false;
    worker.notes_clear_pending = true;
    assert_eq!(worker.idle_timeout(), retry);
    worker.notes_clear_pending = false;
    worker.deferred_folders.insert(root.clone());
    assert_eq!(worker.idle_timeout(), retry);
    worker.deferred_folders.clear();
    worker.defer_file_writes(&root, &[root.join("a.txt")]);
    assert_eq!(worker.idle_timeout(), retry);
    worker.finish_file_writes(&root, &[root.join("a.txt")]);
    worker.reopen_pending = true;
    assert_eq!(worker.idle_timeout(), retry);
}

#[test]
fn repeated_count_failures_wait_for_the_next_interval() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let (_reader, mut worker, _rx) =
        queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    let interval = worker.intervals.purge_retry;
    let mut last = Instant::now() - interval;
    let plan = Plan::new(Fault::Count, 1, 2).run(|| {
        worker.emit_file_counts(worker.handled_generation, true);
        assert!(worker.count_retry);
        worker.retry_reads(&mut last);
        assert!(worker.count_retry);
        worker.check_roots();
        worker.retry_reads(&mut last);
        assert!(worker.count_retry);
        last -= interval;
        worker.retry_reads(&mut last);
        assert!(!worker.count_retry);
    });
    assert_eq!(plan.failed, ["count_folder_excluding"; 2]);
    assert_eq!(plan.calls, 3);
    assert!(plan.failed_counts.is_empty());
}

#[test]
fn rescan_cancels_retry_for_a_deleted_addition() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let root = PathBuf::from(&folders[0].path);
    let (reader, mut worker, _rx) =
        queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
    let new = root.join("new.txt");
    std::fs::write(&new, "追加資料").unwrap();
    let plan =
        Plan::new(Fault::Full, 1, 1).run(|| worker.apply_changes(BTreeSet::from([new.clone()])));
    assert_eq!(plan.failed, ["upsert"]);
    assert!(reader.inner.shared.lock().unwrap().file_retry[&root].contains(&new));
    std::fs::remove_file(&new).unwrap();
    assert_eq!(worker.files_to_retry(worker.handled_generation).len(), 1);
    worker.apply_changes(BTreeSet::from([root]));
    assert!(reader.inner.shared.lock().unwrap().file_retry.is_empty());
    assert_eq!(reader.status().files, 1);
}

// [IDX-003][IDX-035] 一覧の読み取りに失敗しても、削除済みの資料は上限に数えない。
#[test]
fn file_limit_after_failed_listing() {
    for retry_write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let old = root.join("old.txt");
        std::fs::write(&old, "旧資料").unwrap();
        let (reader, mut worker, rx) =
            pending_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        worker.limits.max_files = 2;
        worker.handle(1, Command::Enable(folders[..1].to_vec()));
        assert_eq!(reader.status().files, 2);

        std::fs::remove_file(&old).unwrap();
        let plan = Plan::new(Fault::Read, 2, 2).run(|| {
            worker.apply_changes(BTreeSet::from([root.clone()]));
        });
        assert_eq!(plan.failed, ["known_files", "known_files"]);
        assert!(worker.index.as_ref().unwrap().contains(&old).unwrap());
        assert_eq!(reader.status().files, 1);

        let added = root.join("new.txt");
        std::fs::write(&added, "追加資料").unwrap();
        if retry_write {
            worker.defer_file_writes(&root, std::slice::from_ref(&added));
            worker.retry_file(&root, &added, worker.handled_generation);
        } else {
            worker.apply_changes(BTreeSet::from([added.clone()]));
        }
        assert!(worker.index.as_ref().unwrap().contains(&added).unwrap());
        assert_eq!(
            reader.search(&["追加資料".into()], None, 10).0[0].path,
            added
        );
        assert_eq!(reader.status().files, 2);
        assert!(!reader.status().folders[0].truncated);

        std::fs::write(&old, "復元資料").unwrap();
        worker.apply_changes(BTreeSet::from([old.clone()]));
        assert!(reader.status().folders[0].truncated);
        assert_eq!(reader.status().files, 2);
        assert!(reader.search(&["復元資料".into()], None, 10).0.is_empty());
        Plan::normal().run(|| retry(&reader, worker, rx, false, None));
        assert_eq!(reader.status().files, 2);
        assert_eq!(
            SearchIndex::open_existing(&reader.inner.index_path)
                .unwrap()
                .count()
                .unwrap(),
            2
        );
    }
}
