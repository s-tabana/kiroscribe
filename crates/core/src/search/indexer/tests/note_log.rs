//! 過去のノートを索引に書き込めないときの、デバッグ用のログのテスト。

use serde_json::{json, Value};

use super::*;
use crate::search::fault::{Fault, Plan};

/// 作業用のスレッドを起こさずに、ノートの処理を 1 回ずつ呼ぶ。
struct Noting {
    dir: tempfile::TempDir,
    indexer: Indexer,
    worker: Worker,
    source: Arc<MemoryNotes>,
    log: DebugLog,
    _rx: Receiver<Message>,
}

impl Noting {
    /// 空のノートの索引を作り終え、`notes` はまだ 1 件も入れていない状態にする。
    fn new(notes: Vec<NoteDoc>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, rx) = queued_indexer(&path, &[]);
        let source = MemoryNotes::with(notes);
        indexer.set_note_source(source.clone());
        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        worker.debug_log = Some(log.clone());
        worker.reset_notes(indexer.set_notes(true));
        worker.note_queue.clear();
        Self {
            dir,
            indexer,
            worker,
            source,
            log,
            _rx: rx,
        }
    }

    fn raw_log(&self) -> String {
        self.log
            .files()
            .first()
            .map_or_else(String::new, |file| std::fs::read_to_string(file).unwrap())
    }

    fn logged(&self) -> Vec<Value> {
        self.raw_log()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["event"] == "companion.index.write_failed")
            .map(|line| line["fields"].clone())
            .collect()
    }

    fn connection(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join(INDEX_FILE_FOR_TEST)).unwrap()
    }
}

/// `action` の間の索引への書き込みをすべて失敗させ、失敗した回数が `failed` であることを確かめる。
fn failing(fault: Fault, failed: usize, action: impl FnOnce()) {
    let plan = Plan::new(fault, 1, 100).run(action);
    assert_eq!(plan.failed.len(), failed, "{:?}", plan.failed);
}

fn full(op: &str) -> Value {
    json!({ "op": op, "source": "note", "kind": "diskFull", "sqliteCode": 13 })
}

fn busy(op: &str) -> Value {
    json!({ "op": op, "source": "note", "kind": "databaseBusy", "sqliteCode": 5 })
}

// [IDX-128][LOG-077]
#[test]
fn a_note_write_failure_is_logged_once_until_a_write_succeeds() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    assert_eq!(noting.logged(), [full("upsert")]);
    failing(Fault::Full, 1, || noting.worker.retry_notes());
    assert_eq!(noting.logged().len(), 1, "再試行の失敗は書かない");
    noting.worker.retry_notes();
    assert!(!noting.worker.notes_need_retry());
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    assert_eq!(noting.logged(), [full("upsert"), full("upsert")]);
}

// [IDX-128]
#[test]
fn a_note_that_keeps_failing_is_not_logged_again_after_other_writes() {
    let mut noting = Noting::new(vec![
        note_doc("a", "精算"),
        note_doc("b", "精算"),
        note_doc("c", "精算"),
    ]);
    noting
        .connection()
        .execute_batch(
            "CREATE TRIGGER reject_note BEFORE INSERT ON notes
             WHEN NEW.note_id IN ('a', 'c') BEGIN SELECT RAISE(ABORT, '登録不可'); END;",
        )
        .unwrap();
    noting.worker.load_note("a", None);
    assert_eq!(noting.logged().len(), 1);
    noting.worker.load_note("b", None);
    noting.worker.retry_notes();
    assert_eq!(noting.logged().len(), 1, "同じノートの失敗は書かない");
    noting.worker.load_note("c", None);
    assert_eq!(noting.logged().len(), 2, "別のノートの新しい失敗は書く");
}

// [IDX-128]
#[test]
fn a_failed_note_is_not_logged_again_when_it_is_saved_or_removed() {
    let mut noting = Noting::new(vec![note_doc("a", "精算"), note_doc("b", "精算")]);
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    noting.worker.load_note("b", None);
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    noting.indexer.note_removed("a");
    failing(Fault::Full, 1, || noting.worker.remove_note("a".into()));
    assert_eq!(noting.logged(), [full("upsert")]);
}

// [IDX-129]
#[test]
fn a_note_skipped_by_a_lock_logs_its_first_write_failure() {
    let mut noting = Noting::new(vec![note_doc("a", "精算"), note_doc("b", "精算")]);
    failing(Fault::Locked, 1, || {
        noting.worker.load_note("a", None);
        noting.worker.load_note("b", None);
    });
    assert_eq!(noting.logged(), [busy("upsert")]);
    // 再試行では a を書き込めて、b の書き込みがはじめて失敗する。
    let plan = Plan::new(Fault::Full, 2, 100).run(|| noting.worker.retry_notes());
    assert_eq!(plan.failed.len(), 1, "{:?}", plan.failed);
    assert_eq!(noting.logged(), [busy("upsert"), full("upsert")]);
}

// [IDX-128]
#[test]
fn a_full_index_logs_only_the_first_of_the_note_failures() {
    let mut noting = Noting::new(vec![note_doc("a", "精算"), note_doc("b", "精算")]);
    failing(Fault::Full, 2, || {
        noting.worker.load_note("a", None);
        noting.worker.load_note("b", None);
    });
    assert_eq!(noting.logged(), [full("upsert")]);
}

