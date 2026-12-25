//! 索引を開けないときの、デバッグ用のログのテスト。

use serde_json::{json, Value};

use super::*;
use crate::search::fault::{Fault, Plan};
use crate::search::store::PageKind;

/// 作業用のスレッドを起こさずに、索引を開く処理を 1 回ずつ呼ぶ。
struct Opening {
    dir: tempfile::TempDir,
    indexer: Indexer,
    worker: Worker,
    root: PathBuf,
    log: DebugLog,
    _rx: Receiver<Message>,
}

impl Opening {
    /// 探すフォルダ・ノートがあり、索引はまだ開けていない状態にする。
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sample-folder");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("sample-name.txt"), "sample document text").unwrap();
        let folders = [SearchFolder::register(&root).unwrap()];
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, rx) = pending_indexer(&path, &folders);
        let mut note = note_doc("note-id-4711", "sample memo");
        note.title = "sample note title".into();
        indexer.set_note_source(MemoryNotes::with(vec![note]));
        worker.handled_generation = 1;
        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        worker.debug_log = Some(log.clone());
        Self {
            dir,
            indexer,
            worker,
            root,
            log,
            _rx: rx,
        }
    }

    /// 探すフォルダ・ブラウザの資料・過去のノートの順に、索引を開く。
    fn use_all_sources(&mut self) {
        let root = self.root.clone();
        self.worker.reopen_pending = false;
        self.worker.scan_folder(&root, false, 1, &mut 0, &mut 0);
        self.worker.write_pages(IndexFileOp::Upsert, None, |index| {
            index.replace_pages("chrome:Default", PageKind::History, &[])
        });
        let generation = self.indexer.set_notes(true);
        self.worker.reset_notes(generation);
        self.worker.load_note("note-id-4711", None);
    }

    /// 開けなかった索引を、開き直す。
    fn retry(&mut self) {
        self.worker.reopen();
        self.worker.retry_notes();
    }

    fn close(&mut self) {
        self.worker.index.take().unwrap().close().unwrap();
    }

    fn raw_log(&self) -> String {
        self.log
            .files()
            .first()
            .map_or_else(String::new, |file| std::fs::read_to_string(file).unwrap())
    }

    fn logged(&self) -> Vec<(String, Value)> {
        self.raw_log()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|line| {
                (
                    line["event"].as_str().unwrap().to_string(),
                    line["fields"].clone(),
                )
            })
            .collect()
    }
}

/// `action` の間の索引を開く処理をすべて失敗させ、開こうとしたことを確かめる。
fn failing_to_open(action: impl FnOnce()) {
    let plan = Plan::new(Fault::Read, 1, 100).run(action);
    assert!(!plan.failed.is_empty());
    assert!(
        plan.failed.iter().all(|site| *site == "open"),
        "{:?}",
        plan.failed
    );
}

fn open_failed() -> (String, Value) {
    (
        "companion.index.open_failed".to_string(),
        json!({ "kind": "io", "sqliteCode": 266 }),
    )
}

// [IDX-130][LOG-086]
#[test]
fn open_failure_is_logged_once_across_all_three_sources() {
    let mut opening = Opening::new();
    failing_to_open(|| {
        opening.use_all_sources();
        for _ in 0..5 {
            opening.retry();
        }
        opening.use_all_sources();
    });
    assert_eq!(opening.logged(), [open_failed()]);
}

/// それぞれの資料だけで開けないときも、記録する。
// [IDX-130]
#[test]
fn open_failure_is_logged_from_each_source() {
    let actions: [fn(&mut Opening); 3] = [
        |opening| {
            let root = opening.root.clone();
            opening.worker.scan_folder(&root, false, 1, &mut 0, &mut 0);
        },
        |opening| {
            opening
                .worker
                .write_pages(IndexFileOp::Upsert, None, |index| {
                    index.replace_pages("chrome:Default", PageKind::History, &[])
                });
        },
        |opening| {
            let generation = opening.indexer.set_notes(true);
            opening.worker.reset_notes(generation);
        },
    ];
    for action in actions {
        let mut opening = Opening::new();
        failing_to_open(|| action(&mut opening));
        assert_eq!(opening.logged(), [open_failed()]);
    }
}

// [IDX-130]
#[test]
fn open_failure_is_logged_again_after_the_index_opened() {
    let mut opening = Opening::new();
    failing_to_open(|| opening.use_all_sources());
    opening.retry();
    assert!(opening.worker.index.is_some());
    opening.close();
    failing_to_open(|| {
        opening.retry();
        opening.retry();
    });
    assert_eq!(opening.logged(), [open_failed(), open_failed()]);
}

/// オフの処理で索引のファイルを消せず、開き直して中身を消せたあとに、また開けなければ記録する。
// [IDX-130]
#[cfg(unix)]
#[test]
fn open_failure_is_logged_again_after_the_purge_opened_the_index() {
    use crate::search::store::test_hooks::DENY_REMOVAL;

    let mut opening = Opening::new();
    SearchIndex::open(&opening.dir.path().join(INDEX_FILE_FOR_TEST))
        .unwrap()
        .close()
        .unwrap();
    failing_to_open(|| opening.use_all_sources());
    DENY_REMOVAL.set(true);
    opening.worker.handle(2, Command::Disable);
    DENY_REMOVAL.set(false);
    assert_eq!(opening.worker.erasure, Erasure::Erased);
    failing_to_open(|| opening.retry());
    assert_eq!(opening.logged(), [open_failed(), open_failed()]);
}

// [IDX-130]
#[test]
fn open_failure_before_the_log_is_set_is_logged_later() {
    let mut opening = Opening::new();
    opening.worker.debug_log = None;
    failing_to_open(|| opening.use_all_sources());
    opening.worker.debug_log = Some(opening.log.clone());
    failing_to_open(|| opening.retry());
    assert_eq!(opening.logged(), [open_failed()]);
}

/// 開けない理由の文にパスが入っていても、分類と番号だけを書く。
// [IDX-130][LOG-060][LOG-086]
#[test]
fn open_failure_log_omits_path_and_names() {
    let mut opening = Opening::new();
    std::fs::create_dir(opening.dir.path().join(INDEX_FILE_FOR_TEST)).unwrap();
    opening.use_all_sources();
    opening.retry();

    let logged = opening.logged();
    assert_eq!(logged.len(), 1, "{logged:?}");
    let (event, fields) = &logged[0];
    assert_eq!(event, "companion.index.open_failed");
    assert_eq!(fields["kind"], "cannotOpen");
    for key in fields.as_object().unwrap().keys() {
        assert!(
            ["kind", "sqliteCode", "osError"].contains(&key.as_str()),
            "{key}"
        );
    }
    let raw = opening.raw_log();
    let folder = opening.dir.path().file_name().unwrap().to_string_lossy();
    for private in [
        folder.as_ref(),
        INDEX_FILE_FOR_TEST,
        "sample-folder",
        "sample-name.txt",
        "sample note title",
        "sample memo",
        "note-id-4711",
    ] {
        assert!(!raw.contains(private), "{private}");
    }
}
