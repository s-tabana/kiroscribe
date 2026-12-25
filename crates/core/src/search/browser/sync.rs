//! 履歴とブックマークを読み直すスレッド（IDX-023・IDX-081・IDX-082・IDX-030・IDX-083）。
//!
//! 読み直しは 1 本のスレッドで行い、同時に 2 つ始めない。読んだ内容は、索引の作業用のスレッドが反映する。
//! 反映し終えるまでを 1 回の読み直しとする。消せなかった履歴の写しは、このスレッドが時間をおいて消し直す。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::bookmarks::Bookmarks;
use super::{bookmarks, history, BrowserRoots, PageEntry, ProfileRef, ReadFailure};
use crate::debug_log::{DebugLog, LogEvent};
use crate::search::store::PageKind;
use crate::search::walk::is_link;
use crate::time::now_ms;

/// 録音中に読み直す間隔。
pub const RECORDING_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// 1 つのプロファイルの読み直しの結果。
pub(crate) struct ProfileRead {
    pub profile: ProfileRef,
    pub history: Result<Vec<PageEntry>, ReadFailure>,
    pub bookmarks: Result<Bookmarks, ReadFailure>,
}

/// 1 回の読み直しの結果。
pub(crate) struct Batch {
    /// 読み始めた時点の、選択の世代
    generation: u64,
    pub results: Vec<ProfileRead>,
}

/// 写した直後に呼ぶ処理。
#[cfg(test)]
type CopiedHook = Arc<dyn Fn(&Path) + Send + Sync>;

struct State {
    roots: BrowserRoots,
    selected: Vec<ProfileRef>,
    /// 選択を変えるたびに増やす
    generation: u64,
    /// 選択を外したプロファイルと、外した時点の世代（それより前に読み始めた結果は入れない）
    removed_at: HashMap<ProfileRef, u64>,
    /// 読み直すように頼まれている
    requested: bool,
    /// 読んでいるか、読んだ内容を反映し終えていない
    busy: bool,
    recording: bool,
    next_periodic: Option<Instant>,
    period: Duration,
    batches: VecDeque<Batch>,
    /// 索引の行を、選んでいるプロファイルに合わせて消す
    prune: bool,
    failures: BTreeMap<(ProfileRef, PageKind), ReadFailure>,
    /// 前の内容を消せていない行（検索に出さない）
    hidden: HashSet<(ProfileRef, PageKind)>,
    /// 消せなかった写しを、消し直す時刻
    cleanup_at: Option<Instant>,
    log: Option<DebugLog>,
    shutdown: bool,
    /// 写した直後に呼ぶ（テストで、読んでいる途中の状態を作る）
    #[cfg(test)]
    on_copied: Option<CopiedHook>,
}

impl State {
    /// 読み直しを頼む。
    fn request(&mut self) {
        self.requested = !self.selected.is_empty();
    }

    /// 読み直しの時点（録音の開始と、録音中の間隔）。前の読み直しが終わっていなければ、見送る。
    fn request_unless_busy(&mut self) {
        if !self.busy {
            self.request();
        }
    }
}

struct Inner {
    state: Mutex<State>,
    wake: Condvar,
    /// 履歴の写しを置くフォルダ
    work_dir: PathBuf,
    /// 消せなかった写しを、消し直すまでの時間
    cleanup_retry: Duration,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 残っている写しを消す。消せなければ、あとで消し直す。
    fn remove_copies(&self) {
        let removed = history::remove_copies(&self.work_dir);
        if let Err(err) = &removed {
            eprintln!("履歴の写しを消せません（あとで消し直します）: {err}");
        }
        self.state().cleanup_at = removed
            .is_err()
            .then(|| Instant::now() + self.cleanup_retry);
    }

    fn copied(&self, _snapshot: &Path) {
        #[cfg(test)]
        {
            let hook = self.state().on_copied.clone();
            if let Some(hook) = hook {
                hook(_snapshot);
            }
        }
    }
}

