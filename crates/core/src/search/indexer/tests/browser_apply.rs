//! 読み直した履歴とブックマークを、索引の作業用のスレッドが反映する条件のテスト。

use std::sync::mpsc::Receiver;

use super::*;
use crate::search::browser::history::tests::write_history;
use crate::search::fault::{Fault, Plan};
use crate::search::store::PageKind;

const PROFILE_KEY: &str = "chrome:Default";
const SECOND_DIR: &str = "Profile 1";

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
        for profile in ["Default", SECOND_DIR] {
            write_history(
                &roots.chrome.clone().unwrap().join(profile),
                &[("https://a.example/", "ページ A", crate::time::now_ms(), 1)],
            );
        }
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

    fn select(&self, dirs: &[&str]) {
        self.browser.select(
            dirs.iter()
                .map(|dir| ProfileRef {
                    browser: BrowserKind::Chrome,
                    dir: (*dir).into(),
                })
                .collect(),
        );
    }

    /// プロファイルを選び、読み終えるまで待つ（反映はしない）。
    fn read(&self) {
        self.read_profiles(&["Default"]);
    }

    #[track_caller]
    fn read_profiles(&self, dirs: &[&str]) {
        self.select(dirs);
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
#[test]
fn no_retry_is_scheduled_when_there_is_nothing_to_apply() {
    let mut applying = Applying::new();
    applying.worker.suspended = true;
    applying.worker.apply_browser();
    assert!(applying.worker.browser_retry_at.is_none());
}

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
// [IDX-127][LOG-077]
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

/// 書き込めない種類があるプロファイルを読み、反映の 1 回目で、ブックマークの書き込みだけを失敗させる。
struct Failing {
    applying: Applying,
    log: DebugLog,
}

impl Failing {
    fn new() -> Self {
        Self::reading(&["Default"])
    }

    fn reading(dirs: &[&str]) -> Self {
        let mut applying = Applying::new();
        applying.read_profiles(dirs);
        let log = DebugLog::open(applying.dir.path().join("logs")).unwrap();
        applying.worker.debug_log = Some(log.clone());
        applying.worker.intervals.purge_retry = Duration::ZERO;
        Self { applying, log }
    }

    /// 反映の `call` 回目の書き込みだけを失敗させる。
    #[track_caller]
    fn fail(&mut self, call: usize, site: &str) {
        let plan = Plan::new(Fault::Full, call, 1).run(|| self.applying.worker.apply_browser());
        assert_eq!(plan.failed, [site]);
    }

    fn logged(&self) -> usize {
        self.log.files().first().map_or(0, |file| {
            std::fs::read_to_string(file)
                .unwrap()
                .matches("\"companion.index.write_failed\"")
                .count()
        })
    }
}

/// 手前の書き込みに成功しても、失敗し続ける種類は、繰り返して書かない。
// [IDX-127][LOG-077]
#[test]
fn a_failing_page_kind_is_not_logged_again_after_other_writes() {
    let mut failing = Failing::new();
    // 1 回目は、行を選択に合わせて消す・履歴・ブックマークの順に書く。
    failing.fail(3, "replace_pages");
    assert_eq!(failing.logged(), 1);
    for _ in 0..3 {
        // 2 回目からは、履歴・ブックマークの順に書く。
        failing.fail(2, "replace_pages");
    }
    assert_eq!(failing.logged(), 1);
    failing.applying.assert_applied();
}

/// 失敗していた種類を書き込めたあとに、別の種類がはじめて失敗したときは、書く。
// [IDX-127]
#[test]
fn another_page_kind_that_starts_failing_is_logged() {
    let mut failing = Failing::new();
    failing.fail(2, "replace_pages");
    assert_eq!(failing.logged(), 1);
    failing.fail(2, "replace_pages");
    assert_eq!(failing.logged(), 2);
}

/// 選択を外して行を消したプロファイルは、選び直して失敗すると、新しい失敗として書く。
// [IDX-131]
#[test]
fn removing_a_profile_forgets_its_failures() {
    let mut failing = Failing::new();
    failing.fail(3, "replace_pages");
    failing.applying.browser.select(Vec::new());
    failing.applying.worker.apply_browser();
    assert!(!failing.applying.browser.has_pending());
    failing.applying.read();
    failing.fail(3, "replace_pages");
    assert_eq!(failing.logged(), 2);
}

/// 索引ごと消したあと（作り直し・相棒のオフ）は、失敗していた種類の失敗も、新しい失敗として扱う。
// [IDX-131]
#[test]
fn erasing_the_index_forgets_the_page_failures() {
    let erasures: [fn(&mut Worker); 2] = [
        |worker| assert!(worker.reset_index()),
        |worker| worker.purge(),
    ];
    for erase in erasures {
        let mut failing = Failing::new();
        failing.fail(3, "replace_pages");
        erase(&mut failing.applying.worker);
        // 反映していない結果を、履歴・ブックマークの順に書く。
        failing.fail(2, "replace_pages");
        assert_eq!(failing.logged(), 2);
    }
}

/// 2 つ目のプロファイルだけが失敗し続けても、1 つ目の書き込みの成功をはさんで繰り返し書かない。
// [IDX-131][LOG-077]
#[test]
fn a_failing_second_profile_is_not_logged_again() {
    let mut failing = Failing::reading(&["Default", SECOND_DIR]);
    // 1 回目は、行を選択に合わせて消したあと、プロファイルごとに履歴・ブックマークの順に書く。
    failing.fail(5, "replace_pages");
    assert_eq!(failing.logged(), 1);
    for _ in 0..3 {
        failing.fail(4, "replace_pages");
    }
    assert_eq!(failing.logged(), 1);
}

/// 別のプロファイルの選択を外しても、残したプロファイルの同じ失敗は、繰り返し書かない。
// [IDX-131]
#[test]
fn removing_another_profile_keeps_the_failure() {
    let mut failing = Failing::reading(&["Default", SECOND_DIR]);
    failing.fail(5, "replace_pages");
    assert_eq!(failing.logged(), 1);
    failing.applying.select(&[SECOND_DIR]);
    // 行を選択に合わせて消す・残したプロファイルの履歴・ブックマークの順に書く。
    failing.fail(3, "replace_pages");
    failing.fail(2, "replace_pages");
    assert_eq!(failing.logged(), 1);
}

/// 失敗していた種類を書き込めたあとに、同じ種類がまた失敗したときは、書く。
// [IDX-127]
#[test]
fn a_written_page_kind_that_fails_again_is_logged() {
    let mut failing = Failing::new();
    failing.fail(2, "replace_pages");
    assert_eq!(failing.logged(), 1);
    failing.applying.assert_applied();
    failing.applying.browser.reload();
    failing.applying.ready.recv_timeout(INDEX_WAIT).unwrap();
    // 読み直した結果は、履歴・ブックマークの順に書く。
    failing.fail(1, "replace_pages");
    assert_eq!(failing.logged(), 2);
}
