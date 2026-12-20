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

#[derive(Clone, Debug, PartialEq, Eq)]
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
        assert!(!shared.notes_stale && shared.unsynced_notes.is_empty());
    }
    let index = SearchIndex::open_existing(path).unwrap();
    let (mut files, mut notes) = indexer.search(&["記録".into()], None, 10);
    let mut status = indexer.status();
    // 試行ごとに異なる一時ディレクトリ、時刻、通知の通し番号をそろえる。
    for hit in &mut files {
        hit.path = hit.path.strip_prefix(dir).unwrap().into();
        hit.folder = hit.folder.strip_prefix(dir).unwrap().into();
        hit.modified = 0;
    }
    for row in &mut status.folders {
        row.path = Path::new(&row.path).strip_prefix(dir).unwrap().to_str().unwrap().into();
    }
    status.updated_at = status.updated_at.map(|_| 0);
    status.revision = 0;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    notes.sort_by(|a, b| a.note_id.cmp(&b.note_id));
    let mut stored_notes = index.note_ids().unwrap();
    stored_notes.sort();
    ResultSet { files, notes, status, stored_files: index.count().unwrap(), stored_notes }
}

fn check_unrelated(indexer: &Indexer) {
    let (files, notes) = indexer.search(&["固定".into()], None, 10);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name, "keep.txt");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note_id, "keep");
}

// 再試行の間隔だけを短縮する。各回に 1 件ずつ処理する資料 3 件とノート 2 件、
// 連続 2 回の失敗とフォルダの再登録を含め、12 回で打ち切る。
fn retry(indexer: &Indexer, mut worker: Worker, rx: Receiver<Message>) {
    worker.intervals.purge_retry = Duration::ZERO;
    for _ in 0..12 {
        indexer.inner.tx.send(Message::RetryTick).unwrap();
    }
    indexer.inner.tx.send(Message::Shutdown).unwrap();
    worker.run(rx);
}

fn run(op: Operation, plan: Plan) -> (ResultSet, Plan) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    let other = dir.path().join("other");
    let file = root.join("report.txt");
    let obsolete = root.join("old.txt");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::fs::write(&file, "記録 初版").unwrap();
    std::fs::write(&obsolete, "記録 旧資料").unwrap();
    std::fs::write(other.join("keep.txt"), "固定 記録").unwrap();
    let folders = [&other, &root].map(|p| SearchFolder::register(p).unwrap());
    let before = if op == Operation::Add { &folders[..1] } else { &folders[..] };
    let path = dir.path().join(INDEX_FILE_FOR_TEST);
    let (indexer, mut worker, rx) = pending_indexer(&path, before);
    let source = MemoryNotes::with(vec![note_doc("keep", "固定 記録"), note_doc("remove", "記録 旧ノート")]);
    indexer.set_note_source(source.clone());
    if op != Operation::Initial {
        Plan::normal().run(|| worker.handle(1, Command::Enable(before.to_vec())));
        worker.reset_notes(indexer.set_notes(true));
        assert!(matches!(rx.try_recv(), Ok(Message::ResetNotes(_))));
        worker.load_next_note();
        worker.load_next_note();
        check_unrelated(&indexer);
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
                indexer.set_folders(if op == Operation::Add { folders.to_vec() } else { folders[..1].to_vec() });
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
                std::fs::write(&file, "記録 改訂第二版").unwrap();
                std::fs::remove_file(&obsolete).unwrap();
                let changes = if op == Operation::Change { BTreeSet::from([file, obsolete]) } else { BTreeSet::from([root]) };
                worker.apply_changes(changes);
            }
            Operation::DeleteNote => {
                source.notes.lock().unwrap().retain(|n| n.note_id != "remove");
                indexer.note_removed("remove");
                let Message::RemoveNote(id) = rx.try_recv().unwrap() else { panic!() };
                worker.remove_note(id);
            }
        }
        // [IDX-027] 一覧の取得や登録の解除に失敗して索引全体を空にした場合は、ノートも入れ直す。
        if check_during && !Plan::failed_at("folders") && !Plan::failed_at("unbind") {
            check_unrelated(&indexer);
        }
        retry(&indexer, worker, rx);
    });
    (observe(dir.path(), &indexer), plan)
}