// [IDX-128]
#[test]
fn a_locked_index_logs_one_failure_for_all_notes() {
    let notes = ["a", "b", "c"].map(|id| note_doc(id, "精算"));
    let mut noting = Noting::new(notes.to_vec());
    failing(Fault::Locked, 1, || {
        for id in ["a", "b", "c"] {
            noting.worker.load_note(id, None);
        }
    });
    assert_eq!(noting.logged(), [busy("upsert")]);
    failing(Fault::Locked, 1, || noting.worker.retry_notes());
    assert_eq!(noting.logged().len(), 1);
}

// [IDX-128][LOG-077]
#[test]
fn a_note_removal_failure_is_logged_once() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    noting.worker.load_note("a", None);
    noting.indexer.note_removed("a");
    failing(Fault::Locked, 1, || noting.worker.remove_note("a".into()));
    assert_eq!(noting.logged(), [busy("remove")]);
    failing(Fault::Locked, 1, || noting.worker.retry_notes());
    assert_eq!(noting.logged().len(), 1);
}

// [IDX-128][IDX-129][LOG-077]
#[test]
fn a_note_index_clear_failure_is_logged_once() {
    let mut noting = Noting::new(Vec::new());
    let generation = noting.indexer.set_notes(true);
    failing(Fault::Full, 1, || noting.worker.reset_notes(generation));
    assert_eq!(noting.logged(), [full("remove")]);
    failing(Fault::Full, 1, || noting.worker.retry_notes());
    assert_eq!(noting.logged().len(), 1);
    noting.worker.retry_notes();
    assert!(!noting.worker.notes_need_retry());
    let generation = noting.indexer.set_notes(true);
    failing(Fault::Full, 1, || noting.worker.reset_notes(generation));
    assert_eq!(noting.logged().len(), 2);
}

// [IDX-129]
#[test]
fn a_clear_that_keeps_failing_is_not_logged_again_after_other_writes() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    let generation = noting.indexer.set_notes(true);
    failing(Fault::Full, 1, || noting.worker.reset_notes(generation));
    noting.worker.load_note("a", None);
    failing(Fault::Full, 1, || noting.worker.retry_notes());
    assert!(noting.worker.notes_clear_pending);
    assert_eq!(noting.logged(), [full("remove")]);
}

// [IDX-129]
#[test]
fn clearing_the_note_index_forgets_the_notes_that_failed() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    for on in [false, true] {
        let generation = noting.indexer.set_notes(on);
        noting.worker.reset_notes(generation);
    }
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    assert_eq!(noting.logged(), [full("upsert"), full("upsert")]);
}

// [IDX-129]
#[test]
fn notes_skipped_while_the_index_cannot_open_log_their_first_write_failure() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    let path = noting.dir.path().join(INDEX_FILE_FOR_TEST);
    noting.worker.index.take().unwrap().close().unwrap();
    crate::search::store::remove_index_files(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    noting.worker.load_note("a", None);
    assert!(noting.worker.note_queue_paused);
    assert_eq!(noting.logged(), Vec::<Value>::new());
    std::fs::remove_dir(&path).unwrap();
    failing(Fault::Full, 1, || noting.worker.retry_notes());
    assert_eq!(noting.logged(), [full("upsert")]);
}

// [IDX-129]
#[test]
fn erasing_the_index_forgets_the_notes_that_failed() {
    let mut noting = Noting::new(vec![note_doc("a", "精算"), note_doc("b", "精算")]);
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    noting.worker.notes_erased();
    noting.worker.load_note("b", None);
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    assert_eq!(noting.logged().len(), 2);
}

// [IDX-128]
#[test]
fn an_unreadable_note_is_not_logged_as_a_write_failure() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    noting.source.fail(true);
    noting.worker.load_note("a", None);
    assert!(noting.worker.notes_need_retry());
    assert_eq!(noting.logged(), Vec::<Value>::new());
}

// [IDX-128][IDX-127][LOG-077]
#[test]
fn a_logged_page_failure_does_not_hide_a_note_failure() {
    let mut noting = Noting::new(vec![note_doc("a", "精算")]);
    failing(Fault::Full, 1, || {
        assert!(!noting
            .worker
            .write_pages(IndexFileOp::Upsert, None, |index| {
                index.replace_pages("chrome:Default", PageKind::History, &[])
            }));
    });
    failing(Fault::Full, 1, || noting.worker.load_note("a", None));
    assert_eq!(
        noting.logged(),
        [
            json!({ "op": "upsert", "kind": "diskFull", "sqliteCode": 13 }),
            full("upsert")
        ]
    );
}

// [IDX-128][LOG-060][LOG-077]
#[test]
fn a_note_write_failure_log_omits_title_contents_id_and_path() {
    let private = [
        "note-id-4711",
        "sample note title",
        "sample memo",
        "sample minutes",
        "sample transcript",
    ];
    let [id, title, memo, minutes, transcript] = private;
    let mut noting = Noting::new(vec![NoteDoc {
        note_id: id.into(),
        title: title.into(),
        created_at: 1,
        memo: memo.into(),
        minutes: minutes.into(),
        transcript: transcript.into(),
    }]);
    noting
        .connection()
        .execute_batch(&format!(
            "CREATE TRIGGER reject_note BEFORE INSERT ON notes BEGIN
             SELECT RAISE(ABORT, '{}'); END;",
            private.join(" ")
        ))
        .unwrap();
    noting.worker.load_note(id, None);
    assert_eq!(
        noting.logged(),
        [json!({ "op": "upsert", "source": "note", "kind": "constraint", "sqliteCode": 1811 })]
    );
    let raw = noting.raw_log();
    for private in private {
        assert!(!raw.contains(private), "{private}");
    }
    let folder = noting.dir.path().file_name().unwrap().to_string_lossy();
    assert!(!raw.contains(folder.as_ref()));
}
