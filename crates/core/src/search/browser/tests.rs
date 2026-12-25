//! 索引の作業用のスレッドを通した、履歴とブックマークの読み直しと消去のテスト。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::bookmarks::tests::write_bookmarks;
use super::history::tests::write_history;
use super::history::COPY_DIR;
use super::{selected_profiles, BrowserKind, BrowserRoots, ProfileRef, ReadFailure};
use crate::debug_log::DebugLog;
use crate::search::{BrowserFailure, IndexState, Indexer, Intervals, PageKind, INDEX_FILE};
use crate::settings::Settings;
use crate::time::now_ms;

const WAIT: Duration = Duration::from_secs(30);

fn profile(browser: BrowserKind, dir: &str) -> ProfileRef {
    ProfileRef {
        browser,
        dir: dir.into(),
    }
}

fn chrome() -> ProfileRef {
    profile(BrowserKind::Chrome, "Default")
}

fn edge() -> ProfileRef {
    profile(BrowserKind::Edge, "Default")
}

struct Fixture {
    dir: tempfile::TempDir,
    roots: BrowserRoots,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let roots = BrowserRoots::from_local_app_data(&dir.path().join("local"));
        Self { dir, roots }
    }

    fn profile_dir(&self, profile: &ProfileRef) -> PathBuf {
        self.roots.get(profile.browser).unwrap().join(&profile.dir)
    }

    /// 履歴に `pages`（URL と題名）を書く。
    fn history(&self, profile: &ProfileRef, pages: &[(&str, &str)]) {
        let now = now_ms();
        let pages: Vec<_> = pages
            .iter()
            .map(|(url, title)| (*url, *title, now, 1))
            .collect();
        write_history(&self.profile_dir(profile), &pages);
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn spawn(&self, intervals: Intervals) -> Indexer {
        let indexer = Indexer::spawn_with_intervals(
            self.data().join(INDEX_FILE),
            Default::default(),
            intervals,
            |_| {},
        );
        indexer.set_browser_roots(self.roots.clone());
        indexer
    }

    /// 相棒をオンにして起動し、`profiles` を選ぶ。
    fn start(&self, profiles: &[&ProfileRef]) -> Indexer {
        let indexer = self.spawn(Intervals {
            purge_retry: Duration::from_millis(100),
            ..Intervals::default()
        });
        indexer.enable(Vec::new());
        select(&indexer, profiles);
        indexer
    }
}

fn select(indexer: &Indexer, profiles: &[&ProfileRef]) {
    indexer.set_browser_profiles(profiles.iter().map(|p| (*p).clone()).collect());
}

/// 「ページ」を含むページの URL を、順に並べて返す。
fn found(indexer: &Indexer) -> Vec<String> {
    let mut urls: Vec<String> = indexer
        .search_pages(&["ページ".to_string()], 20)
        .into_iter()
        .map(|hit| hit.url)
        .collect();
    urls.sort();
    urls
}

#[track_caller]
fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < WAIT, "{what}を待てませんでした");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[track_caller]
fn wait_found(indexer: &Indexer, expected: &[&str]) {
    let start = Instant::now();
    while found(indexer) != expected {
        assert!(
            start.elapsed() < WAIT,
            "検索の結果が {:?} のまま（求めるのは {expected:?}）",
            found(indexer)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 読み直しを反映し終えるまで待つ。終える前に録音を始めても、読み直さない。
#[track_caller]
fn wait_read(indexer: &Indexer) {
    wait_until("読み直しの終了", || indexer.is_browser_idle());
}

/// 読み直しが終わって何も残っていないことを、少し待って確かめる。
fn settle() {
    std::thread::sleep(Duration::from_millis(300));
}

// [IDX-021][IDX-069][IDX-023]
#[test]
fn selected_profiles_are_read_at_startup_and_leftover_copies_are_removed() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    write_bookmarks(
        &fixture.profile_dir(&chrome()).join("Bookmarks"),
        r#"[{"type":"url","name":"ページ B","url":"https://b.example/"}]"#,
    );
    // 前回の起動が途中で終わって残った写し（アプリの更新の途中で終わったときも同じ）
    let leftover = fixture.data().join(COPY_DIR).join("leftover");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("History"), b"leftover").unwrap();
    let indexer = fixture.spawn(Intervals::default());
    assert!(!leftover.exists(), "起動したときに消す");
    indexer.enable(Vec::new());
    select(&indexer, &[&chrome()]);
    wait_found(&indexer, &["https://a.example/", "https://b.example/"]);
    assert!(indexer.has_page("https://a.example/"));
    assert!(!indexer.has_page("https://c.example/"));
    wait_until("写しの消去", || {
        std::fs::read_dir(fixture.data().join(COPY_DIR)).map_or(true, |mut d| d.next().is_none())
    });
}

// [IDX-023][IDX-079]
#[test]
fn nothing_is_read_without_a_selected_profile_or_the_companion() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    let indexer = fixture.spawn(Intervals::default());
    indexer.enable(Vec::new());
    indexer.set_recording_note(Some("note"));
    indexer.set_recording_note(None);
    indexer.rebuild();
    settle();
    assert!(found(&indexer).is_empty());
    indexer.disable();
    wait_until("消去", || indexer.status().state == IndexState::Off);
    // 相棒がオフなら、録音を始めても読まない（選択は、設定のとおり空になる）
    select(&indexer, &[]);
    indexer.set_recording_note(Some("note"));
    settle();
    assert!(found(&indexer).is_empty());
    assert!(!fixture.data().join(INDEX_FILE).exists());
    assert!(!fixture.data().join(COPY_DIR).exists());
}