// 先のフォルダを読み込んでいる間に次のフォルダの資料が更新され、登録時にロックされる。
fn change_during_scan() {
    let dir = tempfile::tempdir().unwrap();
    let folders = rebuild_folders(dir.path());
    let (indexer, mut worker, rx) = pending_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
    let next = PathBuf::from(&folders[1].path);
    let observer = indexer.clone();
    ON_CONTENT_READ.set(Some(Box::new(move || {
        std::fs::write(next.join("a.txt"), "改訂版").unwrap();
        ON_OPEN.set(Some((next, Box::new(move || {
            assert_eq!(observer.status().folders[0].files, 1);
        }))));
    })));
    let plan = Plan::new(Fault::Locked, 3, 1).run(|| {
        worker.handle(1, Command::Enable(folders[..2].to_vec()));
        assert!(ON_CONTENT_READ.take().is_none() && ON_OPEN.take().is_none());
        retry(&indexer, worker, rx);
    });
    assert_eq!(plan.failed, ["rebind"]);
    assert_eq!(indexer.search(&["改訂版".into()], None, 10).0.len(), 1);
    assert_eq!(indexer.status().files, 2);
}

#[derive(Default)]
struct KnownFailures {
    count: usize,
    stale: usize,
}

impl KnownFailures {
    fn compare(&mut self, op: Operation, plan: &Plan, actual: ResultSet, expected: &ResultSet, old: &Hit) {
        let mut reference = expected.clone();
        if !plan.failed_counts.is_empty() {
            // 最終集計に失敗すると次の通知まで該当行だけ 0 件のままになる。
            for folder in &plan.failed_counts {
                let row = reference.status.folders.iter_mut().find(|r| folder.ends_with(&r.path)).unwrap();
                reference.status.files -= row.files;
                row.files = 0;
            }
            self.count += 1;
        }
        if op == Operation::Rescan && plan.failed == ["known_files"] {
            // 既存行の取得に失敗すると、削除済みの資料が削除対象に含まれない。
            reference.files.push(old.clone());
            reference.files.sort_by(|a, b| a.path.cmp(&b.path));
            reference.stored_files += 1;
            reference.status.folders.iter_mut().find(|r| r.path == "target").unwrap().files += 1;
            reference.status.files += 1;
            self.stale += 1;
        }
        assert_eq!(actual, reference, "{op:?} {plan:?}");
    }
}

fn sweep(fault: Fault, baselines: &[(Operation, ResultSet)], old: &Hit) -> (usize, KnownFailures) {
    let mut runs = 0;
    let mut known = KnownFailures::default();
    for length in [1, 2] {
        let mut full_sequence = false;
        for (op, expected) in baselines {
            for first in 1.. {
                let (actual, plan) = run(*op, Plan::new(fault, first, length));
                runs += 1;
                known.compare(*op, &plan, actual, expected, old);
                full_sequence |= plan.failed.len() == length;
                if plan.failed.is_empty() {
                    break;
                }
            }
        }
        assert!(full_sequence, "{fault:?} の {length} 回の失敗を確認できません");
    }
    (runs, known)
}

// [IDX-008][IDX-009][IDX-010][IDX-011][IDX-017][IDX-027][IDX-035]
#[test]
fn recovery_after_each_failure() {
    use Operation::*;
    let started = Instant::now();
    change_during_scan();
    let operations = [Initial, Add, Remove, Rebuild, Change, Rescan, DeleteNote];
    let baselines = operations.map(|op| (op, run(op, Plan::normal()).0));
    let initial = &baselines.iter().find(|(op, _)| *op == Initial).unwrap().1;
    let old = initial.files.iter().find(|hit| hit.file_name == "old.txt").unwrap();

    // 同じ種類の障害は呼び出し順に実行し、種類ごとに独立したスレッドで検証する。
    let faults = [Fault::Locked, Fault::Full, Fault::ReadOnly, Fault::Read, Fault::OpenFolder, Fault::Count];
    let results = std::thread::scope(|scope| {
        let baselines = &baselines;
        let tests = faults.map(|fault| scope.spawn(move || sweep(fault, baselines, old)));
        tests.map(|test| test.join().unwrap())
    });
    assert!(results.iter().any(|(_, known)| known.count > 0), "最終集計の例外を削除してください");
    assert!(results.iter().any(|(_, known)| known.stale > 0), "再走査の例外を削除してください");
    let runs = results.iter().map(|(runs, _)| runs).sum::<usize>();
    writeln!(std::io::stderr(), "索引の障害注入テスト {runs} 回の合計 {:?}", started.elapsed()).unwrap();
}
