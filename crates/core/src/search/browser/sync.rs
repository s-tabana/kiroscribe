//! 履歴とブックマークを読み直すスレッド（IDX-023・IDX-030）。
//!
//! 読み直しは 1 本のスレッドで行い、同時に 2 つ始めない。読んだ内容は、索引の作業用のスレッドが反映する。
//! 反映し終えるまでを 1 回の読み直しとする。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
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
    log: Option<DebugLog>,
    shutdown: bool,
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
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 読み直しのスレッドへの窓口。
pub(crate) struct BrowserSync {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl BrowserSync {
    /// 前回の起動で残った写しを消してから、スレッドを起こす。`notify` は、反映する内容ができたら呼ぶ。
    pub fn spawn(work_dir: PathBuf, notify: impl Fn() + Send + 'static) -> Self {
        if let Err(err) = history::remove_copies(&work_dir) {
            eprintln!("前回の履歴の写しを消せません: {err}");
        }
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
                log: None,
                shutdown: false,
            }),
            wake: Condvar::new(),
            work_dir,
        });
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
                return;
            }
            let now = Instant::now();
            if let Some(next) = state.next_periodic.filter(|next| now >= *next) {
                state.next_periodic = Some(next.max(now - state.period) + state.period);
                state.request_unless_busy();
                continue;
            }
            if state.requested && !state.busy {
                break;
            }
            state = match state.next_periodic {
                Some(next) => {
                    inner
                        .wake
                        .wait_timeout(state, next - now)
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
                history::read(&dir, &inner.work_dir, now_ms()),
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
        unsupported: count(ReadFailure::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, Receiver};

    use super::*;
    use crate::search::browser::history::tests::write_history;
    use crate::search::browser::BrowserKind;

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
        let sync = BrowserSync::spawn(dir.join("copy"), move || {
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
    // [IDX-030]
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
    // [IDX-023]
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
    // [IDX-023]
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
}