/// 相棒がオフの設定では、プロファイルを選んでいても、起動・設定の変更・録音の開始と録音中・作り直しのどの時点でも読まない。
// [IDX-079][IDX-102]
#[test]
fn nothing_is_read_at_any_time_while_the_companion_is_off() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    fixture.history(&edge(), &[("https://b.example/", "ページ B")]);
    let mut settings = Settings {
        companion: false,
        companion_browser: true,
        browser_profiles: vec![chrome()],
        ..Settings::default()
    };
    let indexer = fixture.spawn(Intervals::default());
    let apply = |settings: &Settings| indexer.set_browser_profiles(selected_profiles(settings));
    let unread = |when: &str| {
        settle();
        assert!(indexer.is_browser_idle(), "{when}");
        assert!(found(&indexer).is_empty(), "{when}");
        assert!(!fixture.data().join(COPY_DIR).exists(), "{when}");
        assert!(!fixture.data().join(INDEX_FILE).exists(), "{when}");
    };
    apply(&settings);
    unread("起動");
    settings.browser_profiles.push(edge());
    apply(&settings);
    settings.companion_browser = false;
    apply(&settings);
    settings.companion_browser = true;
    apply(&settings);
    unread("設定の変更");
    indexer.set_recording_note(Some("note"));
    unread("録音の開始");
    indexer.set_browser_period(Duration::from_millis(20));
    unread("録音中の間隔");
    indexer.set_recording_note(None);
    let _ = indexer.rebuild();
    unread("作り直し");

    // 相棒をオンにすると、同じ設定のプロファイルを読む
    settings.companion = true;
    indexer.enable(Vec::new());
    apply(&settings);
    wait_found(&indexer, &["https://a.example/", "https://b.example/"]);
}

// [IDX-102][IDX-023]
#[test]
fn pages_are_read_again_when_recording_starts_while_recording_and_on_rebuild() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    let indexer = fixture.start(&[&chrome()]);
    wait_found(&indexer, &["https://a.example/"]);

    fixture.history(&chrome(), &[("https://b.example/", "ページ B")]);
    settle();
    assert_eq!(
        found(&indexer),
        ["https://a.example/"],
        "時点のないときは読まない"
    );
    wait_read(&indexer);
    indexer.set_recording_note(Some("note"));
    wait_found(&indexer, &["https://b.example/"]);
    indexer.set_recording_note(None);

    fixture.history(&chrome(), &[("https://c.example/", "ページ C")]);
    indexer.rebuild();
    wait_found(&indexer, &["https://c.example/"]);

    // 録音中の間隔ごと
    indexer.set_browser_period(Duration::from_millis(50));
    indexer.set_recording_note(Some("note"));
    fixture.history(&chrome(), &[("https://d.example/", "ページ D")]);
    wait_found(&indexer, &["https://d.example/"]);
    fixture.history(&chrome(), &[("https://e.example/", "ページ E")]);
    wait_found(&indexer, &["https://e.example/"]);
    indexer.set_recording_note(None);
    settle();
    fixture.history(&chrome(), &[("https://f.example/", "ページ F")]);
    settle();
    assert_eq!(
        found(&indexer),
        ["https://e.example/"],
        "録音を止めたら読まない"
    );
}