/// 読み直しのスレッドへの窓口。
pub(crate) struct BrowserSync {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl BrowserSync {
    /// 前回の起動で残った写しを消してから、スレッドを起こす。消せなかった写しは、`cleanup_retry` の後に消し直す。
    /// `notify` は、反映する内容ができたら呼ぶ。
    pub fn spawn(
        work_dir: PathBuf,
        cleanup_retry: Duration,
        notify: impl Fn() + Send + 'static,
    ) -> Self {
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                roots: BrowserRoots::default(),
                selected: Vec::new(),
                generation: 0,
                removed_at: HashMap::new(),
                requested: false,
                busy: false,
                recording: false,
                next_periodic: None,
                period: RECORDING_INTERVAL,
                batches: VecDeque::new(),
                prune: false,
                failures: BTreeMap::new(),
                hidden: HashSet::new(),
                cleanup_at: None,
                log: None,
                shutdown: false,
                #[cfg(test)]
                on_copied: None,
            }),
            wake: Condvar::new(),
            work_dir,
            cleanup_retry,
        });
        inner.remove_copies();
        let reader = inner.clone();
        let thread = std::thread::Builder::new()
            .name("browser-history".into())
            .spawn(move || run(&reader, notify))
            .expect("履歴を読むスレッドを起こせません");
        Self {
            inner,
            thread: Mutex::new(Some(thread)),
        }
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.inner.state());
        self.inner.wake.notify_all();
    }

    pub fn set_roots(&self, roots: BrowserRoots) {
        self.update(|state| state.roots = roots);
    }

    pub fn set_log(&self, log: DebugLog) {
        self.update(|state| state.log = Some(log));
    }

    #[cfg(test)]
    pub fn on_copied(&self, hook: impl Fn(&Path) + Send + Sync + 'static) {
        self.update(|state| state.on_copied = Some(Arc::new(hook)));
    }

    #[doc(hidden)]
    pub fn set_period(&self, period: Duration) {
        self.update(|state| {
            state.period = period;
            state.next_periodic = state.recording.then(|| Instant::now() + period);
        });
    }

    /// 読むプロファイルを決める（空なら読まない）。足したプロファイルがあれば読み直し、外したプロファイルの行は消す。
    pub fn select(&self, mut profiles: Vec<ProfileRef>) {
        profiles.retain(ProfileRef::has_plain_dir);
        profiles.sort();
        profiles.dedup();
        self.update(|state| {
            state.generation += 1;
            let generation = state.generation;
            for removed in state.selected.iter().filter(|p| !profiles.contains(p)) {
                state.removed_at.insert(removed.clone(), generation);
            }
            let added = profiles.iter().any(|p| !state.selected.contains(p));
            state.failures.retain(|(p, _), _| profiles.contains(p));
            state.hidden.retain(|(p, _)| profiles.contains(p));
            state.selected = profiles;
            state.prune = true;
            if added || state.selected.is_empty() {
                state.request();
            }
        });
    }

    /// 索引を空にしたので、読み直す（実行中の読み直しがあれば、その後に行う）。
    pub fn reload(&self) {
        self.update(State::request);
    }

    /// 録音の開始と終了。開始の時点と、録音中の間隔ごとに読み直す。
    pub fn set_recording(&self, recording: bool) {
        self.update(|state| {
            state.recording = recording;
            state.next_periodic = recording.then(|| Instant::now() + state.period);
            if recording {
                state.request_unless_busy();
            }
        });
    }

    pub fn selected(&self) -> Vec<ProfileRef> {
        self.inner.state().selected.clone()
    }

    pub fn hidden(&self) -> Vec<(ProfileRef, PageKind)> {
        self.inner.state().hidden.iter().cloned().collect()
    }

    pub fn failures(&self) -> Vec<(ProfileRef, PageKind, ReadFailure)> {
        self.inner
            .state()
            .failures
            .iter()
            .map(|((profile, kind), failure)| (profile.clone(), *kind, *failure))
            .collect()
    }

    /// 読み直しを終えているか（テストで、次の読み直しの時点を作る前に確かめる）。
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        let state = self.inner.state();
        !state.busy && !state.requested
    }

    /// 反映する内容があるか。
    pub fn has_pending(&self) -> bool {
        let state = self.inner.state();
        state.prune || !state.batches.is_empty()
    }

    /// 索引の行を選択に合わせて消す必要があれば、残すプロファイル。
    pub fn take_prune(&self) -> Option<Vec<ProfileRef>> {
        let mut state = self.inner.state();
        std::mem::take(&mut state.prune).then(|| state.selected.clone())
    }

    /// 行を消せなかったので、あとで消し直す。
    pub fn prune_again(&self) {
        self.inner.state().prune = true;
    }

    /// 反映する結果を取り出す。読み始めたあとに選択を外したプロファイルの結果は除く。
    pub fn take_batch(&self) -> Option<Batch> {
        let mut state = self.inner.state();
        let mut batch = state.batches.pop_front()?;
        batch.results.retain(|read| {
            state.selected.contains(&read.profile)
                && state
                    .removed_at
                    .get(&read.profile)
                    .is_none_or(|removed| *removed <= batch.generation)
        });
        Some(batch)
    }

    /// 反映できなかった結果を戻す。前の内容を消すはずだった行は、反映できるまで検索に出さない。
    pub fn put_back(&self, batch: Batch) {
        let mut state = self.inner.state();
        for read in &batch.results {
            let discards =
                |failure: Option<ReadFailure>| failure.is_some_and(ReadFailure::discards_previous);
            if discards(read.history.as_ref().err().copied()) {
                state
                    .hidden
                    .insert((read.profile.clone(), PageKind::History));
            }
            if discards(read.bookmarks.as_ref().err().copied()) {
                state
                    .hidden
                    .insert((read.profile.clone(), PageKind::Bookmark));
            }
        }
        state.batches.push_front(batch);
    }

    /// 1 回の読み直しを反映し終えた。読めなかった理由を置き換え、次の読み直しを始められるようにする。
    pub fn finished(&self, batch: &Batch) {
        self.update(|state| {
            for read in &batch.results {
                let reasons = [
                    (PageKind::History, read.history.as_ref().err().copied()),
                    (
                        PageKind::Bookmark,
                        match &read.bookmarks {
                            Ok(found) => found.notice,
                            Err(failure) => Some(*failure),
                        },
                    ),
                ];
                for (kind, reason) in reasons {
                    let key = (read.profile.clone(), kind);
                    state.hidden.remove(&key);
                    match reason {
                        Some(reason) => state.failures.insert(key, reason),
                        None => state.failures.remove(&key),
                    };
                }
            }
            state.busy = false;
        });
    }

    /// スレッドを止める（終わるのは待たない）。
    pub fn shutdown(&self) {
        self.update(|state| state.shutdown = true);
    }

    pub fn is_stopped(&self) -> bool {
        self.thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for BrowserSync {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

fn run(inner: &Inner, notify: impl Fn()) {
    loop {
        let mut state = inner.state();
        loop {
            if state.shutdown {
                // 消し直しを待っている写しがあれば、終わる前にもう一度消す
                let leftover = state.cleanup_at.is_some();
                drop(state);
                if leftover {
                    inner.remove_copies();
                }
                return;
            }
            let now = Instant::now();
            if state.cleanup_at.is_some_and(|at| now >= at) {
                drop(state);
                inner.remove_copies();
                state = inner.state();
                continue;
            }
            if state.next_periodic.is_some_and(|next| now >= next) {
                state.next_periodic = Some(now + state.period);
                state.request_unless_busy();
                continue;
            }
            if state.requested && !state.busy {
                break;
            }
            let deadline = [state.next_periodic, state.cleanup_at]
                .into_iter()
                .flatten()
                .min();
            state = match deadline {
                Some(next) => {
                    inner
                        .wake
                        .wait_timeout(state, next.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => inner.wake.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        }
        state.requested = false;
        state.busy = true;
        let generation = state.generation;
        let profiles = state.selected.clone();
        let roots = state.roots.clone();
        let log = state.log.clone();
        drop(state);

        if let Some(log) = &log {
            log.record(LogEvent::BrowserReadStarted {
                profiles: profiles.len(),
            });
        }
        let results = read_profiles(inner, &roots, profiles);
        if let Some(log) = &log {
            log.record(finished_event(&results));
        }
        inner.state().batches.push_back(Batch {
            generation,
            results,
        });
        notify();
    }
}

fn read_profiles(
    inner: &Inner,
    roots: &BrowserRoots,
    profiles: Vec<ProfileRef>,
) -> Vec<ProfileRead> {
    // 消せなかった写しがあれば、ここで消し直す
    let _ = history::remove_copies(&inner.work_dir);
    let mut results = Vec::new();
    for profile in profiles {
        {
            let state = inner.state();
            if state.shutdown {
                break;
            }
            // 読む前に選択を外したプロファイルは読まない
            if !state.selected.contains(&profile) {
                continue;
            }
        }
        let dir = roots
            .get(profile.browser)
            .map(|root| root.join(&profile.dir))
            .filter(|dir| !is_link(dir));
        let (history, bookmarks) = match dir {
            Some(dir) => (
                history::read_with(
                    &dir,
                    &inner.work_dir,
                    now_ms(),
                    || {},
                    |snapshot| inner.copied(snapshot),
                ),
                bookmarks::read(&dir),
            ),
            None => (Err(ReadFailure::Missing), Err(ReadFailure::Missing)),
        };
        results.push(ProfileRead {
            profile,
            history,
            bookmarks,
        });
    }
    // ここまでで写しは手放したので、残っていれば消せなかったもの
    let leftover = history::has_copies(&inner.work_dir);
    inner.state().cleanup_at = leftover.then(|| Instant::now() + inner.cleanup_retry);
    results
}

/// 読み直しの結果のログ。件数と、飛ばした理由の種類ごとの件数だけを持つ。
fn finished_event(results: &[ProfileRead]) -> LogEvent {
    let history = results
        .iter()
        .filter_map(|r| r.history.as_ref().ok())
        .map(Vec::len)
        .sum();
    let bookmarks = results
        .iter()
        .filter_map(|r| r.bookmarks.as_ref().ok())
        .map(|found| found.pages.len())
        .sum();
    let failures: Vec<ReadFailure> = results
        .iter()
        .flat_map(|read| {
            [
                read.history.as_ref().err().copied(),
                match &read.bookmarks {
                    Ok(found) => found.notice,
                    Err(failure) => Some(*failure),
                },
            ]
        })
        .flatten()
        .collect();
    let count = |kind| failures.iter().filter(|f| **f == kind).count();
    LogEvent::BrowserReadFinished {
        history,
        bookmarks,
        missing: count(ReadFailure::Missing),
        unopenable: count(ReadFailure::Unopenable),
        writing: count(ReadFailure::Writing),
        copy_failed: count(ReadFailure::CopyFailed),
        unsupported: count(ReadFailure::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, Receiver};

    use super::*;
    use crate::search::browser::history::tests::write_history;
    use crate::search::browser::BrowserKind;

    mod deadlines;

    const WAIT: Duration = Duration::from_secs(30);

    fn profile(dir: &str) -> ProfileRef {
        ProfileRef {
            browser: BrowserKind::Chrome,
            dir: dir.into(),
        }
    }

    fn spawn(dir: &std::path::Path) -> (BrowserSync, Receiver<()>) {
        let roots = BrowserRoots::from_local_app_data(dir);
        for name in ["Default", "Profile 1"] {
            write_history(
                &roots.chrome.clone().unwrap().join(name),
                &[("https://a.example/", "a", now_ms(), 1)],
            );
        }
        let (tx, rx) = channel();
        let sync = BrowserSync::spawn(dir.join("copy"), Duration::from_secs(3600), move || {
            let _ = tx.send(());
        });
        sync.set_roots(roots);
        (sync, rx)
    }

    fn read_dirs(batch: &Batch) -> Vec<&str> {
        batch
            .results
            .iter()
            .map(|read| read.profile.dir.as_str())
            .collect()
    }

    /// 読み始めたあとに選択を外したプロファイルの結果は、入れ直した後でも入れない。
    // [IDX-083]
    #[test]
    fn results_read_before_a_profile_was_removed_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (sync, ready) = spawn(dir.path());
        sync.select(vec![profile("Default"), profile("Profile 1")]);
        ready.recv_timeout(WAIT).unwrap();
        sync.select(vec![profile("Profile 1")]);
        sync.select(vec![profile("Default"), profile("Profile 1")]);
        let batch = sync.take_batch().unwrap();
        assert_eq!(read_dirs(&batch), ["Profile 1"]);
        sync.finished(&batch);
        // 外してから足したプロファイルは、読み直す
        ready.recv_timeout(WAIT).unwrap();
        let batch = sync.take_batch().unwrap();
        assert_eq!(read_dirs(&batch), ["Default", "Profile 1"]);
    }

    /// 反映し終えるまでは、次の読み直しを始めない。録音の時点は見送り、設定の保存と作り直しは後で行う。
    // [IDX-081]
    #[test]
    fn a_new_read_does_not_start_until_the_previous_one_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let (sync, ready) = spawn(dir.path());
        sync.select(vec![profile("Default")]);
        ready.recv_timeout(WAIT).unwrap();
        sync.set_recording(true);
        assert!(ready.recv_timeout(Duration::from_millis(300)).is_err());
        let batch = sync.take_batch().unwrap();
        sync.finished(&batch);
        assert!(
            ready.recv_timeout(Duration::from_millis(300)).is_err(),
            "見送った時点の読み直しは、後で行わない"
        );
        sync.set_recording(true);
        ready.recv_timeout(WAIT).unwrap();
        sync.reload();
        assert!(ready.recv_timeout(Duration::from_millis(300)).is_err());
        let batch = sync.take_batch().unwrap();
        sync.finished(&batch);
        ready.recv_timeout(WAIT).unwrap();
    }

    /// 書き戻した結果は先頭に残り、消すはずだった行は検索に出さない。
    #[test]
    fn rows_that_could_not_be_removed_are_hidden_until_applied() {
        let dir = tempfile::tempdir().unwrap();
        let (sync, ready) = spawn(dir.path());
        sync.select(vec![profile("ない")]);
        ready.recv_timeout(WAIT).unwrap();
        let batch = sync.take_batch().unwrap();
        sync.put_back(batch);
        assert_eq!(sync.hidden().len(), 2, "見つからない履歴とブックマークの行");
        let batch = sync.take_batch().unwrap();
        sync.finished(&batch);
        assert!(sync.hidden().is_empty());
        assert_eq!(sync.failures().len(), 2);
        sync.select(Vec::new());
        assert!(sync.failures().is_empty());
    }

    // [IDX-069]
    #[test]
    fn a_leftover_copy_is_removed_before_the_next_read() {
        let dir = tempfile::tempdir().unwrap();
        let (sync, ready) = spawn(dir.path());
        sync.select(vec![profile("Default")]);
        ready.recv_timeout(WAIT).unwrap();
        let batch = sync.take_batch().unwrap();
        sync.finished(&batch);
        let leftover = dir.path().join("copy").join("leftover");
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("History"), b"leftover").unwrap();
        sync.reload();
        ready.recv_timeout(WAIT).unwrap();
        assert!(!leftover.exists());
    }

    /// `dir` の中のファイルを消せなくする。手放すと、消せるようになる。
    struct Undeletable {
        #[cfg(unix)]
        dir: PathBuf,
        #[cfg(windows)]
        _held: std::fs::File,
    }

    impl Undeletable {
        fn new(dir: &Path) -> Self {
            let path = dir.join("held");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(path, b"x").unwrap();
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
                Self { dir: dir.into() }
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                let held = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .share_mode(0)
                    .open(path)
                    .unwrap();
                Self { _held: held }
            }
        }
    }

    #[cfg(unix)]
    impl Drop for Undeletable {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
    }

    #[track_caller]
    fn wait_removed(work: &Path) {
        let start = Instant::now();
        while history::has_copies(work) {
            assert!(start.elapsed() < WAIT, "写しの消し直しを待てませんでした");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 読み終えたときに消せなかった写しは、ブラウザをオフにした後も、消せるまで消し直す。
    // [IDX-069]
    #[test]
    fn a_copy_that_could_not_be_removed_is_removed_later() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, ready) = channel();
        let work = dir.path().join("copy");
        let sync = BrowserSync::spawn(work.clone(), Duration::from_millis(50), move || {
            let _ = tx.send(());
        });
        let roots = BrowserRoots::from_local_app_data(dir.path());
        write_history(
            &roots.chrome.clone().unwrap().join("Default"),
            &[("https://a.example/", "a", now_ms(), 1)],
        );
        sync.set_roots(roots);
        let held = Arc::new(Mutex::new(None));
        let holding = held.clone();
        sync.on_copied(move |snapshot| {
            *holding.lock().unwrap() = Some(Undeletable::new(snapshot));
        });
        sync.select(vec![profile("Default")]);
        ready.recv_timeout(WAIT).unwrap();
        let batch = sync.take_batch().unwrap();
        sync.finished(&batch);
        sync.select(Vec::new());
        std::thread::sleep(Duration::from_millis(300));
        assert!(history::has_copies(&work), "消せないあいだは残る");
        held.lock().unwrap().take();
        wait_removed(&work);
    }

    /// 起動時に消せなかった写しも、消せるまで消し直す。
    // [IDX-069]
    #[test]
    fn a_copy_that_could_not_be_removed_at_startup_is_removed_later() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("copy");
        let leftover = work.join("leftover");
        std::fs::create_dir_all(&leftover).unwrap();
        let held = Undeletable::new(&leftover);
        let _sync = BrowserSync::spawn(work.clone(), Duration::from_millis(50), || {});
        std::thread::sleep(Duration::from_millis(300));
        assert!(history::has_copies(&work), "消せないあいだは残る");
        drop(held);
        wait_removed(&work);
    }
}
