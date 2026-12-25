//! 読み直した履歴とブックマークを、索引の作業用のスレッドが反映する条件のテスト。

use std::sync::mpsc::Receiver;

use super::*;
use crate::search::browser::history::tests::write_history;
use crate::search::fault::{Fault, Plan};
use crate::search::store::PageKind;

const PROFILE_KEY: &str = "chrome:Default";

/// 作業用のスレッドを起こさずに、反映の処理を 1 回ずつ呼ぶ。
struct Applying {
    dir: tempfile::TempDir,
    worker: Worker,
    browser: Arc<BrowserSync>,
    ready: Receiver<()>,
}

impl Applying {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let roots = BrowserRoots::from_local_app_data(dir.path());
        write_history(
            &roots.chrome.clone().unwrap().join("Default"),
            &[("https://a.example/", "ページ A", crate::time::now_ms(), 1)],
        );
        let (read, ready) = channel();
        let browser = Arc::new(BrowserSync::spawn(
            dir.path().join(COPY_DIR),
            Duration::from_secs(3600),
            move || {
                let _ = read.send(());
            },
        ));
        browser.set_roots(roots);
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            shared(true, 1),
            Arc::default(),
        );
        worker.handled_generation = 1;
        worker.intervals.purge_retry = Duration::from_secs(3600);
        worker.browser = Some(browser.clone());
        Self {
            dir,
            worker,
            browser,
            ready,
        }
    }

    fn index_path(&self) -> PathBuf {
        self.dir.path().join(INDEX_FILE_FOR_TEST)
    }

    /// プロファイルを選び、読み終えるまで待つ（反映はしない）。
    fn read(&self) {
        self.browser.select(vec![ProfileRef {
            browser: BrowserKind::Chrome,
            dir: "Default".into(),
        }]);
        self.ready.recv_timeout(INDEX_WAIT).unwrap();
    }

    fn stored(&self) -> usize {
        SearchIndex::open(&self.index_path())
            .unwrap()
            .count_pages(PROFILE_KEY, PageKind::History)
            .unwrap()
    }

    /// 反映を呼んでも、読んだ内容を索引に書かない。
    #[track_caller]
    fn assert_not_applied(&mut self) {
        self.worker.apply_browser();
        assert!(self.browser.has_pending());
        assert!(!self.index_path().exists());
    }

    #[track_caller]
    fn assert_applied(&mut self) {
        self.worker.apply_browser();
        assert!(!self.browser.has_pending());
        assert_eq!(self.stored(), 1);
    }
}

// [IDX-023][IDX-030]
#[test]
fn pages_are_not_applied_while_a_command_is_waiting() {
    let mut applying = Applying::new();
    applying.read();
    applying.worker.handled_generation = 0;
    applying.assert_not_applied();
    applying.worker.handled_generation = 1;
    applying.assert_applied();
}

/// 反映できなかったあとは、時間をおいてから反映する。
// [IDX-023]
#[test]
fn pages_are_applied_again_only_after_the_retry_interval() {
    let mut applying = Applying::new();
    applying.read();
    applying.worker.browser_retry_at = Some(Instant::now());
    applying.assert_not_applied();
    applying.worker.intervals.purge_retry = Duration::ZERO;
    applying.assert_applied();
}

/// 検索を止めているときと、ほかの書き込みを止めているときは、反映しない。
// [IDX-023][IDX-035]
#[test]
fn pages_are_not_applied_while_search_is_suspended_or_writes_are_paused() {
    let mut applying = Applying::new();
    applying.read();
    applying.worker.suspended = true;
    applying.assert_not_applied();
    applying.worker.suspended = false;
    applying.worker.browser_retry_at = None;
    applying
        .worker
        .deferred_folders
        .insert(applying.dir.path().join("資料"));
    applying.assert_not_applied();
    applying.worker.deferred_folders.clear();
    applying.worker.browser_retry_at = None;
    applying.assert_applied();
}

/// 反映するものがないときは、検索を止めていても、反映のやり直しを予定しない。
// [IDX-023]
#[test]
fn no_retry_is_scheduled_when_there_is_nothing_to_apply() {
    let mut applying = Applying::new();
    applying.worker.suspended = true;
    applying.worker.apply_browser();
    assert!(applying.worker.browser_retry_at.is_none());
}

// [IDX-023][IDX-030]
#[test]
fn clearing_the_selection_does_not_create_an_index() {
    let mut applying = Applying::new();
    applying.browser.select(Vec::new());
    applying.worker.apply_browser();
    assert!(!applying.browser.has_pending());
    assert!(!applying.index_path().exists());
}

/// 前回の索引を開く前でも、選択を外したプロファイルの行は消す。
// [IDX-030]
#[test]
fn clearing_the_selection_removes_the_pages_of_an_index_that_is_not_open() {
    let mut applying = Applying::new();
    SearchIndex::open(&applying.index_path())
        .unwrap()
        .replace_pages(
            PROFILE_KEY,
            PageKind::History,
            &[crate::search::browser::PageEntry {
                url: "https://a.example/".into(),
                title: "ページ A".into(),
                folder: String::new(),
                last_visit: 1,
                visits: 1,
            }],
        )
        .unwrap();
    assert_eq!(applying.stored(), 1);
    applying.browser.select(Vec::new());
    applying.worker.apply_browser();
    assert_eq!(applying.stored(), 0);
}

/// 索引に書けない失敗は、書けるようになるまで 1 回だけログに書く。
// [LOG-077]
#[test]
fn a_write_failure_is_logged_once_until_a_write_succeeds() {
    let mut applying = Applying::new();
    applying.read();
    let log = DebugLog::open(applying.dir.path().join("logs")).unwrap();
    applying.worker.debug_log = Some(log.clone());
    applying.worker.intervals.purge_retry = Duration::ZERO;
    let logged = || {
        std::fs::read_to_string(&log.files()[0]).map_or(0, |raw| {
            raw.matches("\"companion.index.write_failed\"").count()
        })
    };
    let fail = |applying: &mut Applying| {
        let plan = Plan::new(Fault::Full, 1, 1).run(|| applying.worker.apply_browser());
        assert_eq!(plan.failed.len(), 1);
    };
    fail(&mut applying);
    assert_eq!(logged(), 1);
    fail(&mut applying);
    assert_eq!(logged(), 1, "書けないあいだは、繰り返して書かない");
    applying.assert_applied();
    applying.browser.select(Vec::new());
    fail(&mut applying);
    assert_eq!(logged(), 2);
}