// [IDX-023][IDX-030][IDX-083]
#[test]
fn removing_a_profile_or_turning_off_removes_its_pages() {
    let fixture = Fixture::new();
    fixture.history(
        &chrome(),
        &[
            ("https://same.example/", "ページ 共通"),
            ("https://chrome.example/", "ページ Chrome"),
        ],
    );
    let indexer = fixture.start(&[&chrome()]);
    wait_found(
        &indexer,
        &["https://chrome.example/", "https://same.example/"],
    );
    // 足して保存した時点で読む
    fixture.history(
        &edge(),
        &[
            ("https://same.example/", "ページ 共通"),
            ("https://edge.example/", "ページ Edge"),
        ],
    );
    select(&indexer, &[&chrome(), &edge()]);
    wait_found(
        &indexer,
        &[
            "https://chrome.example/",
            "https://edge.example/",
            "https://same.example/",
        ],
    );
    select(&indexer, &[&edge()]);
    assert_eq!(
        found(&indexer),
        ["https://edge.example/", "https://same.example/"],
        "外した直後から、外したプロファイルは探さない"
    );
    select(&indexer, &[]);
    assert!(found(&indexer).is_empty());
    let index_path = fixture.data().join(INDEX_FILE);
    wait_until("行の消去", || {
        let index = crate::search::SearchIndex::open_existing(&index_path).unwrap();
        [chrome(), edge()].iter().all(|p| {
            PageKind::ALL
                .iter()
                .all(|kind| index.count_pages(&p.key(), *kind).unwrap() == 0)
        })
    });
    // 再び選ぶと読み直す
    select(&indexer, &[&chrome()]);
    wait_found(
        &indexer,
        &["https://chrome.example/", "https://same.example/"],
    );
    indexer.disable();
    assert!(found(&indexer).is_empty());
    wait_until("消去", || indexer.status().state == IndexState::Off);
    assert!(!index_path.exists());
}

/// 書き込み中で読めないときは前の内容を残し、ほかの理由では消す。ほかのプロファイルは読む。
/// 理由は、索引の状態にも添える。
// [IDX-082][IDX-025][IDX-084]
#[test]
fn a_profile_being_written_keeps_its_previous_pages() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    fixture.history(&edge(), &[("https://e.example/", "ページ E")]);
    let indexer = fixture.start(&[&chrome(), &edge()]);
    wait_found(&indexer, &["https://a.example/", "https://e.example/"]);

    wait_read(&indexer);
    let history = fixture.profile_dir(&chrome()).join("History");
    std::fs::write(&history, b"").unwrap();
    indexer.set_recording_note(Some("note"));
    let writing = (chrome(), PageKind::History, ReadFailure::Writing);
    wait_until("書き込み中の理由", || {
        indexer.browser_failures().contains(&writing)
    });
    assert_eq!(
        found(&indexer),
        ["https://a.example/", "https://e.example/"]
    );

    std::fs::remove_file(&history).unwrap();
    indexer.set_recording_note(Some("note"));
    wait_found(&indexer, &["https://e.example/"]);
    wait_read(&indexer);
    assert_eq!(
        indexer.browser_failures(),
        [(chrome(), PageKind::History, ReadFailure::Missing)]
    );
    wait_until("状態の理由", || {
        indexer.status().browser
            == [BrowserFailure {
                browser: BrowserKind::Chrome,
                dir: "Default".into(),
                kind: PageKind::History,
                reason: ReadFailure::Missing,
            }]
    });
    // 読めるようになったら、理由を消す
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    indexer.set_recording_note(Some("note"));
    wait_found(&indexer, &["https://a.example/", "https://e.example/"]);
    wait_until("理由の消去", || {
        indexer.browser_failures().is_empty() && indexer.status().browser.is_empty()
    });
}

/// 索引に書けないあいだは反映せず、書けるようになったら反映する。
#[test]
fn pages_are_stored_after_the_index_becomes_writable() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    let indexer = fixture.start(&[&chrome()]);
    wait_found(&indexer, &["https://a.example/"]);
    wait_read(&indexer);
    let lock = rusqlite::Connection::open(fixture.data().join(INDEX_FILE)).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    fixture.history(&chrome(), &[("https://b.example/", "ページ B")]);
    indexer.set_recording_note(Some("note"));
    // ロックの解除を待つ時間（2 秒）を過ぎるまで
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(found(&indexer), ["https://a.example/"]);
    lock.execute_batch("ROLLBACK").unwrap();
    wait_found(&indexer, &["https://b.example/"]);
}

/// ログには、読み直しの開始と結果の件数と理由の種類だけを書く。
// [LOG-078]
#[test]
fn the_log_has_only_counts_and_failure_kinds() {
    let fixture = Fixture::new();
    fixture.history(
        &profile(BrowserKind::Chrome, "Secret Profile"),
        &[("https://private.example/path", "ページ 秘密の題名")],
    );
    write_bookmarks(
        &fixture
            .profile_dir(&profile(BrowserKind::Chrome, "Secret Profile"))
            .join("Bookmarks"),
        r#"[{"type":"folder","name":"秘密のフォルダ","children":[
            {"type":"url","name":"ページ 名前","url":"https://bookmark.example/"}]}]"#,
    );
    let log = DebugLog::open(fixture.data().join("logs")).unwrap();
    let indexer = fixture.spawn(Intervals::default());
    indexer.set_debug_log(log.clone());
    indexer.enable(Vec::new());
    select(
        &indexer,
        &[&profile(BrowserKind::Chrome, "Secret Profile"), &edge()],
    );
    wait_found(
        &indexer,
        &["https://bookmark.example/", "https://private.example/path"],
    );
    search_and_check(&indexer, &log, &fixture.data());
}

fn search_and_check(indexer: &Indexer, log: &DebugLog, data: &Path) {
    indexer.search_pages(&["秘密の検索語".to_string()], 8);
    let raw = std::fs::read_to_string(&log.files()[0]).unwrap();
    assert!(raw.contains("\"companion.browser.started\""), "{raw}");
    assert!(raw.contains("\"companion.browser.finished\""), "{raw}");
    assert!(raw.contains("\"profiles\":2"), "{raw}");
    for reason in ["unopenable", "writing", "copyFailed", "unsupported"] {
        assert!(raw.contains(&format!("\"{reason}\":0")), "{raw}");
    }
    assert!(raw.contains("\"history\":1"), "{raw}");
    assert!(raw.contains("\"bookmarks\":1"), "{raw}");
    // Edge のプロファイルは見つからない（履歴とブックマーク）
    assert!(raw.contains("\"missing\":2"), "{raw}");
    for banned in [
        "example",
        "秘密",
        "Secret Profile",
        "ページ",
        data.to_str().unwrap(),
    ] {
        assert!(!raw.contains(banned), "{banned} を書かない: {raw}");
    }
}

// [CMP-062]
#[test]
fn pages_sent_alike_do_not_crowd_out_other_pages() {
    let fixture = Fixture::new();
    let mut urls: Vec<String> = (0..9)
        .map(|i| format!("https://a.example/expense?tab={i}"))
        .collect();
    urls.push("https://z.example/expense".into());
    let pages: Vec<(&str, &str)> = urls.iter().map(|u| (u.as_str(), "経費のページ")).collect();
    fixture.history(&chrome(), &pages);
    let indexer = fixture.start(&[&chrome()]);
    wait_until("履歴の反映", || found(&indexer).len() == urls.len());
    let mut places: Vec<String> = crate::companion::candidates::search(
        &indexer,
        &["経費".to_string()],
        None,
        &[],
        None,
        now_ms(),
    )
    .iter()
    .map(|c| c.send_place())
    .collect();
    places.sort();
    assert_eq!(
        places,
        ["https://a.example/expense", "https://z.example/expense"]
    );
}

/// 画面は、読めなかった理由を、項目の名前と値で読み分ける。
// [IPC-003][IPC-004]
#[test]
fn browser_failures_are_serialized_with_the_names_the_screen_reads() {
    for (browser, browser_name) in [(BrowserKind::Chrome, "chrome"), (BrowserKind::Edge, "edge")] {
        for (kind, kind_name) in [
            (PageKind::History, "history"),
            (PageKind::Bookmark, "bookmark"),
        ] {
            for (reason, reason_name) in [
                (ReadFailure::Missing, "missing"),
                (ReadFailure::Unopenable, "unopenable"),
                (ReadFailure::Writing, "writing"),
                (ReadFailure::CopyFailed, "copyFailed"),
                (ReadFailure::Unsupported, "unsupported"),
            ] {
                let failure = BrowserFailure {
                    browser,
                    dir: "Profile 1".into(),
                    kind,
                    reason,
                };
                assert_eq!(
                    serde_json::to_value(failure).unwrap(),
                    serde_json::json!({
                        "browser": browser_name,
                        "dir": "Profile 1",
                        "kind": kind_name,
                        "reason": reason_name,
                    })
                );
            }
        }
    }
}

/// 写しのフォルダに残っているものの数。
fn copies_left(fixture: &Fixture) -> usize {
    std::fs::read_dir(fixture.data().join(COPY_DIR)).map_or(0, |entries| entries.count())
}

// [IDX-069]
#[test]
fn shutting_down_while_reading_waits_until_the_copy_is_removed() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    let indexer = fixture.spawn(Intervals::default());
    let (copied, waiting) = std::sync::mpsc::channel();
    indexer.on_browser_copy(move |_| {
        let _ = copied.send(());
        std::thread::sleep(Duration::from_secs(1));
    });
    indexer.enable(Vec::new());
    select(&indexer, &[&chrome()]);
    waiting.recv_timeout(WAIT).unwrap();
    assert_eq!(copies_left(&fixture), 1);
    assert!(indexer.shutdown_and_wait(WAIT));
    assert_eq!(copies_left(&fixture), 0);
}

/// 履歴を写している間も、録音の開始・索引の作り直し・検索は、読み終えるのを待たずに戻る。
// [IDX-081]
#[test]
fn reading_in_the_background_does_not_block_commands() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    let indexer = fixture.spawn(Intervals::default());
    let (copied, waiting) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    indexer.on_browser_copy(move |_| {
        let _ = copied.send(());
        let _ = released.lock().unwrap().recv_timeout(WAIT);
    });
    indexer.enable(Vec::new());
    select(&indexer, &[&chrome()]);
    waiting.recv_timeout(WAIT).unwrap();

    indexer.set_recording_note(Some("note"));
    indexer.set_recording_note(None);
    assert!(indexer.rebuild().is_some());
    assert!(found(&indexer).is_empty());
    assert!(!indexer.is_browser_idle(), "まだ読み終えていない");
    drop(release);
    wait_found(&indexer, &["https://a.example/"]);
}

/// 写しを作れないときは、前に読めた内容を残す。
// [IDX-082]
#[test]
fn a_profile_that_cannot_be_copied_keeps_its_previous_pages() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://a.example/", "ページ A")]);
    let indexer = fixture.start(&[&chrome()]);
    wait_found(&indexer, &["https://a.example/"]);
    // 写し先のフォルダと同じ名前のファイルがあると、写しを作れない
    let work = fixture.data().join(COPY_DIR);
    wait_read(&indexer);
    let _ = std::fs::remove_dir(&work);
    std::fs::write(&work, b"").unwrap();
    indexer.set_recording_note(Some("note"));
    let failed = (chrome(), PageKind::History, ReadFailure::CopyFailed);
    wait_until("写しを作れない理由", || {
        indexer.browser_failures().contains(&failed)
    });
    assert_eq!(found(&indexer), ["https://a.example/"]);
}

/// 検索が索引を読んでいて消し終えられないときは、読み終えた後に消し直す。
// [IDX-083]
#[test]
fn removal_is_retried_until_the_removed_pages_leave_the_files() {
    let fixture = Fixture::new();
    fixture.history(&chrome(), &[("https://secret.example/", "鸞のページ")]);
    let indexer = fixture.start(&[&chrome()]);
    wait_found(&indexer, &["https://secret.example/"]);
    let index_path = fixture.data().join(INDEX_FILE);
    let reader = rusqlite::Connection::open(&index_path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM pages", [], |row| row.get(0))
        .unwrap();
    let left = || {
        crate::search::store::index_files(&index_path)
            .iter()
            .any(|file| {
                let bytes = std::fs::read(file).unwrap_or_default();
                bytes.windows("鸞".len()).any(|w| w == "鸞".as_bytes())
            })
    };
    select(&indexer, &[]);
    // 検索の接続を待つ時間（2 秒）を過ぎるまで
    std::thread::sleep(Duration::from_millis(2500));
    assert!(left(), "読んでいる間は、書き込みの途中の内容に残る");
    reader.execute_batch("COMMIT").unwrap();
    wait_until("消し直し", || !left());
}
