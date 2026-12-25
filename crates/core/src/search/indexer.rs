//! 資料の索引を裏で作り、フォルダの変更を見張って更新する。
//!
//! 索引への読み書きは、1 本の作業用のスレッドだけが行う。画面の操作と録音は止めない。
//! 相棒がオフのあいだは、索引を作らず、見張りもしない（オフにしたときは、索引の中身を消す）。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::browser::sync::{Batch, BrowserSync};
use super::browser::{history::COPY_DIR, BrowserKind, BrowserRoots, ProfileRef, ReadFailure};
use super::extract::{extract_within, Extracted};
use super::first_failure::FirstFailure;
use super::store::{
    erase_marker, index_files, inherit_suspension, is_search_suspended, remove_index_files,
    resume_search, search_during_rebuild, stamp_of_file, stop_search, suspend_search, Binding, Hit,
    NoteDoc, NoteHit, PageHit, PageKind, PageScope, SearchIndex,
};
use super::walk::{is_online_only, is_outside, FileEntry, FileId, Limits, Place, Root};
use crate::debug_log::{DebugLog, IndexFileOp, IndexSource, LogEvent};
use crate::error::{ErrorDiagnostic, ErrorKind};
use crate::time::now_ms;

/// 見張れないフォルダ（ネットワークのドライブなど）を見直す間隔。
pub const POLL_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// 見張っているフォルダそのものがあるかを確かめる間隔。Windows では、見張っているフォルダ自身を移したことは
/// 変更の知らせに含まれないため、ここで見つける。
pub const ROOT_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// 変更の知らせを受けてから、まとめて反映するまでの待ち時間（続けて届く知らせを 1 回にまとめる）。
pub const CHANGE_DEBOUNCE: Duration = Duration::from_secs(2);
/// 変更の知らせが途切れずに届き続けても、最初の知らせからこの時間がたったら反映する。
pub const MAX_CHANGE_DELAY: Duration = Duration::from_secs(10);
/// 索引の読み書きや消去を再試行する間隔。
pub const PURGE_RETRY: Duration = Duration::from_secs(60);
/// 進捗の通知を間引く間隔。
pub const EMIT_THROTTLE: Duration = Duration::from_millis(300);

/// 見直しの間隔。
#[derive(Debug, Clone, Copy)]
pub struct Intervals {
    /// 見張れないフォルダ・見つからないフォルダを見直す間隔
    pub poll: Duration,
    /// 見張っているフォルダそのものがあるかを確かめる間隔
    pub root_check: Duration,
    /// 索引の読み書きや消去を再試行する間隔
    pub purge_retry: Duration,
    /// 進捗の通知を間引く間隔
    pub emit: Duration,
}

impl Default for Intervals {
    fn default() -> Self {
        Self {
            poll: POLL_INTERVAL,
            root_check: ROOT_CHECK_INTERVAL,
            purge_retry: PURGE_RETRY,
            emit: EMIT_THROTTLE,
        }
    }
}

/// 探すフォルダ（保存する設定）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchFolder {
    pub path: String,
    /// 「中身を送らない」
    #[serde(default)]
    pub no_content: bool,
    /// 足したときに開いたフォルダの実体。これと同じフォルダ（同じ場所で作り直したものを含む）だけを索引に入れる。
    /// ない（実体を記録する前の設定・読めない値）ときは、利用者が選び直すまで、中身を読まない
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "place_or_none"
    )]
    pub place: Option<Place>,
}

impl SearchFolder {
    /// 選んだフォルダを開き、その実体を記録した探すフォルダにする。
    /// 文字に直せない名前（損なわずに保存できない）・リンク・フォルダでないもの・実際の場所を確かめられないものは、エラー。
    pub fn register(path: &Path) -> std::io::Result<SearchFolder> {
        let text = path.to_str().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "文字に直せない名前を含むフォルダは追加できません",
            )
        })?;
        let place = Root::open(path)?.place();
        if place.is_unverifiable() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "このフォルダは、実際の場所を確かめられないため追加できません",
            ));
        }
        Ok(SearchFolder {
            path: text.to_string(),
            no_content: false,
            place: Some(place),
        })
    }

    /// 登録済みの実体を選び直したときは、一覧と索引で使うパスを引き継ぐ。
    pub fn reselected(&self, chosen: &Self) -> Option<Self> {
        let (registered, selected) = self.place.as_ref().zip(chosen.place.as_ref())?;
        if self.path == chosen.path && registered == selected {
            return Some(self.clone());
        }
        #[cfg(windows)]
        {
            Some(Self {
                place: Some(registered.reselected(selected)?),
                ..self.clone()
            })
        }
        #[cfg(not(windows))]
        None
    }
}

/// 保存した実体を読む。読めない値は、記録していないものとして扱う（選び直すまで、中身を読まない）。
fn place_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Place>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexState {
    /// 相棒がオフで、索引を作っていない（索引の中身を消し終えている）
    Off,
    /// 相棒をオフにして、索引の中身を消している（消せないときは、消し終えるまで消し直す）
    Erasing,
    /// 索引を作っている・更新している
    Building,
    /// 索引ができている
    Ready,
}

/// 探すフォルダの一覧の 1 行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderStatus {
    pub path: String,
    pub no_content: bool,
    /// 索引に入っているファイルの件数
    pub files: usize,
    /// フォルダが見つからない（ドライブが外れているなど）
    pub missing: bool,
    /// ファイルが多く、一部だけを索引に入れている
    pub truncated: bool,
    /// 登録時の実体がないか、開いたフォルダの実際の場所を確認できない
    pub unconfirmed: bool,
}

/// 索引の状態（設定の欄に表示する）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStatus {
    pub state: IndexState,
    /// 作っている途中なら、調べ終えたファイルの数と、見つけたファイルの数
    pub done: usize,
    pub total: usize,
    /// 索引に入っているファイルの件数
    pub files: usize,
    /// 最後に索引を更新し終えた時刻
    pub updated_at: Option<i64>,
    pub folders: Vec<FolderStatus>,
    /// 履歴かブックマークを読めなかったプロファイルと、その理由
    pub browser: Vec<BrowserFailure>,
    /// 状態が変わるたびに増える番号（画面は、これが小さい古い状態で、新しい状態を上書きしない）
    pub revision: u64,
}

/// 読めなかったプロファイルの履歴かブックマーク 1 件（IDX-084）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserFailure {
    pub browser: BrowserKind,
    /// プロファイルのフォルダの名前
    pub dir: String,
    pub kind: PageKind,
    pub reason: ReadFailure,
}

type StatusCallback = Arc<dyn Fn(&IndexStatus) + Send + Sync>;

enum Command {
    /// 相棒がオンになった（または起動した）。索引を作り始める
    Enable(Vec<SearchFolder>),
    /// 相棒がオフになった。止めて、索引の中身を消す
    Disable,
    /// 探すフォルダの一覧が変わった
    SetFolders(Vec<SearchFolder>),
    /// 索引を空にして作り直す
    Rebuild,
}

enum Message {
    /// 画面の操作から来た命令と、そのときの世代
    Command(u64, Command),
    /// フォルダの中で変更があった（見張りの知らせ）
    Changed(PathBuf),
    /// 見張りが変更を取りこぼした（知らせのあふれ）。すべてのフォルダを調べ直す
    Rescan,
    /// 見張りに失敗した（見張りが止まったことがある）。見張り直して、すべてのフォルダを調べ直す
    WatchFailed,
    /// 過去のノートの索引を空にし、その世代で、すべてのノートを原本から読んで入れ直す
    ResetNotes(u64),
    /// ノートが保存された（原本から読み直して入れる）
    NoteChanged(String),
    /// ノートが削除された
    RemoveNote(String),
    SetDebugLog(DebugLog),
    /// 履歴とブックマークの読み直しの結果か、選択の変更がある
    Browser,
    #[cfg(test)]
    TestStep(Box<dyn FnOnce(&mut Worker) + Send>),
    #[cfg(test)]
    TestInspect(Box<dyn FnOnce(&Worker) + Send>),
    /// まとめる時間を待たずに、受け付けた変更を反映する
    #[cfg(test)]
    TestFlush,
    /// 作業用のスレッドを止める
    Shutdown,
}

struct Shared {
    status: IndexStatus,
    /// 読めなかったブラウザの資料（状態を知らせるたびに添える）
    browser_failures: Vec<BrowserFailure>,
    enabled: bool,
    /// 過去のノートの索引を作るか（相棒と「Kiroscribe の過去のノート」の両方がオン）
    notes: bool,
    /// 過去のノートの索引の世代（入れ直すたびに進める。古い世代の読み込みは反映しない）
    notes_generation: u64,
    /// 削除したノート（索引から消し終える前でも検索に出さず、あとから届いた古い中身も入れない）
    removed_notes: HashSet<String>,
    /// 録音中のノート（検索に出さない。索引には、録音が終わってから入れ直す）
    recording_note: Option<String>,
    /// ノートの索引を空にできず、古い行が残っているかもしれない（空にし直せるまで、ノートを探さない）
    notes_stale: bool,
    /// ノートの索引を空にし終えた世代。いまの世代と同じになるまで、ノートを探さない
    /// （前回の起動で消せなかった削除済みのノートなど、前の世代の行を出さない）
    notes_cleared: u64,
    /// 索引の行が原本より古いかもしれないノート（読む・書くのに失敗した。入れ直せるまで検索に出さない）
    unsynced_notes: HashSet<String>,
    /// 書き込めなかった資料をフォルダごとに記録する。再試行で反映できるまで検索から外す。
    file_retry: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// 登録を照合できないか、照合に合わないフォルダ（消去か再確認まで検索に出さない）
    hidden_folders: HashSet<PathBuf>,
    /// 一覧を読めなかったフォルダでは、再走査まで個別に確認した資料だけを探す。
    verified_files: HashMap<PathBuf, HashSet<PathBuf>>,
    folders: Vec<SearchFolder>,
    /// 命令を出すたびに増やす。作っている途中の処理は、これが変わったら途中でやめ、古い状態を知らせない
    generation: u64,
    /// 消去待ちの記録を使っている最新の作り直し。消し直しとは別に、資料を読み終えるまで記録を残す。
    rebuild_generation: Option<u64>,
    /// 作業用のスレッドが記録を消すまで、一覧から外した登録のパスを残す。
    discarded_folders: HashSet<PathBuf>,
}

impl Shared {
    /// 同じパスで別の実体を選び直したときは、前の件数や状態を引き継がない。
    fn replace_folders(&mut self, folders: Vec<SearchFolder>) {
        self.status.folders.retain(|row| {
            let before = self
                .folders
                .iter()
                .find(|f| f.path == row.path)
                .and_then(|f| f.place.as_ref());
            let after = folders
                .iter()
                .find(|f| f.path == row.path)
                .and_then(|f| f.place.as_ref());
            let keep = before
                .zip(after)
                .is_some_and(|(old, new)| old.same_registration(new));
            if !keep && self.enabled {
                self.discarded_folders.insert(PathBuf::from(&row.path));
            }
            keep
        });
        self.folders = folders;
        list_folders(self);
    }

    /// 検索を止める命令の戻り値には、上限超過などの表示だけを引き継ぐ。
    fn clear_counts(&mut self) {
        self.status.files = 0;
        for row in &mut self.status.folders {
            row.files = 0;
        }
    }

    fn set_status(&mut self, status: IndexStatus) {
        let revision = self.status.revision + 1;
        self.status = IndexStatus {
            revision,
            browser: self.browser_failures.clone(),
            ..status
        };
    }
}

/// 検索用の接続（作業用のスレッドとは別の接続。索引を作っている途中でも、待たずに探せるように）。
#[derive(Default)]
struct Reader {
    index: Option<SearchIndex>,
    /// 索引を空にする・消す処理のうち、終わっていないものの数（0 になるまで、検索用の接続を開かない。
    /// 開いたままだと、Windows では索引のファイルを消せない）
    blocks: usize,
}

/// 過去のノートの原本（アプリのノートのデータベース）。作業用のスレッドが、ノートを 1 件ずつ読む。
pub trait NoteSource: Send + Sync {
    /// すべてのノートの ID。読めなければエラー（あとで読み直す）。
    fn note_ids(&self) -> crate::error::Result<Vec<String>>;
    /// ノート 1 件の中身。削除されていれば None。一部でも読めなければエラー（あとで読み直す）。
    fn note(&self, note_id: &str) -> crate::error::Result<Option<NoteDoc>>;
}

type SharedSource = Arc<Mutex<Option<Arc<dyn NoteSource>>>>;

#[cfg(windows)]
type FolderSettings = Arc<Mutex<crate::Database>>;

struct Inner {
    tx: Sender<Message>,
    shared: Arc<Mutex<Shared>>,
    /// 状態の知らせ（`on_status`）と命令の順を守る。知らせの途中に出た命令は、知らせのあとに出たことになる
    order: Arc<Mutex<()>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    index_path: PathBuf,
    reader: Arc<Mutex<Reader>>,
    note_source: SharedSource,
    #[cfg(windows)]
    folder_settings: Option<FolderSettings>,
    /// 作業用のスレッドを止めたあとに手放し、読み直しのスレッドを止める
    browser: Arc<BrowserSync>,
}

impl Drop for Inner {
    /// 最後の窓口がなくなったら、作業用のスレッドを止めて、終わるまで待つ。
    fn drop(&mut self) {
        self.shared
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .generation += 1;
        let _ = self.tx.send(Message::Shutdown);
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            let _ = thread.join();
        }
    }
}

/// 資料の索引の作業用のスレッドへの窓口。
#[derive(Clone)]
pub struct Indexer {
    inner: Arc<Inner>,
}

impl Indexer {
    /// 作業用のスレッドを起こす。`on_status` は、状態が変わるたびに（作っている途中は間引いて）呼ぶ。
    /// `on_status` の中から、この窓口の命令（`enable` など）を呼ばない（状態を読む `status` は呼べる）。
    pub fn spawn(
        index_path: PathBuf,
        on_status: impl Fn(&IndexStatus) + Send + Sync + 'static,
    ) -> Self {
        Self::spawn_with(index_path, Limits::default(), on_status)
    }

    pub fn spawn_with(
        index_path: PathBuf,
        limits: Limits,
        on_status: impl Fn(&IndexStatus) + Send + Sync + 'static,
    ) -> Self {
        Self::spawn_with_intervals(index_path, limits, Intervals::default(), on_status)
    }

    pub fn spawn_with_intervals(
        index_path: PathBuf,
        limits: Limits,
        intervals: Intervals,
        on_status: impl Fn(&IndexStatus) + Send + Sync + 'static,
    ) -> Self {
        Self::start(
            index_path,
            limits,
            intervals,
            on_status,
            #[cfg(windows)]
            None,
        )
    }

    /// 確認した実際の場所をアプリの設定に保存する索引を起動する。
    #[cfg(windows)]
    pub fn spawn_with_folder_settings(
        index_path: PathBuf,
        intervals: Intervals,
        folder_settings: FolderSettings,
        on_status: impl Fn(&IndexStatus) + Send + Sync + 'static,
    ) -> Self {
        Self::start(
            index_path,
            Limits::default(),
            intervals,
            on_status,
            Some(folder_settings),
        )
    }

    fn start(
        index_path: PathBuf,
        limits: Limits,
        intervals: Intervals,
        on_status: impl Fn(&IndexStatus) + Send + Sync + 'static,
        #[cfg(windows)] folder_settings: Option<FolderSettings>,
    ) -> Self {
        let (tx, rx) = channel();
        let shared = Arc::new(Mutex::new(Shared {
            status: IndexStatus {
                state: IndexState::Off,
                done: 0,
                total: 0,
                files: 0,
                updated_at: None,
                folders: Vec::new(),
                browser: Vec::new(),
                revision: 0,
            },
            browser_failures: Vec::new(),
            enabled: false,
            notes: false,
            notes_generation: 0,
            removed_notes: HashSet::new(),
            recording_note: None,
            notes_stale: false,
            notes_cleared: 0,
            unsynced_notes: HashSet::new(),
            file_retry: BTreeMap::new(),
            hidden_folders: HashSet::new(),
            verified_files: HashMap::new(),
            folders: Vec::new(),
            generation: 0,
            rebuild_generation: None,
            discarded_folders: HashSet::new(),
        }));
        let order = Arc::new(Mutex::new(()));
        let reader = Arc::new(Mutex::new(Reader::default()));
        let note_source: SharedSource = Arc::new(Mutex::new(None));
        let mut worker = Worker::new(
            index_path.clone(),
            limits,
            intervals,
            shared.clone(),
            order.clone(),
            Arc::new(on_status),
            tx.clone(),
        );
        worker.reader = reader.clone();
        worker.note_source = note_source.clone();
        let notify = tx.clone();
        let work_dir = index_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(COPY_DIR);
        let browser = Arc::new(BrowserSync::spawn(
            work_dir,
            intervals.purge_retry,
            move || {
                let _ = notify.send(Message::Browser);
            },
        ));
        worker.browser = Some(browser.clone());
        #[cfg(windows)]
        {
            worker.folder_settings = folder_settings.clone();
        }
        let thread = std::thread::Builder::new()
            .name("search-index".into())
            .spawn(move || worker.run(rx))
            .expect("索引の作業用のスレッドを起こせません");
        Self {
            inner: Arc::new(Inner {
                tx,
                shared,
                order,
                thread: Mutex::new(Some(thread)),
                index_path,
                reader,
                note_source,
                #[cfg(windows)]
                folder_settings,
                browser,
            }),
        }
    }
}

impl Worker {
    fn new(
        index_path: PathBuf,
        limits: Limits,
        intervals: Intervals,
        shared: Arc<Mutex<Shared>>,
        order: Arc<Mutex<()>>,
        on_status: StatusCallback,
        tx: Sender<Message>,
    ) -> Self {
        let handled_generation = shared.lock().unwrap().generation;
        Worker {
            limits,
            intervals,
            index: None,
            handled_generation,
            rebuild_pending: false,
            shared,
            order,
            on_status,
            tx,
            watcher: None,
            watched: HashMap::new(),
            polled: Vec::new(),
            last_poll: Instant::now(),
            last_root_check: Instant::now(),
            last_emit: Instant::now(),
            truncated: HashMap::new(),
            missing: HashSet::new(),
            awaiting_scan: HashSet::new(),
            erasure: Erasure::Unknown,
            last_purge: Instant::now(),
            changes: 0,
            incomplete: HashMap::new(),
            scan_retry: BTreeSet::new(),
            count_retry: false,
            unverified: HashSet::new(),
            last_retry: Instant::now(),
            last_note_retry: Instant::now(),
            last_file_retry: Instant::now(),
            file_writes_paused_at: None,
            deferred_folders: BTreeSet::new(),
            last_reopen: Instant::now(),
            reopen_pending: false,
            // 前回の消去待ちと未完了の作り直しは、消し終えるまで検索しない。
            suspended: inherit_suspension(&index_path),
            rescan: false,
            unplaced: HashSet::new(),
            reader: Arc::new(Mutex::new(Reader::default())),
            note_source: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            folder_settings: None,
            pending_removals: BTreeSet::new(),
            notes_clear_pending: false,
            note_queue: VecDeque::new(),
            note_queue_paused: false,
            queue_generation: 0,
            list_pending: None,
            note_retry: BTreeSet::new(),
            debug_log: None,
            browser: None,
            browser_retry_at: None,
            open_failures: FirstFailure::default(),
            page_write_failures: FirstFailure::default(),
            note_write_failures: FirstFailure::default(),
            index_path,
        }
    }
}

impl Indexer {
    /// 共有の状態を変えて、命令を出す（同じ鍵の中で世代を進める。途中の処理が、古い状態を知らせないように）。
    /// 命令を出した時点の状態を返す。鍵を放したあとに読み直すと、作業用のスレッドの進み方で中身が変わるため。
    /// 命令を出さなかったときは None。
    fn command(&self, update: impl FnOnce(&mut Shared) -> Option<Command>) -> Option<IndexStatus> {
        let _order = self.inner.order.lock().unwrap();
        let mut shared = self.inner.shared.lock().unwrap();
        let command = update(&mut shared)?;
        shared.generation += 1;
        if matches!(command, Command::Rebuild) {
            shared.rebuild_generation = Some(shared.generation);
            record_suspension(&self.inner.index_path);
        }
        let _ = self
            .inner
            .tx
            .send(Message::Command(shared.generation, command));
        Some(shared.status.clone())
    }

    /// 索引の作成を開始し、命令を出した直後の状態を返す。
    pub fn enable(&self, folders: Vec<SearchFolder>) -> IndexStatus {
        self.command(|shared| {
            shared.enabled = true;
            shared.replace_folders(folders.clone());
            Some(Command::Enable(folders))
        })
        .expect("オンにする命令は、必ず出す")
    }

    /// 止めて、索引の中身を消す。消し終えるまでの状態は「消している」で、作業用のスレッドが消し終えてから「オフ」になる。
    /// 戻り値は、命令を出した直後の状態（「消している」）。
    pub fn disable(&self) -> IndexStatus {
        // 検索用の接続を閉じ、消し終えるまで開かせない（開いたままだと、Windows では索引のファイルを消せない）
        let mut reader = self.inner.reader.lock().unwrap();
        reader.index = None;
        reader.blocks += 1;
        // 読み直しを止める（読んでいる途中の結果は入れない）
        self.inner.browser.select(Vec::new());
        self.command(|shared| {
            shared.enabled = false;
            shared.discarded_folders.clear();
            shared.clear_counts();
            let status = IndexStatus {
                state: IndexState::Erasing,
                done: 0,
                total: 0,
                updated_at: None,
                ..shared.status.clone()
            };
            shared.set_status(status);
            Some(Command::Disable)
        })
        .expect("オフにする命令は、必ず出す")
    }

    /// 探すフォルダの一覧を変える（足した・外した）。相棒がオンなら、索引に反映する。
    /// 戻り値は、変えた直後の状態（相棒がオンなら「作っている」）。
    pub fn set_folders(&self, folders: Vec<SearchFolder>) -> IndexStatus {
        self.command(|shared| {
            shared.replace_folders(folders.clone());
            Some(Command::SetFolders(folders))
        })
        .expect("一覧を変える命令は、必ず出す")
    }

    /// 同じ実体を選び直したときに、保存した一覧を反映する。
    pub fn reselect_folder(
        &self,
        existing: &SearchFolder,
        folders: Vec<SearchFolder>,
    ) -> IndexStatus {
        let updated = self.command(|shared| {
            let row = shared
                .status
                .folders
                .iter()
                .find(|row| row.path == existing.path)?;
            if !row.unconfirmed && !row.missing {
                return None;
            }
            // 選び直した行だけ、確認前の件数と状態を引き継がない。
            shared.folders.retain(|folder| folder.path != existing.path);
            shared.replace_folders(folders.clone());
            Some(Command::SetFolders(folders.clone()))
        });
        if let Some(status) = updated {
            status
        } else if folders.contains(existing) {
            self.status()
        } else {
            self.set_folder_options(folders)
        }
    }

    /// 「中身を送らない」や、確認した実際の場所など、索引の中身に関わらない設定だけを変える。
    /// 調べ直さず、作っている途中の処理も止めない。状態（作っている・できている）と更新した時刻も変えない。
    /// 戻り値は、変えた直後の状態。
    pub fn set_folder_options(&self, folders: Vec<SearchFolder>) -> IndexStatus {
        let _order = self.inner.order.lock().unwrap();
        let mut shared = self.inner.shared.lock().unwrap();
        let mut status = shared.status.clone();
        for row in &mut status.folders {
            if let Some(folder) = folders.iter().find(|folder| folder.path == row.path) {
                row.no_content = folder.no_content;
            }
        }
        for folder in &mut shared.folders {
            if let Some(changed) = folders.iter().find(|changed| changed.path == folder.path) {
                folder.no_content = changed.no_content;
                #[cfg(windows)]
                if folder
                    .place
                    .as_ref()
                    .zip(changed.place.as_ref())
                    .is_some_and(|(before, after)| before.same_registration(after))
                {
                    folder.place.clone_from(&changed.place);
                }
            }
        }
        shared.set_status(status);
        shared.status.clone()
    }

    /// 索引を作り直す。戻り値は、命令を出した直後の状態（「作っている」）。相棒がオフなら何もしない（None）。
    pub fn rebuild(&self) -> Option<IndexStatus> {
        // 索引を空にするまで検索用の接続を閉じる。資料の読み直し中は検索できる。
        let mut reader = self.inner.reader.lock().unwrap();
        let status = self.command(|shared| {
            if !shared.enabled {
                return None;
            }
            shared.clear_counts();
            let status = IndexStatus {
                state: IndexState::Building,
                done: 0,
                total: 0,
                ..shared.status.clone()
            };
            shared.set_status(status);
            Some(Command::Rebuild)
        });
        if status.is_some() {
            reader.index = None;
            reader.blocks += 1;
        }
        status
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.shared.lock().unwrap().enabled
    }

    pub fn status(&self) -> IndexStatus {
        self.inner.shared.lock().unwrap().status.clone()
    }

    /// 資料の索引の作業用スレッドが使うデバッグ用のログを設定する。
    pub fn set_debug_log(&self, log: DebugLog) {
        self.inner.browser.set_log(log.clone());
        let _ = self.inner.tx.send(Message::SetDebugLog(log));
    }

    /// 履歴とブックマークを読むブラウザのフォルダを決める（決めるまでは読まない）。
    pub fn set_browser_roots(&self, roots: BrowserRoots) {
        self.inner.browser.set_roots(roots);
    }

    /// 履歴とブックマークを読むプロファイルを決める（空なら読まず、索引のブラウザの資料を消す）。
    /// 足したプロファイルがあれば読み直す。保存した設定のとおりに、[`super::browser::selected_profiles`] の値を渡す。
    pub fn set_browser_profiles(&self, profiles: Vec<ProfileRef>) {
        self.inner.browser.select(profiles);
        let _ = self.inner.tx.send(Message::Browser);
    }

    /// 録音中に読み直す間隔を変える（テスト用）。
    #[doc(hidden)]
    pub fn set_browser_period(&self, period: Duration) {
        self.inner.browser.set_period(period);
    }

    #[cfg(test)]
    pub(crate) fn is_browser_idle(&self) -> bool {
        self.inner.browser.is_idle()
    }

    #[cfg(test)]
    pub(crate) fn on_browser_copy(&self, hook: impl Fn(&Path) + Send + Sync + 'static) {
        self.inner.browser.on_copied(hook);
    }

    /// 読めなかったプロファイルの履歴かブックマークと、その理由。
    pub fn browser_failures(&self) -> Vec<(ProfileRef, PageKind, ReadFailure)> {
        self.inner.browser.failures()
    }

    /// 検索語で、ブラウザの履歴とブックマークのページを探す（相棒がオフなら、何も見つからない）。
    pub fn search_pages(&self, terms: &[String], limit: usize) -> Vec<PageHit> {
        self.with_pages(|index, scope| index.search_pages(terms, scope, limit).unwrap_or_default())
            .unwrap_or_default()
    }

    /// その URL のページが、いまも索引にあるか。
    pub fn has_page(&self, url: &str) -> bool {
        self.with_pages(|index, scope| index.contains_page(url, scope).unwrap_or(false))
            .unwrap_or(false)
    }

    /// 選んでいるプロファイルのページを対象に、索引を読む。
    fn with_pages<T>(&self, read: impl FnOnce(&SearchIndex, &PageScope<'_>) -> T) -> Option<T> {
        let mut reader = self.inner.reader.lock().unwrap();
        let enabled = self.inner.shared.lock().unwrap().enabled;
        let profiles: Vec<String> = self
            .inner
            .browser
            .selected()
            .iter()
            .map(ProfileRef::key)
            .collect();
        if profiles.is_empty() {
            return None;
        }
        let hidden: Vec<(String, PageKind)> = self
            .inner
            .browser
            .hidden()
            .into_iter()
            .map(|(profile, kind)| (profile.key(), kind))
            .collect();
        let index = self.read_index(&mut reader, enabled)?;
        Some(read(
            index,
            &PageScope {
                profiles: &profiles,
                hidden: &hidden,
            },
        ))
    }

    /// 過去のノートの索引を作るかを決め、ノートの索引を空にする。戻り値は、入れ直しの世代。
    /// 作るなら、作業用のスレッドが、原本（[`Indexer::set_note_source`]）からすべてのノートを 1 件ずつ読んで入れる。
    /// 同じ鍵の中で世代を進めるので、空にし終えるまで、前の世代の行は検索に出ない。
    pub fn set_notes(&self, on: bool) -> u64 {
        let mut shared = self.inner.shared.lock().unwrap();
        shared.notes = on;
        shared.notes_generation += 1;
        let generation = shared.notes_generation;
        // 世代を進めたのと同じ鍵の中で送る（世代の順と、命令の順をそろえる）
        let _ = self.inner.tx.send(Message::ResetNotes(generation));
        generation
    }

    /// 過去のノートの原本を決める（ノートの索引を作る前に呼ぶ）。
    pub fn set_note_source(&self, source: Arc<dyn NoteSource>) {
        *self.inner.note_source.lock().unwrap() = Some(source);
    }

    /// 過去のノートの索引を作っているか。
    pub fn notes_enabled(&self) -> bool {
        let shared = self.inner.shared.lock().unwrap();
        shared.enabled && shared.notes
    }

    /// 保存されたノートを、原本から読み直して索引に反映する（ノートの索引を作っていなければ何もしない）。
    pub fn note_saved(&self, note_id: &str) {
        if self.notes_enabled() {
            let _ = self
                .inner
                .tx
                .send(Message::NoteChanged(note_id.to_string()));
        }
    }

    /// 削除したノートを、すぐに検索から外し、索引から消す（消せなければ、消し直す間隔で消し直す）。
    pub fn note_removed(&self, note_id: &str) {
        self.inner
            .shared
            .lock()
            .unwrap()
            .removed_notes
            .insert(note_id.to_string());
        let _ = self.inner.tx.send(Message::RemoveNote(note_id.to_string()));
    }

    /// 録音中のノートを決める（録音中のあいだ、そのノートを検索に出さない）。
    pub fn set_recording_note(&self, note_id: Option<&str>) {
        self.inner.shared.lock().unwrap().recording_note = note_id.map(str::to_string);
        // 録音を始めた時点と、録音中の間隔ごとに、履歴とブックマークを読み直す
        self.inner.browser.set_recording(note_id.is_some());
    }

    /// 検索語で、指定したフォルダと過去のノートを探す（相棒がオフなら、何も見つからない）。
    /// `exclude_note` は除くノート（録音中のノート）。
    pub fn search(
        &self,
        terms: &[String],
        exclude_note: Option<&str>,
        limit: usize,
    ) -> (Vec<Hit>, Vec<NoteHit>) {
        self.search_by(terms, exclude_note, limit, |_| ())
    }

    /// [`Indexer::search`] と同じく探し、過去のノートは `note_key` の大きい順に並べてから `limit` 件にする。
    /// 録音中のノートと、削除したノートは、索引から消し終える前でも返さない。
    pub fn search_by<K: Ord>(
        &self,
        terms: &[String],
        exclude_note: Option<&str>,
        limit: usize,
        note_key: impl Fn(&NoteHit) -> K,
    ) -> (Vec<Hit>, Vec<NoteHit>) {
        // 接続の鍵を持ってからオンかを読む（オフにする処理が接続を閉じたあとに、開き直さないように）
        let mut reader = self.inner.reader.lock().unwrap();
        let (enabled, notes, exclude, scope, exclude_files, verified) = {
            let shared = self.inner.shared.lock().unwrap();
            let mut exclude: Vec<String> = shared.removed_notes.iter().cloned().collect();
            exclude.extend(shared.unsynced_notes.iter().cloned());
            exclude.extend(shared.recording_note.iter().cloned());
            exclude.extend(exclude_note.map(str::to_string));
            // ノートは、いまの世代の索引を空にし終えてから探す
            let notes = shared.notes
                && !shared.notes_stale
                && shared.notes_cleared == shared.notes_generation;
            // フォルダの資料は、いま登録しているフォルダの、足したときの実体から読んだ行だけを探す
            let scope: Vec<(String, String)> = shared
                .folders
                .iter()
                .filter(|f| !shared.hidden_folders.contains(Path::new(&f.path)))
                .filter_map(|f| Some((f.path.clone(), f.place.as_ref()?.binding_key())))
                .collect();
            let exclude_files: Vec<PathBuf> =
                shared.file_retry.values().flatten().cloned().collect();
            (
                shared.enabled,
                notes,
                exclude,
                scope,
                exclude_files,
                shared.verified_files.clone(),
            )
        };
        let Some(index) = self.read_index(&mut reader, enabled) else {
            return (Vec::new(), Vec::new());
        };
        let hits = index
            .search_in_excluding(terms, &scope, &exclude_files, &verified, limit)
            .unwrap_or_default();
        let note_hits = if notes {
            index
                .search_notes_by(terms, &exclude, limit, note_key)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (hits, note_hits)
    }

    fn read_index<'a>(&self, reader: &'a mut Reader, enabled: bool) -> Option<&'a SearchIndex> {
        // 索引を空にする・消す処理の途中は、接続を開かない
        if !enabled || reader.blocks > 0 || !self.inner.index_path.exists() {
            return None;
        }
        // 消去待ちの索引は、接続を持ち続けない（消すのを妨げないように）
        if is_search_suspended(&self.inner.index_path) {
            reader.index = None;
            return None;
        }
        // 索引のファイルが消されて作り直されていたら、開き直す
        if !reader.index.as_ref().is_some_and(SearchIndex::is_current) {
            reader.index = SearchIndex::open_existing(&self.inner.index_path).ok();
        }
        reader.index.as_ref()
    }

    /// 保存結果のパスを、いまの索引とフォルダの実体で確認し、既定のアプリに渡す実際の場所を返す。
    pub fn file_to_open(&self, path: &Path) -> Option<PathBuf> {
        let folder = {
            let shared = self.inner.shared.lock().unwrap();
            shared
                .folders
                .iter()
                .find(|folder| path.starts_with(&folder.path))
                .cloned()?
        };
        let place = folder.place.as_ref()?;
        let root = Root::open(Path::new(&folder.path)).ok()?;
        let opened = root.place();
        if !place.admits_place(&opened) {
            return None;
        }
        let real = root.real_file_path(path, Limits::default())?;
        #[cfg(windows)]
        refresh_place(
            self.inner.folder_settings.as_ref(),
            &self.inner.shared,
            root.path(),
            place,
            &opened,
        );
        let mut reader = self.inner.reader.lock().unwrap();
        let shared = self.inner.shared.lock().unwrap();
        let current = shared
            .folders
            .iter()
            .find(|current| current.path == folder.path)?
            .place
            .as_ref()?;
        if shared.hidden_folders.contains(root.path())
            || shared
                .file_retry
                .get(root.path())
                .is_some_and(|files| files.contains(path))
            || shared
                .verified_files
                .get(root.path())
                .is_some_and(|files| !files.contains(path))
            || !current.same_registration(place)
            || !current.admits_place(&opened)
        {
            return None;
        }
        let index = self.read_index(&mut reader, shared.enabled)?;
        index
            .contains_bound_file(path, root.path(), &binding_of(current, root.id()))
            .ok()?
            .then(|| default_app_path(&real))
    }

    /// 作業用のスレッドを止める（終わるのは待たない。最後の窓口がなくなったときは、終わるまで待つ）。
    pub fn shutdown(&self) {
        self.inner.shared.lock().unwrap().generation += 1;
        self.inner.browser.shutdown();
        let _ = self.inner.tx.send(Message::Shutdown);
    }

    /// 作業用のスレッドを止めて、`timeout` まで終わるのを待つ。終わったら true。
    pub fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        self.shutdown();
        let start = Instant::now();
        let mut thread = self.inner.thread.lock().unwrap();
        loop {
            let finished = match thread.as_ref() {
                None => true,
                Some(handle) if handle.is_finished() => {
                    let _ = thread.take().map(JoinHandle::join);
                    true
                }
                Some(_) => false,
            };
            // 読み直しのスレッドは、読み終えて写しを消してから止まる
            if finished && self.inner.browser.is_stopped() {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn default_app_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(unc) = path.to_str().and_then(ordinary_unc_path) {
        return unc.into();
    }
    dunce::simplified(path).to_path_buf()
}

#[cfg(any(windows, test))]
fn ordinary_unc_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\UNC\")?;
    // 通常の UNC パスの長さは、先頭の 2 つの区切りと末尾の NUL を含めて 260 コード単位まで。
    if 2 + rest.encode_utf16().count() + 1 > 260 {
        return None;
    }
    let mut parts = rest.splitn(3, '\\');
    let server = parts.next()?;
    let share = parts.next()?;
    let file = parts.next()?;
    if valid_unc_component(server)
        && valid_unc_component(share)
        && file
            .split('\\')
            .all(|name| valid_unc_component(name) && !reserved_dos_name(name))
    {
        Some(format!(r"\\{rest}"))
    } else {
        None
    }
}

#[cfg(any(windows, test))]
fn valid_unc_component(name: &str) -> bool {
    !name.is_empty()
        && name.encode_utf16().count() <= 255
        && !name.ends_with([' ', '.'])
        && !name.bytes().any(|b| {
            matches!(
                b,
                0..=31 | b'<' | b'>' | b':' | b'"' | b'/' | b'|' | b'?' | b'*'
            )
        })
}

#[cfg(any(windows, test))]
fn reserved_dos_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn record_suspension(path: &Path) {
    if let Err(err) = suspend_search(path) {
        eprintln!("資料の索引の消去待ちを記録できません（このあいだは検索しません）: {err}");
    }
}

fn remove_suspension(path: &Path) -> bool {
    match resume_search(path) {
        Ok(()) => true,
        Err(err) => {
            eprintln!("資料の索引の消去待ちの記録を消せません（あとで消し直します）: {err}");
            false
        }
    }
}

/// ブラウザの資料の書き込みの単位（プロファイルと、履歴かブックマーク。None は選択から外した行の削除）。
type PageKey = Option<(String, PageKind)>;

struct Worker {
    index_path: PathBuf,
    limits: Limits,
    intervals: Intervals,
    index: Option<SearchIndex>,
    /// 最後に処理した命令の世代。処理待ちの命令がある間は、変更の反映と再試行を見送る。
    handled_generation: u64,
    /// 後の命令に引き継いだ作り直しで、索引を空にするまで検索用の接続を止める。
    rebuild_pending: bool,
    shared: Arc<Mutex<Shared>>,
    order: Arc<Mutex<()>>,
    on_status: StatusCallback,
    tx: Sender<Message>,
    watcher: Option<notify::RecommendedWatcher>,
    /// 見張っているフォルダと、見張り始めたときのフォルダの識別子（同じ名前で作り直されたことを見つける）
    watched: HashMap<PathBuf, FileId>,
    /// 見張れないので、見直すフォルダ（ネットワークのドライブ・見つからなくなったフォルダ）
    polled: Vec<PathBuf>,
    last_poll: Instant,
    last_root_check: Instant,
    last_emit: Instant,
    /// 上限を超えたフォルダと、調べたときの識別子。
    truncated: HashMap<PathBuf, FileId>,
    missing: HashSet<PathBuf>,
    /// 復帰、選び直し、実体の変更を確認してから走査を終えていないフォルダ。
    /// 別の命令で走査が中断しても引き継ぐ。
    awaiting_scan: HashSet<PathBuf>,
    /// 索引を消し終えたか
    erasure: Erasure,
    last_purge: Instant,
    /// 索引に書いた回数（変わったファイルがあったときだけ、更新した時刻を進める）
    changes: u64,
    /// 中を読めなかったフォルダがあり、調べ切れていないフォルダ（見直しの間隔で調べ直す）
    incomplete: HashMap<PathBuf, FileId>,
    /// 索引の既存行を読めなかったフォルダだけを再走査する。
    scan_retry: BTreeSet<PathBuf>,
    /// 件数の集計に失敗した場合は、変更の通知がなくても数え直す。
    count_retry: bool,
    /// 出どころを確かめられない行を消せなかったフォルダ（検索には出さず、消し直す間隔で消し直す。
    /// 起動し直したあとは、索引の記録から同じことが分かる）
    unverified: HashSet<PathBuf>,
    last_retry: Instant,
    last_note_retry: Instant,
    last_file_retry: Instant,
    /// 反映を見送った資料の位置と原因。ロックのときだけフォルダの登録も見送る。
    file_writes_paused_at: Option<(PathBuf, PathBuf, ErrorKind)>,
    /// ロックで登録や削除を見送ったフォルダ。資料と同じ間隔で調べ直す。
    deferred_folders: BTreeSet<PathBuf>,
    last_reopen: Instant,
    /// 索引を開けなかった（書き込みのロック・容量不足・版の移行の失敗など。壊れてはいない）。開き直す間隔で開き直し、
    /// 開けたら一覧と照らし合わせて読み直す（ファイルは消さない）
    reopen_pending: bool,
    /// 起動時に消去待ちの記録があったか、索引を消し直す必要がある。
    /// 受け付けた作り直しだけで記録がある間は、消し直しの対象にしない。
    suspended: bool,
    /// 索引を空にしたので、すべてのフォルダを読み直す
    rescan: bool,
    /// 開いたときに実際の場所が取れず、足したときと同じ場所かを確かめられないフォルダ（中身を読まず、選び直してもらう）
    unplaced: HashSet<PathBuf>,
    /// 検索用の接続（索引を空にする・消すあいだは閉じて、開かせない）
    reader: Arc<Mutex<Reader>>,
    note_source: SharedSource,
    #[cfg(windows)]
    folder_settings: Option<FolderSettings>,
    /// 索引から消せなかった、削除したノート（消し直す間隔で消し直す。そのあいだも検索には出さない）
    pending_removals: BTreeSet<String>,
    /// ノートの索引を空にできなかった（消し直す間隔で空にし直し、空にできたら入れ直す）
    notes_clear_pending: bool,
    /// 入れ直している途中の、まだ読んでいないノートの ID（`queue_generation` の世代のもの。1 件ずつ読む）
    note_queue: VecDeque<String>,
    /// ロック中か索引を開けないときは、次の再試行までノートの追加と削除を見送る。
    note_queue_paused: bool,
    /// 入れ直しを始めたノートの世代。走査中に受け付けた同じ世代の命令を二重に処理しない。
    queue_generation: u64,
    /// 一覧を読めず、入れ直しを始められていない世代（読み直す間隔で読み直す）
    list_pending: Option<u64>,
    /// 読めなかった・書けなかったノート（読み直す間隔で、原本から読み直す。そのあいだは検索に出さない）
    note_retry: BTreeSet<String>,
    debug_log: Option<DebugLog>,
    /// 履歴とブックマークの読み直し
    browser: Option<Arc<BrowserSync>>,
    /// 読み直した内容を索引に反映できず、あとで反映する（反映を試みた時刻）
    browser_retry_at: Option<Instant>,
    /// 索引を開けない失敗の記録
    open_failures: FirstFailure<()>,
    /// ブラウザの資料の書き込みの失敗の記録
    page_write_failures: FirstFailure<PageKey>,
    /// 過去のノートの書き込みの失敗の記録（None はノートの索引の消去）
    note_write_failures: FirstFailure<Option<String>>,
}

/// 探すフォルダの行を、どの実体から読むかの記録（足したときの実体と、開いたフォルダの識別子）。
fn binding_of(place: &Place, root: FileId) -> Binding {
    Binding {
        place: place.binding_key(),
        root: format!("{}:{}", root.0, root.1),
    }
}

/// 保存に成功してから、索引の作業用のスレッドとファイルを開く処理が参照する実体を更新する。
#[cfg(windows)]
fn refresh_place(
    db: Option<&FolderSettings>,
    shared: &Mutex<Shared>,
    root: &Path,
    before: &Place,
    opened: &Place,
) {
    let Some((db, after)) = db.zip(before.refreshed(opened)) else {
        return;
    };
    // 一覧を変更する操作と同じ順でロックする。選び直す前や外す前に開いたフォルダの実体は保存しない。
    let db = db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut shared = shared.lock().unwrap();
    if !shared.enabled {
        return;
    }
    let matches = |folder: &SearchFolder| {
        Path::new(&folder.path) == root && folder.place.as_ref() == Some(before)
    };
    let Some(folder) = shared.folders.iter_mut().find(|folder| matches(folder)) else {
        return;
    };
    let save = || {
        let mut folders = db.load_search_folders()?;
        let Some(saved) = folders.iter_mut().find(|folder| matches(folder)) else {
            return Ok(false);
        };
        saved.place = Some(after.clone());
        db.save_search_folders(&folders)?;
        Ok::<_, crate::CoreError>(true)
    };
    match save() {
        Ok(true) => folder.place = Some(after),
        Ok(false) => (),
        Err(_) => eprintln!(
            "探すフォルダの実際の場所を保存できません（次に確かめたときに保存し直します）"
        ),
    }
}

/// ネットワークのドライブ（UNC のパス `\\server\share` か、ネットワークに割り当てたドライブ）か。
/// 変更の知らせが届かないことがあるので、見張らずに見直す。
fn is_network_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if text.starts_with("\\\\") || text.starts_with("//") {
        return true;
    }
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
        use std::path::Prefix;
        match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => return true,
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root: Vec<u16> = format!("{}:\\", letter as char)
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                // DRIVE_REMOTE（4）: ネットワークに割り当てたドライブ
                return unsafe {
                    windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr())
                } == 4;
            }
            _ => {}
        }
    }
    false
}

/// 索引を消し終えたか。「オフ」を知らせるのは、消し終えたときだけ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Erasure {
    /// 索引に中身があるかもしれない（起動した直後・索引を開いた・作った・作り直したあと）
    Unknown,
    /// 消し終えた（索引のファイルを消したか、中身を空にした）
    Erased,
    /// 消せなかった（あとで消し直す）
    Pending,
}

/// 索引に入れる中身を読む。クラウドにだけあるファイルは、ダウンロードさせないよう読まない（読む直前にも確かめる）。
/// 探すフォルダ `root` の中に、リンクをたどらずに届かなくなっていたら None（索引に入れない）。
fn read_content(root: &Root, file: &FileEntry, max_bytes: u64) -> Option<Extracted> {
    #[cfg(test)]
    if let Some(action) = tests::ON_CONTENT_READ.take() {
        action();
    }
    #[cfg(test)]
    tests::CONTENT_READS.with_borrow_mut(|reads| {
        if let Some(paths) = reads {
            paths.push(file.path.clone());
        }
    });
    if file.online_only || is_online_only(&file.path) {
        return root.contains_file(&file.path).then(Extracted::name_only);
    }
    extract_within(root, &file.path, file.kind, max_bytes)
}

impl Worker {
    /// 読めるノートか再試行する資料があれば、命令と通知を確認してから 1 件処理する。
    fn receive_timeout(&self, timeout: Duration, retrying_files: bool) -> Duration {
        let note_ready = !self.note_queue.is_empty() && !self.note_queue_paused;
        if note_ready || retrying_files {
            Duration::ZERO
        } else {
            timeout
        }
    }

    /// 変更通知がないときは、保留中の処理に合わせて待ち時間を短くする。
    fn idle_timeout(&self) -> Duration {
        let normal = self.intervals.root_check.min(self.intervals.poll);
        if self.erasure == Erasure::Pending
            || !self.unverified.is_empty()
            || self.suspended
            || self.count_retry
            || !self.scan_retry.is_empty()
            || self.notes_need_retry()
            || !self.deferred_folders.is_empty()
            || !self.shared.lock().unwrap().file_retry.is_empty()
            || self.reopen_pending
            || self.browser_retry_at.is_some()
        {
            normal.min(self.intervals.purge_retry)
        } else {
            normal
        }
    }

    fn retry_reads(&mut self, last_read_retry: &mut Instant) {
        let handled_generation = self.handled_generation;
        if (self.count_retry || !self.scan_retry.is_empty())
            && last_read_retry.elapsed() >= self.intervals.purge_retry
            && self.enabled_generation() == Some(handled_generation)
        {
            // 再走査の完了通知でも全件を数え直す。
            if self.scan_retry.is_empty() {
                self.emit_changed_counts(handled_generation, None);
            } else {
                let folders = std::mem::take(&mut self.scan_retry);
                self.apply_changes(folders);
            }
            *last_read_retry = Instant::now();
        }
    }

    fn run(mut self, rx: Receiver<Message>) {
        let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
        let mut pending_since: Option<Instant> = None;
        let mut watch_failed = false;
        let mut file_retries = VecDeque::new();
        let mut retried_files_changed = false;
        let mut last_read_retry = Instant::now();
        // 最後に変更の知らせを受けた時刻（知らせが途切れて CHANGE_DEBOUNCE たったら反映する）
        let mut last_change = Instant::now();
        loop {
            let timeout = match pending_since {
                None => self.idle_timeout(),
                Some(since) => CHANGE_DEBOUNCE
                    .saturating_sub(last_change.elapsed())
                    .min(MAX_CHANGE_DELAY.saturating_sub(since.elapsed())),
            };
            let received = rx.recv_timeout(self.receive_timeout(timeout, !file_retries.is_empty()));
            if matches!(
                received,
                Ok(Message::Rescan | Message::WatchFailed | Message::Changed(_))
            ) {
                last_change = Instant::now();
            }
            let flush = match received {
                Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                    self.set_rebuild_pending(false);
                    return;
                }
                #[cfg(test)]
                Ok(Message::TestInspect(check)) => {
                    check(&self);
                    continue;
                }
                #[cfg(test)]
                Ok(Message::TestStep(step)) => {
                    step(&mut self);
                    false
                }
                #[cfg(test)]
                Ok(Message::TestFlush) => true,
                Ok(Message::Rescan) => {
                    pending.extend(
                        self.folders()
                            .iter()
                            .map(|folder| PathBuf::from(&folder.path)),
                    );
                    pending_since.get_or_insert_with(Instant::now).elapsed() >= MAX_CHANGE_DELAY
                }
                Ok(Message::WatchFailed) => {
                    // 見張りが止まったことがある（Windows では、見張りに失敗すると自分で見張りを外す）。
                    // 反映するときに見張り直して、すべて調べ直す（失敗が続いても、見張り直すのは反映ごとに 1 回）
                    watch_failed = true;
                    pending.extend(
                        self.folders()
                            .iter()
                            .map(|folder| PathBuf::from(&folder.path)),
                    );
                    pending_since.get_or_insert_with(Instant::now).elapsed() >= MAX_CHANGE_DELAY
                }
                Ok(Message::Changed(path)) => {
                    pending.insert(path);
                    // 知らせが続いても、最初の知らせから MAX_CHANGE_DELAY たったら反映する
                    pending_since.get_or_insert_with(Instant::now).elapsed() >= MAX_CHANGE_DELAY
                }
                Ok(Message::ResetNotes(generation)) => {
                    self.reset_notes(generation);
                    false
                }
                Ok(Message::NoteChanged(id)) => {
                    self.load_note(&id, None);
                    false
                }
                Ok(Message::RemoveNote(id)) => {
                    self.remove_note(id);
                    false
                }
                Ok(Message::SetDebugLog(log)) => {
                    self.debug_log = Some(log);
                    false
                }
                // 反映は、このあとの apply_browser で行う
                Ok(Message::Browser) => false,
                Ok(Message::Command(generation, command)) => {
                    // 命令は、どれもフォルダをすべて調べ直して見張り直すか、索引を消す
                    pending.clear();
                    pending_since = None;
                    watch_failed = false;
                    file_retries.clear();
                    retried_files_changed = false;
                    self.handle_queued(generation, command);
                    false
                }
                // 知らせが途切れたか、最初の知らせから MAX_CHANGE_DELAY たったら反映する
                // （ノートや再試行する資料を読むために待たずに戻ったときは、まだ反映しない）
                Err(RecvTimeoutError::Timeout) => pending_since.is_none_or(|since| {
                    last_change.elapsed() >= CHANGE_DEBOUNCE || since.elapsed() >= MAX_CHANGE_DELAY
                }),
            };
            if flush {
                pending_since = None;
                if std::mem::take(&mut watch_failed) {
                    self.reset_watcher();
                }
                let changed = std::mem::take(&mut pending);
                // 同じフォルダの再試行が続く間は、直前の通知が間引かれていることがある。
                if !file_retries.is_empty() && !changed.is_empty() {
                    self.emit_changed_counts(self.handled_generation, None);
                }
                self.apply_changes(changed);
            }
            // オフのあいだに消せなかった索引・前回の起動から消去待ちの索引を、消し直す（消し終えて消去待ちを解くまで続ける）
            let unerased = self.erasure == Erasure::Pending || self.suspended;
            if unerased
                && !self.enabled()
                && self.last_purge.elapsed() >= self.intervals.purge_retry
            {
                let was = self.erasure;
                self.purge();
                if self.erasure == Erasure::Erased && was != Erasure::Erased {
                    // オンにする命令が先に出ていたら、知らせない（emit が、オンのあいだの「オフ」を捨てる）
                    let generation = self.generation();
                    self.emit(generation, IndexState::Off, (0, 0), true, None);
                }
            }
            if self.enabled()
                && self.suspended
                && self.last_retry.elapsed() >= self.intervals.purge_retry
                && self.shared.lock().unwrap().rebuild_generation.is_none()
            {
                // 検索から外せなかった索引を、消し直す（消せたら、すべてのフォルダを読み直す）
                self.last_retry = Instant::now();
                self.invalidate_all();
            }
            if self.note_retry_due() {
                self.retry_notes();
            }
            self.load_next_note();
            self.apply_browser();
            if self.enabled()
                && self.reopen_pending
                && self.last_reopen.elapsed() >= self.intervals.purge_retry
            {
                self.reopen();
            }
            if self.enabled() && std::mem::take(&mut self.rescan) {
                let all = self
                    .folders()
                    .iter()
                    .map(|folder| PathBuf::from(&folder.path))
                    .collect();
                self.apply_changes(all);
            }
            if self.enabled()
                && !self.unverified.is_empty()
                && !self.folder_writes_paused()
                && self.last_retry.elapsed() >= self.intervals.purge_retry
            {
                // 出どころを確かめられない行を消し直す（フォルダが見つからなくても消す）。
                // 消せたフォルダは、一覧にあれば、すべて読み直す（消せなかったフォルダは、また消し直す）
                self.last_retry = Instant::now();
                let (was_suspended, was_rescanning) = (self.suspended, self.rescan);
                let changes = self.changes;
                let mut erased = BTreeSet::new();
                for folder in std::mem::take(&mut self.unverified) {
                    if self.erase_folder(&folder) {
                        erased.insert(folder);
                    }
                }
                let stopped =
                    (!was_suspended && self.suspended) || (!was_rescanning && self.rescan);
                if stopped {
                    self.emit(
                        self.handled_generation,
                        IndexState::Ready,
                        (0, 0),
                        true,
                        None,
                    );
                }
                self.apply_changes_since(erased, changes);
            }
            if self.enabled() && self.last_root_check.elapsed() >= self.intervals.root_check {
                self.last_root_check = Instant::now();
                self.check_roots();
            }
            let poll = !self.polled.is_empty() || !self.incomplete.is_empty();
            if self.enabled() && poll && self.last_poll.elapsed() >= self.intervals.poll {
                self.last_poll = Instant::now();
                let folders: BTreeSet<PathBuf> = self
                    .polled
                    .iter()
                    .chain(self.incomplete.keys())
                    .cloned()
                    .collect();
                self.apply_changes(folders);
            }
            let handled_generation = self.handled_generation;
            self.retry_reads(&mut last_read_retry);
            if file_retries.is_empty()
                && self.last_file_retry.elapsed() >= self.intervals.purge_retry
            {
                file_retries = self.files_to_retry(handled_generation);
                if !self.deferred_folders.is_empty()
                    && !self.suspended
                    && self.enabled_generation() == Some(handled_generation)
                {
                    let folders = std::mem::take(&mut self.deferred_folders);
                    self.apply_changes(folders);
                }
            }
            if let Some((root, path)) = file_retries.pop_front() {
                let changes = self.changes;
                if !self.writes_paused() && self.retry_file(&root, &path, handled_generation) {
                    file_retries.retain(|(folder, _)| folder != &root);
                }
                // 変更通知の反映中に書き込めなくなった場合も、この回を終了する。
                if self.writes_paused() {
                    file_retries.clear();
                }
                retried_files_changed |= self.changes != changes;
                if file_retries.is_empty() {
                    self.last_file_retry = Instant::now();
                    if std::mem::take(&mut retried_files_changed) {
                        self.emit(
                            handled_generation,
                            IndexState::Ready,
                            (0, 0),
                            true,
                            Some(now_ms()),
                        );
                    }
                } else if file_retries.front().is_some_and(|(next, _)| *next != root) {
                    self.emit_changed_counts(handled_generation, None);
                } else if self.changes != changes {
                    self.emit(handled_generation, IndexState::Ready, (0, 0), false, None);
                }
            }
        }
    }

    fn enabled(&self) -> bool {
        self.shared.lock().unwrap().enabled
    }

    /// 相棒がオンなら、いまの世代（オンかと世代を同じ鍵の中で読む。あいだにオフにされても、新しい世代で作業しない）。
    fn enabled_generation(&self) -> Option<u64> {
        let shared = self.shared.lock().unwrap();
        shared.enabled.then_some(shared.generation)
    }

    /// 見張りを作り直し、すべてのフォルダを見張り直す（見張れないフォルダは、見直す一覧に入れる）。
    fn reset_watcher(&mut self) {
        if !self.enabled() {
            return;
        }
        let folders = self.folders();
        self.watch(&folders);
    }

    /// 探すフォルダそのものを確かめる。見張っているフォルダがなくなった・同じ名前で作り直された・
    /// 見つからなかったフォルダが戻った、のどれかなら反映する（ネットワークのドライブは、見直しの間隔で調べる）。
    fn check_roots(&mut self) {
        let mut changed = BTreeSet::new();
        for root in self
            .folders()
            .iter()
            .filter(|folder| folder.place.is_some())
            .map(|folder| PathBuf::from(&folder.path))
        {
            if is_network_path(&root) {
                continue;
            }
            // フォルダそのものがリンクに替わった・上のフォルダが替わって別の場所を指すようになったときも、
            // 見つからないものとして扱う（リンクの先は見ない）
            let was_unplaced = self.unplaced.contains(&root);
            let was_missing = self.missing.contains(&root);
            let opened = self.open_root(&root);
            let exists = opened.is_some();
            // 実際の場所を確かめられなくなった・確かめられるようになったときだけ反映する
            let unplaced = self.unplaced.contains(&root);
            if was_unplaced != unplaced {
                changed.insert(root);
                continue;
            }
            if unplaced {
                continue;
            }
            if was_missing {
                if exists {
                    changed.insert(root);
                }
                continue;
            }
            if !exists {
                changed.insert(root);
                continue;
            }
            let Some(identity) = self.watched.get(&root).copied() else {
                continue;
            };
            if opened.map(|opened| opened.id()) != Some(identity) {
                // 見張りは、移す前のフォルダに付いたまま。見張り直して、すべて調べ直す
                self.unwatch(&root);
                if !self.polled.contains(&root) {
                    self.polled.push(root.clone());
                }
                changed.insert(root);
            }
        }
        self.apply_changes(changed);
    }

    fn unwatch(&mut self, root: &Path) {
        use notify::Watcher;
        if self.watched.remove(root).is_some() {
            if let Some(watcher) = self.watcher.as_mut() {
                let _ = watcher.unwatch(root);
            }
        }
    }

    fn folders(&self) -> Vec<SearchFolder> {
        self.shared.lock().unwrap().folders.clone()
    }

    fn generation(&self) -> u64 {
        self.shared.lock().unwrap().generation
    }

    /// この世代のあとに、新しい命令が出たか。
    fn stale(&self, generation: u64) -> bool {
        self.generation() != generation
    }

    fn open_index(&mut self) -> Option<&SearchIndex> {
        if self.index.is_none() {
            // 開くと、索引のファイルができる・前の中身が見える。消し終えたとはいえなくなる
            self.erasure = Erasure::Unknown;
            match SearchIndex::open(&self.index_path) {
                Ok(index) => {
                    self.open_failures.succeeded(&());
                    self.index = Some(index);
                }
                Err(err) => {
                    // 壊れていない索引は消さずに、あとで開き直す（[`SearchIndex::open`]）
                    eprintln!("資料の索引を開けません（あとで開き直します）: {err}");
                    // 記録先を受け取る前の失敗は、記録したことにしない
                    if let Some(log) = &self.debug_log {
                        if self.open_failures.failed(()) {
                            log.record(LogEvent::IndexOpenFailed {
                                diagnostic: err.diagnostic(),
                            });
                        }
                    }
                    self.reopen_pending = true;
                    self.last_reopen = Instant::now();
                }
            }
        }
        self.index.as_ref()
    }

    /// 同じ命令や変更通知の処理中は、開けなかった索引をフォルダごとに開き直さない。
    fn open_file_index(&mut self) -> Option<&SearchIndex> {
        if self.reopen_pending {
            return self.index.as_ref();
        }
        self.open_index()
    }

    fn handle_queued(&mut self, generation: u64, command: Command) {
        // 新しい命令で全件を走査するか、索引を消す。
        self.scan_retry.clear();
        self.count_retry = false;
        self.handled_generation = generation;
        let release = matches!(command, Command::Disable | Command::Rebuild);
        let build = self.prepare(generation, command);
        // 受け付け時の制限は、消去か引き継ぎが済んだ時点で解除する。
        // 消去に失敗した索引は消去待ちで保護する。
        if release {
            self.unblock_reader();
        }
        if let Some((all, changes)) = build {
            self.rescan = false;
            self.build(generation, all, changes);
        }
    }

    /// 命令に従って索引を整理し、走査が必要なら全件を読み直すかと変更前の書き込み回数を返す。
    fn prepare(&mut self, generation: u64, command: Command) -> Option<(bool, u64)> {
        match command {
            // あとの命令で取り消された一覧でも、外したフォルダ・実体が替わったフォルダの行は、検索から外しておく
            // （あとの命令が同じ実体に戻しても、そのあいだの行を使い回さない）
            Command::Enable(folders) | Command::SetFolders(folders) if self.stale(generation) => {
                if self.enabled() {
                    self.retire(&folders);
                }
            }
            Command::Rebuild if self.stale(generation) => self.set_rebuild_pending(true),
            // オフのあいだは、索引を作らない。一覧を変えた状態を知らせる（消し終えていなければ「消している」）
            Command::Enable(_) | Command::SetFolders(_) | Command::Rebuild if !self.enabled() => {
                // 消し終えていなければ消す（前回の起動の索引が残っているかもしれないときも、消してから「オフ」にする）
                if self.erasure != Erasure::Erased {
                    self.purge();
                }
                let state = if self.erasure == Erasure::Erased {
                    IndexState::Off
                } else {
                    IndexState::Erasing
                };
                self.emit(generation, state, (0, 0), true, None);
            }
            Command::Enable(folders) | Command::SetFolders(folders) if !self.rebuild_pending => {
                let changes = self.changes;
                if self.suspended {
                    self.invalidate_all();
                }
                self.retire(&folders);
                return Some((false, changes));
            }
            Command::Rebuild | Command::Enable(_) | Command::SetFolders(_) => {
                if self.rebuild_pending {
                    // 作り直しの前に一覧が変わった場合も、選び直していない行の表示を保つ。
                    self.retain_folder_status();
                }
                if !self.reset_index() {
                    self.invalidate_all();
                } else if self.rebuild_pending {
                    self.incomplete.clear();
                    self.unverified.clear();
                    // 待っている間に入れ直したノートも空になったので、原本から読み直す。
                    self.notes_lost();
                }
                return Some((true, self.changes));
            }
            Command::Disable => {
                self.set_rebuild_pending(false);
                self.watcher = None;
                self.watched.clear();
                self.polled.clear();
                self.clear_folder_status();
                self.rescan = false;
                self.purge();
                self.finish_rebuild(generation);
                // 消し終えてから「オフ」を知らせる。消せなかったときは、作成と見張りは止めたまま「消している」を知らせ、
                // 消し直せたときに「オフ」を知らせる
                let state = if self.erasure == Erasure::Erased {
                    IndexState::Off
                } else {
                    IndexState::Erasing
                };
                self.emit(generation, state, (0, 0), true, None);
            }
        }
        None
    }

    fn clear_folder_status(&mut self) {
        self.truncated.clear();
        self.missing.clear();
        self.awaiting_scan.clear();
        self.incomplete.clear();
        self.unverified.clear();
        self.unplaced.clear();
    }

    /// 作り直しの命令ごとの制限とは別に、何度引き継いでも 1 回分だけ接続を止める。
    fn set_rebuild_pending(&mut self, pending: bool) {
        if self.rebuild_pending != pending {
            self.rebuild_pending = pending;
            if pending {
                self.block_reader();
            } else {
                self.unblock_reader();
            }
        }
    }

    /// 検索用の接続を閉じ、開かせない（索引を空にする・消す前に呼ぶ）。
    fn block_reader(&self) {
        let mut reader = self.reader.lock().unwrap();
        reader.index = None;
        reader.blocks += 1;
    }

    /// [`Worker::block_reader`] を 1 回分戻す。
    fn unblock_reader(&self) {
        let mut reader = self.reader.lock().unwrap();
        debug_assert!(
            reader.blocks > 0,
            "検索用の接続の制限を二重に解除しています"
        );
        reader.blocks = reader.blocks.saturating_sub(1);
    }

    fn set_notes_stale(&self, stale: bool) {
        self.shared.lock().unwrap().notes_stale = stale;
    }

    /// ノートの索引が、入れ直し以外で空になった（索引を空にした・消した）。設定は変えず、ノートの索引を作っていれば、
    /// いまの世代のまま原本から入れ直す（オンかと世代は、同じ鍵の中で読む。あいだにオフにされたら入れ直さない）。
    fn notes_lost(&mut self) {
        let generation = {
            let shared = self.shared.lock().unwrap();
            (shared.enabled && shared.notes).then_some(shared.notes_generation)
        };
        if let Some(generation) = generation {
            self.list_notes(generation);
        }
    }

    /// 索引の中身がすべてなくなった（空にした・ファイルを消した）。消し残したノートの処理も済み、いまの世代の
    /// ノートの索引も空になったことになる。
    fn notes_erased(&mut self) {
        self.pending_removals.clear();
        self.notes_clear_pending = false;
        self.note_retry.clear();
        self.note_queue.clear();
        self.note_queue_paused = false;
        self.note_write_failures.retain(|_| false);
        self.queue_generation = 0;
        self.list_pending = None;
        let mut shared = self.shared.lock().unwrap();
        shared.notes_stale = false;
        shared.unsynced_notes.clear();
        shared.notes_cleared = shared.notes_cleared.max(shared.notes_generation);
    }

    fn load_next_note(&mut self) {
        if self.note_queue_paused {
            return;
        }
        if let Some(id) = self.note_queue.pop_front() {
            self.load_note(&id, Some(self.queue_generation));
        }
    }

    /// ノートの索引を空にする（`generation` の入れ直しの始まり）。空にし終えたら、その世代の検索を許し、
    /// 原本からすべてのノートを入れ直す。空にできなければ、空にし直すまでノートを探さない。
    fn reset_notes(&mut self, generation: u64) {
        // 作り直しの走査中に入れ直しを始めた世代は、命令を受け取ったときに消し直さない。
        if generation <= self.queue_generation {
            return;
        }
        self.queue_generation = generation;
        self.note_queue.clear();
        self.note_queue_paused = false;
        self.note_retry.clear();
        self.list_pending = None;
        self.shared.lock().unwrap().unsynced_notes.clear();
        if !self.enabled() && self.index.is_none() && !self.index_path.exists() {
            self.notes_erased();
            return;
        }
        if !self.clear_note_index() {
            self.notes_clear_pending = true;
            self.last_note_retry = Instant::now();
            self.set_notes_stale(true);
            return;
        }
        self.notes_clear_pending = false;
        {
            let mut shared = self.shared.lock().unwrap();
            shared.notes_stale = false;
            shared.notes_cleared = shared.notes_cleared.max(generation);
        }
        self.list_notes(generation);
    }

    /// ノートの索引をすべて消す。
    fn clear_note_index(&mut self) -> bool {
        self.write_notes(IndexFileOp::Remove, None, SearchIndex::clear_notes)
    }

    /// 索引を開けないときと、ロックで書き込めないときだけ残りのノートを見送る。
    /// `note_id` は書き込むノート（None はノートの索引の消去）。
    fn write_notes(
        &mut self,
        op: IndexFileOp,
        note_id: Option<&str>,
        write: impl FnOnce(&SearchIndex) -> crate::error::Result<()>,
    ) -> bool {
        if self.note_queue_paused {
            return false;
        }
        let Some(index) = self.open_index() else {
            self.pause_note_queue();
            return false;
        };
        if let Err(err) = write(index) {
            let diagnostic = err.diagnostic();
            if Self::index_locked(diagnostic.kind) {
                self.pause_note_queue();
            }
            eprintln!("過去のノートの索引を更新できません（あとで再試行します）: {err}");
            self.log_note_write_failure(op, note_id, diagnostic);
            return false;
        }
        if note_id.is_none() {
            self.note_write_failures.retain(|_| false);
        }
        self.note_write_failures
            .succeeded(&note_id.map(str::to_string));
        true
    }

    /// 最初の失敗だけを記録する（[`FirstFailure`]）。
    fn log_note_write_failure(
        &mut self,
        op: IndexFileOp,
        note_id: Option<&str>,
        diagnostic: ErrorDiagnostic,
    ) {
        if !self.note_write_failures.failed(note_id.map(str::to_string)) {
            return;
        }
        if let Some(log) = &self.debug_log {
            log.record(LogEvent::IndexFileWriteFailed {
                op,
                source: Some(IndexSource::Note),
                diagnostic,
            });
        }
    }

    /// `generation` の入れ直しを始める: 原本からすべてのノートの ID を読み、1 件ずつ読む列に並べる
    /// （本文は、列から取り出すときに読む。すべての本文を一度に持たない）。
    /// 一覧を読めなければ、読み直す間隔で読み直す。世代が替わった・ノートの索引をやめたときは、何もしない。
    fn list_notes(&mut self, generation: u64) {
        let current = {
            let shared = self.shared.lock().unwrap();
            shared.enabled && shared.notes && shared.notes_generation == generation
        };
        if !current {
            self.list_pending = None;
            return;
        }
        self.queue_generation = generation;
        let source = self.note_source.lock().unwrap().clone();
        match source.map(|source| source.note_ids()) {
            Some(Ok(ids)) => {
                self.note_queue = ids.into();
                self.list_pending = None;
            }
            Some(Err(err)) => {
                eprintln!("過去のノートの一覧を読めません（あとで読み直します）: {err}");
                self.list_pending = Some(generation);
            }
            None => self.list_pending = Some(generation),
        }
    }

    /// ノートを原本から読み、索引に入れる。`generation` は入れ直しの世代（保存の知らせ・読み直しなら None）。
    /// 入れ直しが古い・ノートの索引を作っていない・削除した・録音中のノートは入れない。
    /// 原本で削除されていたら、索引からも消す。読めない・書けないときは、そのノートを検索から外し（索引の行が
    /// 古いかもしれない）、読み直す間隔で原本から読み直す。
    fn load_note(&mut self, note_id: &str, generation: Option<u64>) {
        let skip = {
            let shared = self.shared.lock().unwrap();
            !shared.enabled
                || !shared.notes
                || shared.removed_notes.contains(note_id)
                || generation.is_some_and(|g| g != shared.notes_generation)
                || shared.recording_note.as_deref() == Some(note_id)
        };
        if skip {
            return;
        }
        if self.note_queue_paused {
            self.defer_note(note_id);
            return;
        }
        let source = self.note_source.lock().unwrap().clone();
        let loaded = match source {
            Some(source) => source.note(note_id),
            None => Err(crate::CoreError::Other(
                "過去のノートの原本が決まっていません".into(),
            )),
        };
        let stored = match loaded {
            Ok(Some(doc)) => self.write_notes(IndexFileOp::Upsert, Some(note_id), |index| {
                index.upsert_note(&doc)
            }),
            Ok(None) => {
                self.shared
                    .lock()
                    .unwrap()
                    .removed_notes
                    .insert(note_id.to_string());
                self.remove_note(note_id.to_string());
                return;
            }
            Err(err) => {
                eprintln!("過去のノートを読めません（あとで読み直します）: {err}");
                false
            }
        };
        if stored {
            self.note_retry.remove(note_id);
            self.shared.lock().unwrap().unsynced_notes.remove(note_id);
        } else {
            self.defer_note(note_id);
        }
    }

    fn defer_note(&mut self, note_id: &str) {
        self.note_retry.insert(note_id.to_string());
        self.shared
            .lock()
            .unwrap()
            .unsynced_notes
            .insert(note_id.to_string());
    }

    /// 削除したノートを索引から消す。消せなければ、消し直す間隔で消し直す（そのあいだも検索には出さない）。
    fn remove_note(&mut self, note_id: String) {
        self.note_retry.remove(&note_id);
        self.note_queue.retain(|id| *id != note_id);
        self.shared.lock().unwrap().unsynced_notes.remove(&note_id);
        if self.index.is_none() && !self.index_path.exists() {
            return;
        }
        if !self.write_notes(IndexFileOp::Remove, Some(&note_id), |index| {
            index.remove_note(&note_id)
        }) {
            self.pending_removals.insert(note_id);
        }
    }

    fn pause_note_queue(&mut self) {
        // 入れ直しの列が空でも、再試行中の追加と削除が残っていることがある。
        if !self.note_queue_paused {
            self.note_queue_paused = true;
            self.last_note_retry = Instant::now();
        }
    }

    fn note_retry_due(&self) -> bool {
        self.notes_need_retry() && self.last_note_retry.elapsed() >= self.intervals.purge_retry
    }

    /// 資料に変更がない場合も、長引くロックで走査を待たせずにノートを再試行する。
    fn load_scan_note(&mut self, generation: u64) {
        self.reset_notes(generation);
        if !self.note_retry_due() {
            self.load_next_note();
            return;
        }
        let Some(index) = self.index.as_mut() else {
            return;
        };
        if let Err(err) = index.set_lock_wait(false) {
            self.last_note_retry = Instant::now();
            eprintln!("ロックの待ち時間を変更できないため、ノートの再試行を見送ります: {err}");
            return;
        }
        self.retry_notes();
        self.load_next_note();
        if let Some(index) = self.index.as_mut() {
            if let Err(err) = index.set_lock_wait(true) {
                eprintln!("索引のロックの待ち時間を戻せません: {err}");
            }
        }
    }

    fn notes_need_retry(&self) -> bool {
        self.note_queue_paused
            || self.notes_clear_pending
            || self.list_pending.is_some()
            || !self.pending_removals.is_empty()
            || !self.note_retry.is_empty()
    }

    /// 読めなかったノートの一覧とノートを原本から読み直し、消せなかったノートと、空にできなかったノートの索引を、消し直す。
    fn retry_notes(&mut self) {
        self.last_note_retry = Instant::now();
        self.note_queue_paused = false;
        if let Some(generation) = self.list_pending {
            self.list_notes(generation);
        }
        let mut retry = std::mem::take(&mut self.note_retry);
        while let Some(id) = retry.pop_first() {
            self.load_note(&id, None);
            if self.note_queue_paused {
                self.note_retry.extend(retry);
                return;
            }
        }
        if self.pending_removals.is_empty() && !self.notes_clear_pending {
            return;
        }
        if self.index.is_none() && !self.index_path.exists() {
            self.notes_erased();
            self.notes_lost();
            return;
        }
        if self.open_index().is_none() {
            self.pause_note_queue();
            return;
        }
        let mut pending = std::mem::take(&mut self.pending_removals);
        while let Some(id) = pending.pop_first() {
            self.remove_note(id);
            if self.note_queue_paused {
                self.pending_removals.extend(pending);
                return;
            }
        }
        if self.notes_clear_pending && self.clear_note_index() {
            // 空にし直すあいだに入れたノートも消えたので、いまの世代のまま入れ直す
            self.notes_clear_pending = false;
            {
                let mut shared = self.shared.lock().unwrap();
                shared.notes_stale = false;
                shared.unsynced_notes.clear();
                shared.notes_cleared = shared.notes_cleared.max(shared.notes_generation);
            }
            self.note_retry.clear();
            self.notes_lost();
        }
    }

    /// 開けなかった索引を開き直す。開けたら、一覧にないフォルダ・実体が替わったフォルダの行を外し、すべて調べ直す。
    fn reopen(&mut self) {
        self.last_reopen = Instant::now();
        self.reopen_pending = false;
        if self.open_index().is_none() {
            return;
        }
        let folders = self.folders();
        let (was_suspended, was_rescanning) = (self.suspended, self.rescan);
        self.retire(&folders);
        let stopped = (!was_suspended && self.suspended) || (!was_rescanning && self.rescan);
        if stopped {
            // 一覧が空なら、後続の走査による完了通知はない。
            let state = if folders.is_empty() {
                IndexState::Ready
            } else {
                IndexState::Building
            };
            self.emit(self.handled_generation, state, (0, 0), true, None);
        }
        self.rescan = true;
    }

    /// 索引の中身を消し、ファイルも消す。消せなかったら、あとで消し直す。
    fn purge(&mut self) {
        self.block_reader();
        {
            let mut shared = self.shared.lock().unwrap();
            shared.file_retry.clear();
            shared.verified_files.clear();
        }
        self.file_writes_paused_at = None;
        self.deferred_folders.clear();
        self.purge_files();
        self.unblock_reader();
        if self.erasure == Erasure::Erased {
            self.reopen_pending = false;
            self.notes_erased();
            self.page_write_failures.retain(|_| false);
            self.shared.lock().unwrap().hidden_folders.clear();
        }
    }

    fn purge_files(&mut self) {
        self.last_purge = Instant::now();
        // まず中身を消す（ファイルを消せないときにも、資料の中身がファイルに残らないように）
        let mut cleared = match self.index.take() {
            Some(index) => index.clear().is_ok() && index.close().is_ok(),
            None => false,
        };
        // 空にできなかった中身が残っていれば、ファイルを消す前に検索を止める
        // （消せなかったときに、止めるまでのあいだに開いた接続から、残った中身を検索させない）
        let left = index_files(&self.index_path)
            .iter()
            .any(|file| !matches!(std::fs::symlink_metadata(file), Err(err) if err.kind() == std::io::ErrorKind::NotFound));
        if !cleared && left {
            self.suspend();
        }
        let removed = remove_index_files(&self.index_path);
        if let Err(err) = &removed {
            if !cleared && self.index_path.exists() {
                cleared = SearchIndex::open(&self.index_path)
                    .and_then(|index| {
                        self.open_failures.succeeded(&());
                        index.clear()?;
                        index.close()
                    })
                    .is_ok();
            }
            if !cleared {
                eprintln!("資料の索引を消せません（あとで消し直します）: {err}");
            }
        }
        self.erasure = if removed.is_ok() || cleared {
            Erasure::Erased
        } else {
            Erasure::Pending
        };
        match self.erasure {
            Erasure::Erased if self.suspended => self.resume(),
            // 消し終えるまで検索を止める（記録のファイルで、起動し直しても、オンに戻しても続く）
            Erasure::Pending => self.suspend(),
            _ => {}
        }
    }

    /// 索引ごと消去待ちにして、検索を止める。記録のファイルを作れていなければ、作り直す
    /// （書き込めるようになったら、起動し直しても続くようにする）。
    fn suspend(&mut self) {
        let shared = self.shared.lock().unwrap();
        let recorded = self.suspended || shared.rebuild_generation.is_some();
        if !recorded || !erase_marker(&self.index_path).exists() {
            record_suspension(&self.index_path);
        } else {
            stop_search(&self.index_path);
        }
        self.suspended = true;
    }

    /// 「索引を作り直す」: 索引を空にする。空にできなければ、ファイルを消して作り直す。
    /// 空にできた・消せたら true（どちらもできなければ、それまでの行が残っている）。
    /// 空にできたら、消去待ちを解いて検索を再開する（作り直しの命令からも、消し直しからも）。
    fn reset_index(&mut self) -> bool {
        self.block_reader();
        let reset = self.reset_index_files();
        self.unblock_reader();
        if reset {
            self.reopen_pending = false;
            self.notes_erased();
            self.page_write_failures.retain(|_| false);
            {
                let mut shared = self.shared.lock().unwrap();
                shared.hidden_folders.clear();
                shared.file_retry.clear();
                shared.verified_files.clear();
                self.file_writes_paused_at = None;
                self.deferred_folders.clear();
            }
            self.resume();
            // 履歴とブックマークの行も消えたので、読み直す
            if let Some(browser) = &self.browser {
                browser.reload();
            }
        }
        reset
    }

    /// 読み直した履歴とブックマークを索引に反映する。消去待ちと書き込めないあいだは、あとで反映する。
    fn apply_browser(&mut self) {
        let Some(browser) = self.browser.clone() else {
            return;
        };
        // 処理待ちの命令があるあいだは反映しない（命令を処理したあとで反映する）
        if self.handled_generation != self.generation()
            || self
                .browser_retry_at
                .is_some_and(|at| at.elapsed() < self.intervals.purge_retry)
            || !browser.has_pending()
        {
            return;
        }
        self.browser_retry_at = None;
        if !self.enabled() {
            // オフのあいだは索引を消しているので、読み直した内容は捨てる
            browser.take_prune();
            while let Some(batch) = browser.take_batch() {
                browser.finished(&batch);
            }
            self.publish_browser_failures(&browser);
            return;
        }
        if self.suspended || self.folder_writes_paused() {
            self.browser_retry_at = Some(Instant::now());
            return;
        }
        if let Some(profiles) = browser.take_prune() {
            let keys: Vec<String> = profiles.iter().map(ProfileRef::key).collect();
            // 読むプロファイルがなく、索引もまだなければ、消す行はない
            let empty = keys.is_empty() && self.index.is_none() && !self.index_path.exists();
            if !empty
                && !self.write_pages(IndexFileOp::Remove, None, |index| index.retain_pages(&keys))
            {
                browser.prune_again();
                return;
            }
            self.page_write_failures
                .retain(|page| page.as_ref().is_some_and(|(key, _)| keys.contains(key)));
        }
        while let Some(batch) = browser.take_batch() {
            if !self.write_batch(&batch) {
                browser.put_back(batch);
                return;
            }
            browser.finished(&batch);
        }
        self.publish_browser_failures(&browser);
    }

    /// 読めなかったブラウザの資料が変わったら、状態を知らせる。
    fn publish_browser_failures(&mut self, browser: &BrowserSync) {
        let failures: Vec<BrowserFailure> = browser
            .failures()
            .into_iter()
            .map(|(profile, kind, reason)| BrowserFailure {
                browser: profile.browser,
                dir: profile.dir,
                kind,
                reason,
            })
            .collect();
        let _order = self.order.lock().unwrap();
        let status = {
            let mut shared = self.shared.lock().unwrap();
            if shared.browser_failures == failures {
                return;
            }
            shared.browser_failures = failures;
            let status = shared.status.clone();
            shared.set_status(status);
            shared.status.clone()
        };
        (self.on_status)(&status);
    }

    /// 1 回の読み直しの結果を索引に書く。書き込み中で読めなかったものは、前の内容を残す。
    fn write_batch(&mut self, batch: &Batch) -> bool {
        for read in &batch.results {
            let history = match &read.history {
                Ok(pages) => Some(pages.as_slice()),
                Err(failure) => failure.discards_previous().then_some(&[][..]),
            };
            let bookmarks = match &read.bookmarks {
                Ok(found) => Some(found.pages.as_slice()),
                Err(failure) => failure.discards_previous().then_some(&[][..]),
            };
            let profile = read.profile.key();
            for (kind, pages) in [
                (PageKind::History, history),
                (PageKind::Bookmark, bookmarks),
            ] {
                let Some(pages) = pages else {
                    continue;
                };
                let page = Some((profile.clone(), kind));
                if !self.write_pages(IndexFileOp::Upsert, page, |index| {
                    index.replace_pages(&profile, kind, pages)
                }) {
                    return false;
                }
            }
        }
        true
    }

    /// ページの行を書く。書けなければ、記録して、あとで書き直す。
    fn write_pages(
        &mut self,
        op: IndexFileOp,
        page: PageKey,
        write: impl FnOnce(&SearchIndex) -> crate::error::Result<()>,
    ) -> bool {
        let Some(index) = self.open_index() else {
            self.browser_retry_at = Some(Instant::now());
            return false;
        };
        match write(index) {
            Ok(()) => {
                self.page_write_failures.succeeded(&page);
                true
            }
            Err(err) => {
                eprintln!("ブラウザの資料を索引に反映できません（あとで反映します）: {err}");
                if self.page_write_failures.failed(page) {
                    if let Some(log) = &self.debug_log {
                        log.record(LogEvent::IndexFileWriteFailed {
                            op,
                            source: None,
                            diagnostic: err.diagnostic(),
                        });
                    }
                }
                self.browser_retry_at = Some(Instant::now());
                false
            }
        }
    }

    fn reset_index_files(&mut self) -> bool {
        self.erasure = Erasure::Unknown;
        let cleared = self.open_index().map(|index| index.clear());
        if matches!(cleared, Some(Ok(()))) {
            return true;
        }
        if let Some(index) = self.index.take() {
            let _ = index.close();
        }
        match remove_index_files(&self.index_path) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("資料の索引を空にできません: {err}");
                false
            }
        }
    }

    /// 索引の行を検索から外せないとき: 索引ごと消去待ちにして検索を止め（起動し直しても続く）、索引を空にする。
    /// 空にできたら消去待ちを解き（[`Worker::reset_index`]）、すべてのフォルダを読み直す。空にできなければ、消し直す間隔で消し直す。
    fn invalidate_all(&mut self) {
        self.suspend();
        if self.reset_index() {
            self.changes += 1;
            self.unverified.clear();
            self.rescan = true;
            // 過去のノートの索引も空になったので、入れ直してもらう
            self.notes_lost();
        }
    }

    /// 資料を読み終えたか、オフになった。後から受け付けた作り直しや、消し直しに必要な記録は残す。
    fn finish_rebuild(&mut self, generation: u64) {
        let mut shared = self.shared.lock().unwrap();
        if shared
            .rebuild_generation
            .is_some_and(|requested| requested <= generation)
        {
            shared.rebuild_generation = None;
            if !self.suspended {
                self.suspended = !remove_suspension(&self.index_path);
            }
        }
    }

    /// 索引を空にし終えた。後続の作り直しと引き継ぎ待ちの作り直しがあれば検索を止めておく。
    fn resume(&mut self) {
        let shared = self.shared.lock().unwrap();
        if let Some(requested) = shared.rebuild_generation {
            if requested <= self.handled_generation && !self.rebuild_pending {
                search_during_rebuild(&self.index_path);
            }
            self.suspended = false;
        } else if self.suspended {
            self.suspended = !remove_suspension(&self.index_path);
        }
    }

    /// 登録を外したパスだけ以前の状態を消す。一覧に同じパスがあれば、選び直した後の走査を待つ。
    fn retain_folder_status(&mut self) {
        let discarded = std::mem::take(&mut self.shared.lock().unwrap().discarded_folders);
        for root in discarded {
            self.clear_scan_result(&root);
            self.missing.remove(&root);
            self.unplaced.remove(&root);
            self.awaiting_scan.insert(root);
        }
        let shared = self.shared.lock().unwrap();
        self.awaiting_scan
            .retain(|root| shared.folders.iter().any(|f| Path::new(&f.path) == root));
    }

    /// 一覧から外した登録と、選び直す前の登録の行を消す。
    fn retire(&mut self, folders: &[SearchFolder]) {
        self.retain_folder_status();
        let listed = Self::registrations(folders);
        self.deferred_folders
            .retain(|root| listed.contains_key(root.to_string_lossy().as_ref()));
        let Some(stale) = self.stale_folders(&listed) else {
            return;
        };
        // 元の登録を足し直した場合は、走査前にドライブが外れても検索できるようにする。
        self.shared
            .lock()
            .unwrap()
            .hidden_folders
            .retain(|root| stale.contains(root) || self.unverified.contains(root));
        for folder in stale {
            self.clear_scan_result(&folder);
            self.erase_folder(&folder);
        }
    }

    fn registrations(folders: &[SearchFolder]) -> HashMap<&str, Option<String>> {
        folders
            .iter()
            .map(|f| (f.path.as_str(), f.place.as_ref().map(Place::binding_key)))
            .collect()
    }

    /// 一覧と索引を照合し、現在の登録から読んだと確認できないフォルダを返す。
    /// 索引を開けない場合や一覧を取得できない場合は None を返す。
    fn stale_folders(&mut self, listed: &HashMap<&str, Option<String>>) -> Option<Vec<PathBuf>> {
        // 命令や変更の反映ごとに、一度だけ開き直す。
        let Some(index) = self.open_index() else {
            // 索引を開けず、どのフォルダの行があるかを確かめられない。ファイルは消さず、開き直してから外す
            // （検索は、いま登録しているフォルダと実体が記録と一致する行だけを探すので、外したフォルダの行は出ない）
            return None;
        };
        let folders = match index.folders() {
            Ok(folders) => folders,
            Err(err) => {
                eprintln!("資料の索引のフォルダを確かめられません（索引を作り直します）: {err}");
                self.invalidate_all();
                return None;
            }
        };
        let mut stale = Vec::new();
        for folder in folders {
            let keep = match listed.get(folder.to_string_lossy().as_ref()) {
                None => false,
                // 記録が読めない場合や記録のない行も、検索の対象から外す。
                Some(place) => match index.binding(&folder) {
                    Ok(Some(binding)) => Some(&binding.place) == place.as_ref(),
                    Ok(None) => matches!(index.stored_rows(&folder), Ok(0)),
                    Err(_) => false,
                },
            };
            if !keep {
                stale.push(folder);
            }
        }
        Some(stale)
    }

    /// フォルダの行と記録を、索引から消す。消せなければ、検索から外して、あとで消し直す。
    /// 消せたら true。
    fn erase_folder(&mut self, folder: &Path) -> bool {
        let paused = self.folder_writes_paused();
        let Some(index) = self.open_file_index() else {
            // 索引を開けない（壊れてはいない）。ファイルは消さず、消し終えるまで検索に出さずに、あとで消し直す
            self.shared
                .lock()
                .unwrap()
                .hidden_folders
                .insert(folder.to_path_buf());
            self.unverified.insert(folder.to_path_buf());
            return false;
        };
        // 行も記録もないと確かめられたときだけ、消すものがないとする（読めなければ消しにいく）
        if matches!(index.stored_rows(folder), Ok(0)) && matches!(index.binding(folder), Ok(None)) {
            self.folder_erased(folder);
            return true;
        }
        if paused {
            self.unverified.insert(folder.to_path_buf());
            self.defer_folder(folder);
            return false;
        }
        match index.remove_folder(folder) {
            Ok(removed) => {
                self.folder_erased(folder);
                self.changes += u64::from(removed > 0);
                true
            }
            Err(err) => {
                eprintln!("資料の索引から、フォルダの行を消せません（あとで消し直します）: {err}");
                self.unverified.insert(folder.to_path_buf());
                if Self::index_locked(err.diagnostic().kind) {
                    self.defer_folder(folder);
                } else {
                    self.hide(folder);
                }
                false
            }
        }
    }

    fn folder_erased(&mut self, folder: &Path) {
        self.unverified.remove(folder);
        self.deferred_folders.remove(folder);
        let mut shared = self.shared.lock().unwrap();
        shared.hidden_folders.remove(folder);
        shared.file_retry.remove(folder);
        shared.verified_files.remove(folder);
        if shared.file_retry.is_empty() {
            self.file_writes_paused_at = None;
        }
    }

    /// 登録のない行は検索に出ない。以前の登録が残り得る場合だけ、登録を外す。
    fn exclude_folder(&self, folder: &Path) -> bool {
        let Some(index) = self.index.as_ref() else {
            return false;
        };
        if matches!(index.binding(folder), Ok(None)) {
            return true;
        }
        if let Err(err) = index.unbind(folder) {
            eprintln!("資料の索引の行を、検索から外せません（索引ごと消し直します）: {err}");
            return false;
        }
        true
    }

    fn hide(&mut self, folder: &Path) {
        if !self.exclude_folder(folder) {
            self.invalidate_all();
        }
    }

    /// 探すフォルダの行が、足したときの実体 `place` の、開いたフォルダ `root` から読んだものだと記録されているか。
    fn is_bound(&self, folder: &Path, place: &Place, root: FileId) -> bool {
        let Some(index) = self.index.as_ref() else {
            return false;
        };
        index.binding(folder).ok().flatten() == Some(binding_of(place, root))
    }

    fn folder_writes_paused(&self) -> bool {
        !self.deferred_folders.is_empty()
            || self
                .file_writes_paused_at
                .as_ref()
                .is_some_and(|&(_, _, kind)| Self::index_locked(kind))
    }

    fn writes_paused(&self) -> bool {
        self.file_writes_paused_at.is_some() || !self.deferred_folders.is_empty()
    }

    /// 前の実体の登録を外せないときだけ、索引ごと消去待ちにする。
    fn defer_folder(&mut self, root: &Path) {
        if !self.writes_paused() {
            self.last_file_retry = Instant::now();
            self.pause_note_queue();
        }
        self.deferred_folders.insert(root.to_path_buf());
        if !self.suspended && !self.exclude_folder(root) {
            self.invalidate_all();
            self.last_retry = Instant::now();
        }
    }

    /// すべてのフォルダを調べ、変わったファイルだけを読み直す（`all` なら、すべて読み直す）。
    /// `changes` は、この反映を始める前に索引に書いた回数（一覧から外したフォルダの削除も、変わったものに数える）。
    fn build(&mut self, generation: u64, all: bool, changes: u64) {
        let folders = self.folders();
        // 最初の通知にも、後で読み込むフォルダの復帰を反映する。
        for folder in &folders {
            let root = Path::new(&folder.path);
            let unconfirmed = self.unplaced.contains(root) && is_network_path(root);
            if (self.missing.contains(root) || unconfirmed) && !self.stale(generation) {
                self.check_return(root);
            }
        }
        self.emit(generation, IndexState::Building, (0, 0), true, None);
        // 引き継いだ作り直しの制限は、空の索引を通知した直後に解除する。
        if all && self.rebuild_pending {
            self.set_rebuild_pending(false);
            if !self.suspended {
                self.resume();
            }
        }
        // 調べ始める前に見張る（調べ終えたフォルダで、見張り始めるまでに起きた変更も、知らせで反映する）
        self.watch(&folders);
        let mut done = 0;
        let mut total = 0;
        for folder in &folders {
            if self.stale(generation) {
                return;
            }
            let root = PathBuf::from(&folder.path);
            // 接続できないドライブに同じ走査で再度接続しない。
            if self.missing.contains(&root)
                && !self.unplaced.contains(&root)
                && is_network_path(&root)
            {
                continue;
            }
            // 見張りの開始時に復帰したドライブは、最初の一覧を取る前に反映する。
            self.emit_changed_counts(generation, Some((done, total)));
            if self.stale(generation)
                || !self.scan_folder(&root, all, generation, &mut done, &mut total)
            {
                return;
            }
        }
        if self.stale(generation) {
            return;
        }
        self.finish_rebuild(generation);
        // 索引が変わったときだけ、更新した時刻を進める（作り直しと、初めて作ったときは、変わらなくても進める）
        let first = self.shared.lock().unwrap().status.updated_at.is_none();
        let updated_at =
            (self.index.is_some() && (all || first || self.changes != changes)).then(now_ms);
        self.emit(generation, IndexState::Ready, (0, 0), true, updated_at);
    }

    /// 前の実体を調べたときの上限と、読み取れなかった箇所の記録を消す。
    fn clear_scan_result(&mut self, root: &Path) {
        self.truncated.remove(root);
        self.incomplete.remove(root);
    }

    /// 同じ場所に別のフォルダが戻ることがあるため、走査結果は戻った後に判定し直す。
    fn mark_missing(&mut self, root: &Path) {
        self.clear_scan_result(root);
        self.missing.insert(root.to_path_buf());
    }

    /// 1 つのフォルダを調べて索引に反映する。途中でやめたら false。
    fn scan_folder(
        &mut self,
        root: &Path,
        all: bool,
        generation: u64,
        done: &mut usize,
        total: &mut usize,
    ) -> bool {
        let Some(place) = self.place_of(root) else {
            // 足したときの実体を記録していない（実体を記録する前の設定）。どこを読んだか確かめられないので、
            // それまでの索引も消し（消せなければ検索から外して消し直し）、選び直すまで読まない
            self.missing.remove(root);
            self.clear_scan_result(root);
            self.erase_folder(root);
            return true;
        };
        let was_unavailable = self.missing.contains(root) || self.unplaced.contains(root);
        let Some(opened) = self.open_root(root) else {
            if self.unplaced.contains(root) {
                self.set_aside_unplaced(root);
                return true;
            }
            // 見つからないとき・別の場所を指すようになったときは、索引を消さずに残す
            self.mark_missing(root);
            return true;
        };
        // 索引を開けない場合も、実体が替わっていれば前の走査結果を引き継がない。
        let scanned = self
            .truncated
            .get(root)
            .or_else(|| self.incomplete.get(root));
        let replaced = scanned.is_some_and(|id| *id != opened.id());
        // 索引の行を、選び直す前の実体・同じ場所で作り直す前のフォルダから読んでいた（記録がない・違う）なら、
        // 名前・大きさ・日時が同じファイルも使い回さない。それまでの行を消してから、すべて読み直す
        // （記録は索引にあるので、世代が替わっても、アプリを起動し直しても同じ）。消せなければ読まずに、あとで消し直す
        if self.open_file_index().is_none() {
            if replaced {
                self.clear_scan_result(root);
                self.awaiting_scan.insert(root.to_path_buf());
            }
            return true;
        }
        let rebind = !self.is_bound(root, &place, opened.id());
        if rebind {
            if self.folder_writes_paused() {
                self.clear_scan_result(root);
                self.defer_folder(root);
                return true;
            }
            let Some(index) = self.index.as_ref() else {
                return true;
            };
            let rows = index.stored_rows(root).unwrap_or(0);
            match index.rebind(root, &binding_of(&place, opened.id())) {
                Ok(()) => {
                    self.folder_erased(root);
                    if rows > 0 {
                        self.changes += 1;
                    }
                }
                Err(err) => {
                    self.clear_scan_result(root);
                    eprintln!(
                        "資料の索引から、確かめられない行を消せません（あとで消し直します）: {err}"
                    );
                    if Self::index_locked(err.diagnostic().kind) {
                        self.defer_folder(root);
                        return true;
                    }
                    self.unverified.insert(root.to_path_buf());
                    self.hide(root);
                    return true;
                }
            }
        }
        // 走査中の復帰と、登録し直して消えた資料を一覧の取得前に反映する。
        if rebind || was_unavailable {
            self.emit_changed_counts(generation, Some((*done, *total)));
        }
        // 「一部だけ」は一覧の取得結果で更新する。中断時には前の実体の記録を残さない。
        if self.stale(generation) {
            if replaced {
                self.clear_scan_result(root);
            }
            return false;
        }
        #[cfg(test)]
        if let Some((_, action)) =
            tests::ON_WALK.with_borrow_mut(|hook| hook.take_if(|(path, _)| path.as_path() == root))
        {
            action();
        }
        let walked = opened.walk(self.limits);
        if walked.unreadable.is_empty() {
            self.incomplete.remove(root);
        } else {
            self.incomplete.insert(root.to_path_buf(), opened.id());
        }
        if walked.truncated {
            self.truncated.insert(root.to_path_buf(), opened.id());
        } else {
            self.truncated.remove(root);
        }
        let Some(index) = self.index.as_ref() else {
            return true;
        };
        let known = index.known_files(root).or_else(|_| index.known_files(root));
        *total += walked.files.len();
        let failed = self
            .shared
            .lock()
            .unwrap()
            .file_retry
            .get(root)
            .cloned()
            .unwrap_or_default();
        let mut removals: Vec<PathBuf> = if let Ok(known) = &known {
            self.scan_retry.remove(root);
            let found: HashSet<&PathBuf> = walked.files.iter().map(|f| &f.path).collect();
            // 中を読めなかったフォルダの資料は、消えたとみなさない。
            let kept = |path: &Path| walked.unreadable.iter().any(|dir| path.starts_with(dir));
            known
                .keys()
                .chain(failed.iter().filter(|p| !known.contains_key(*p)))
                .filter(|p| !found.contains(p) && !kept(p))
                .cloned()
                .collect()
        } else {
            // 一覧を照合できるまで削除を保留し、個別に確認した行だけを検索と集計に戻す。
            self.scan_retry.insert(root.to_path_buf());
            self.shared
                .lock()
                .unwrap()
                .verified_files
                .insert(root.to_path_buf(), HashSet::new());
            Vec::new()
        };
        if self.stale(generation) {
            return false;
        }
        if !removals.is_empty() {
            self.flush_file_removals(root, &mut removals);
            // 最初の資料の読み込みに時間がかかる場合も、消えた資料の件数を残さない。
            self.emit(
                generation,
                IndexState::Building,
                (*done, *total),
                true,
                None,
            );
        }
        for file in &walked.files {
            let notes_generation = {
                let shared = self.shared.lock().unwrap();
                if shared.generation != generation {
                    return false;
                }
                let rebuilding = all || shared.rebuild_generation.is_some();
                (rebuilding && !self.suspended && !self.writes_paused())
                    .then_some(shared.notes_generation)
            };
            if let Some(notes_generation) = notes_generation {
                // 作り直し中は、資料と並行して過去のノートも 1 件ずつ入れ直す。
                self.load_scan_note(notes_generation);
            }
            // 長い走査の間も、読み直した履歴とブックマークを反映する。
            self.apply_browser();
            let stamp = match &known {
                Ok(files) => files.get(&file.path).copied(),
                Err(_) => self
                    .index
                    .as_ref()
                    .and_then(|index| index.stamp(&file.path).ok().flatten()),
            };
            let unchanged = stamp == Some(stamp_of_file(file));
            if all || !unchanged || failed.contains(&file.path) {
                self.index_file_content(&opened, file, &mut removals, generation);
            } else if let Some(verified) = self.shared.lock().unwrap().verified_files.get_mut(root)
            {
                verified.insert(file.path.clone());
            }
            *done += 1;
            self.emit(
                generation,
                IndexState::Building,
                (*done, *total),
                false,
                None,
            );
        }
        if self.stale(generation) {
            return false;
        }
        if !removals.is_empty() {
            self.flush_file_removals(root, &mut removals);
            self.emit(
                generation,
                IndexState::Building,
                (*done, *total),
                false,
                None,
            );
        }
        if known.is_ok() {
            self.shared.lock().unwrap().verified_files.remove(root);
        }
        // 消去前に元の登録を選び直した場合も、照合と走査が済めば検索に戻す。
        if !self.unverified.contains(root) {
            self.shared.lock().unwrap().hidden_folders.remove(root);
        }
        self.awaiting_scan.remove(root);
        true
    }

    /// 一覧のフォルダの、足したときの実体（記録していなければ None）。
    fn place_of(&self, root: &Path) -> Option<Place> {
        self.shared
            .lock()
            .unwrap()
            .folders
            .iter()
            .find(|folder| Path::new(&folder.path) == root)
            .and_then(|folder| folder.place.clone())
    }

    /// 探すフォルダを開き、足したときの実体と同じフォルダか（同じ場所で作り直したものを含む）を確かめる。
    /// 上のフォルダがリンクに替わり、別の場所の同じ名前のフォルダを指すようになったら None（見つからないものとして扱う）。
    /// 足したときの実体を記録していないフォルダも開かない。
    /// 開いたときに実際の場所が取れなければ、同じ場所かを確かめられないので None にし、選び直してもらう（`unplaced`）。
    fn open_root(&mut self, root: &Path) -> Option<Root> {
        let place = self.place_of(root)?;
        #[cfg(test)]
        if let Some((_, action)) =
            tests::ON_OPEN.with_borrow_mut(|hook| hook.take_if(|(path, _)| path.as_path() == root))
        {
            action();
        }
        let opened = Root::open(root).ok();
        if opened
            .as_ref()
            .is_some_and(|opened| opened.real().is_none())
        {
            self.unplaced.insert(root.to_path_buf());
            return None;
        }
        self.unplaced.remove(root);
        let opened = opened?;
        let observed = opened.place();
        if !place.admits_place(&observed) {
            return None;
        }
        if self.missing.remove(root) {
            self.awaiting_scan.insert(root.to_path_buf());
        }
        #[cfg(windows)]
        refresh_place(
            self.folder_settings.as_ref(),
            &self.shared,
            root,
            &place,
            &observed,
        );
        Some(opened)
    }

    /// 復帰を確かめる。場所を確認できなかったドライブが切断された場合も、不在を記録する。
    fn check_return(&mut self, root: &Path) -> bool {
        if self.open_root(root).is_some() {
            return true;
        }
        if !self.unplaced.contains(root) {
            self.mark_missing(root);
        }
        false
    }

    /// 実際の場所を確かめられなかったフォルダ: 中身を読まず、それまでの行も消す。確かめられるようになったら読み直す。
    fn set_aside_unplaced(&mut self, root: &Path) {
        self.missing.remove(root);
        self.clear_scan_result(root);
        self.erase_folder(root);
        if !self.polled.iter().any(|polled| polled == root) {
            self.polled.push(root.to_path_buf());
        }
    }

    /// 見張りの知らせ・見直しで届いたパスを、それを含むフォルダごとに反映する。
    fn apply_changes(&mut self, changed: BTreeSet<PathBuf>) {
        self.apply_changes_since(changed, self.changes);
    }

    /// 再試行で削除した行も、今回の更新に含める。
    fn apply_changes_since(&mut self, changed: BTreeSet<PathBuf>, changes: u64) {
        if changed.is_empty() {
            return;
        }
        // 未処理の命令があれば、その命令で全フォルダを調べ直すか、索引を消す。
        let generation = self.handled_generation;
        if self.enabled_generation() != Some(generation) {
            return;
        }
        let folders = self.folders();
        let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
        for path in &changed {
            if let Some(folder) = folders
                .iter()
                .map(|f| PathBuf::from(&f.path))
                .find(|root| path.starts_with(root))
            {
                roots.insert(folder);
            }
        }
        if roots.is_empty() {
            // 取り外したフォルダだけを削除した場合は、再走査なしで完了を知らせる。
            if self.changes != changes {
                self.emit(generation, IndexState::Ready, (0, 0), true, Some(now_ms()));
            }
            return;
        }
        // ノートの処理が先に索引を開いた場合も、資料の変更を反映する前に登録を照合する。
        if self.reopen_pending {
            // 変更のないフォルダには書き込まず、定期的な開き直しか走査で古い行を消す。
            if let Some(stale) = self.stale_folders(&Self::registrations(&folders)) {
                self.shared.lock().unwrap().hidden_folders.extend(stale);
            }
        }
        let (mut done, mut total) = (0, 0);
        // 戻ったフォルダは、調べ始める前に見張る（調べているあいだの変更も、知らせで反映する）。
        // 見張れるようになったフォルダは、見張っていないあいだの変更を拾うため、すべて調べ直す
        let rewatched = self.rewatch();
        roots.extend(rewatched.iter().cloned());
        let mut checked_return = !rewatched.is_empty();
        let mut changed = changed;
        changed.extend(rewatched);
        // 見張れないフォルダも、今回の対象に含まれるものだけ先に復帰を確かめる。
        roots.retain(|root| {
            if !(self.missing.contains(root) || self.unplaced.contains(root))
                || !is_network_path(root)
                || self.stale(generation)
            {
                return true;
            }
            checked_return = true;
            if self.check_return(root) {
                changed.insert(root.clone());
                return true;
            }
            self.unplaced.contains(root)
        });
        let mut previous_scan = None;
        loop {
            while let Some(root) = roots.pop_first() {
                if let Some(scanned) = previous_scan {
                    self.emit_changed_counts(
                        generation,
                        if scanned { Some((done, total)) } else { None },
                    );
                }
                if self.stale(generation) {
                    return;
                }
                previous_scan = Some(false);
                let Some(place) = self.place_of(&root) else {
                    // 足したときの実体を記録していない（選び直すまで読まない）。残っている行があれば消す
                    self.erase_folder(&root);
                    continue;
                };
                let returned = self.missing.contains(&root);
                let Some(opened) = self.open_root(&root) else {
                    if self.unplaced.contains(&root) {
                        self.unwatch(&root);
                        self.set_aside_unplaced(&root);
                        continue;
                    }
                    // ドライブが外れた・フォルダが移った・フォルダそのものがリンクに替わった。
                    // 1 つずつのファイルを反映する前に見張りを外し、それまでの索引は残して、戻るまで見直す
                    self.unwatch(&root);
                    self.mark_missing(&root);
                    if !self.polled.contains(&root) {
                        self.polled.push(root);
                    }
                    continue;
                };
                // 変わったファイルが分かっているときは、そのファイルだけを読み直す（フォルダそのものなら、すべて調べ直す）。
                // 索引の行を、いまの実体から読んだと記録していなければ、フォルダごと調べ直す
                self.open_file_index();
                let whole = returned
                    || changed.contains(&root)
                    || !self.is_bound(&root, &place, opened.id());
                // 個別の変更では最初に削除を反映する。開き直しで照合した件数は読み込み前に知らせる。
                let handled = if whole {
                    self.emit_changed_counts(generation, Some((done, total)));
                    false
                } else {
                    // 別のドライブの復帰も、個別の変更で一覧を取り直す前に反映する。
                    if self.reopen_pending || checked_return {
                        self.emit_changed_counts(generation, None);
                    }
                    let single: Vec<&PathBuf> = changed
                        .iter()
                        .filter(|p| p.starts_with(&root) && *p != &root)
                        .collect();
                    self.apply_files(&opened, &single, generation)
                };
                if self.stale(generation) {
                    return;
                }
                drop(opened);
                previous_scan = Some(!handled);
                if !handled && !self.scan_folder(&root, false, generation, &mut done, &mut total) {
                    return;
                }
            }
            if self.stale(generation) {
                return;
            }
            // 調べているあいだに見張れるようになったフォルダも、すべて調べ直す
            let rewatched = self.rewatch();
            if rewatched.is_empty() {
                break;
            }
            roots.extend(rewatched.iter().cloned());
            changed.extend(rewatched);
        }
        // 起動後に初めて索引を開けたときは、変更がなくても更新時刻を記録する。
        let first = self.index.is_some() && self.shared.lock().unwrap().status.updated_at.is_none();
        let updated_at = (first || self.changes != changes).then(now_ms);
        self.emit(generation, IndexState::Ready, (0, 0), true, updated_at);
    }

    /// 個別のファイルの変更を反映する。フォルダの再走査が必要なら false を返す。
    fn apply_files(&mut self, opened: &Root, paths: &[&PathBuf], generation: u64) -> bool {
        let limits = self.limits;
        let Some(index) = self.index.as_ref() else {
            return false;
        };
        let mut files = Vec::new();
        let mut removals = Vec::new();
        for &path in paths {
            if self.stale(generation) {
                return false;
            }
            match opened.stat_watched(path) {
                // Windows では改名前のパスでも開けることがある。
                // 再走査で古い行を消してから、新しい行を入れる。
                Ok(None) => return false,
                Ok(Some(meta)) if meta.is_dir() => {
                    // フォルダの追加で一覧を取り直す前に、未通知の件数を反映する。
                    self.emit_changed_counts(generation, None);
                    return false;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if !index.contains(path).unwrap_or(false) {
                        return false;
                    }
                    removals.push(path.clone());
                }
                // 読み取り権限などで調べられないときは、フォルダごと調べ直す。
                Err(err) if !is_outside(&err) => return false,
                Ok(Some(_)) | Err(_) => {
                    if let Some(file) = opened.inspect(path, limits) {
                        files.push(file);
                    } else if index.contains(path).unwrap_or(false) {
                        removals.push(path.clone());
                    }
                }
            }
        }
        let applied = self.apply_file_updates(opened, &files, removals, generation);
        if !applied {
            // 一覧を取り直す前に、反映した件数を知らせる。
            self.emit_changed_counts(generation, None);
        }
        applied && !paths.is_empty()
    }

    /// 個別のファイルの変更を索引に反映する。途中でやめた場合と、フォルダの調べ直しが必要な場合は false を返す。
    fn apply_file_updates(
        &mut self,
        opened: &Root,
        files: &[FileEntry],
        mut removals: Vec<PathBuf>,
        generation: u64,
    ) -> bool {
        let root = opened.path();
        if self.stale(generation) {
            return false;
        }
        // 未照合の行がある間は、フォルダを再走査して上限を判定する。
        // 同じパスに資料が戻った場合も、新規の資料と同じ上限を適用する。
        if !files.is_empty()
            && self
                .shared
                .lock()
                .unwrap()
                .verified_files
                .contains_key(root)
        {
            return false;
        }
        // 上限を超えたフォルダは、この反映で件数が減ったかを確かめる。上限の中のフォルダは None。
        let before = self
            .truncated
            .contains_key(root)
            .then(|| self.stored_count(root));
        // 名前変更などで届いた追加の上限を判定する前に、削除を反映する。
        if !removals.is_empty() {
            self.flush_file_removals(root, &mut removals);
            if !files.is_empty() {
                self.emit_file_counts(generation, true);
            }
        }
        for (i, file) in files.iter().enumerate() {
            if self.stale(generation) {
                return false;
            }
            let known = self
                .index
                .as_ref()
                .and_then(|index| index.stamp(&file.path).ok())
                .flatten();
            if known == Some(stamp_of_file(file))
                && !self
                    .shared
                    .lock()
                    .unwrap()
                    .file_retry
                    .get(root)
                    .is_some_and(|paths| paths.contains(&file.path))
            {
                continue;
            }
            if known.is_none() {
                self.flush_file_removals(root, &mut removals);
                if self.stored_count(root).unwrap_or(0) >= self.limits.max_files {
                    self.truncated.insert(root.to_path_buf(), opened.id());
                    continue;
                }
            }
            self.index_file_content(opened, file, &mut removals, generation);
            // 書き込みに失敗した資料も検索から外れ、件数が変わる。
            if i + 1 < files.len() {
                self.emit_file_counts(generation, false);
            }
        }
        if self.stale(generation) {
            return false;
        }
        self.flush_file_removals(root, &mut removals);
        // 件数が減ったら、上限のため登録を見送った資料を空いた枠に入れるために調べ直す。
        // 反映の前後の件数を読めなければ、減ったかを確かめられないため、調べ直す。
        before.is_none_or(|before| {
            before
                .zip(self.stored_count(root))
                .is_some_and(|(before, after)| after >= before)
        })
    }

    /// 索引にあるフォルダの資料の件数。索引を読めなければ None。
    fn stored_count(&self, root: &Path) -> Option<usize> {
        self.index
            .as_ref()
            .and_then(|index| index.count_folder(root).ok())
    }

    fn index_file_content(
        &mut self,
        opened: &Root,
        file: &FileEntry,
        removals: &mut Vec<PathBuf>,
        generation: u64,
    ) {
        let root = opened.path();
        let paths = std::slice::from_ref(&file.path);
        if self.writes_paused() {
            self.defer_file_writes(root, paths);
            return;
        }
        // 本文の読み込みと索引への書き込みに時間がかかる資料の前に、間引いた件数を反映する。
        if !file.online_only
            && file.kind != super::extract::Kind::NameOnly
            && file.size >= 1024 * 1024
        {
            self.emit_changed_counts(generation, None);
            if self.stale(generation) {
                return;
            }
        }
        let content = read_content(opened, file, self.limits.max_bytes);
        if self.stale(generation) {
            return;
        }
        let Some(content) = content else {
            // 調べたあとで、フォルダの範囲の外に替わった。
            removals.push(file.path.clone());
            return;
        };
        self.flush_file_removals(root, removals);
        if self.writes_paused() {
            self.defer_file_writes(root, paths);
            return;
        }
        let Some(index) = self.index.as_ref() else {
            return;
        };
        match index.upsert(root, file, &content) {
            Ok(()) => {
                self.changes += 1;
                self.finish_file_writes(root, paths);
                if let Some(verified) = self.shared.lock().unwrap().verified_files.get_mut(root) {
                    verified.insert(file.path.clone());
                }
            }
            Err(err) => self.queue_file_retry(root, paths, IndexFileOp::Upsert, &err),
        }
    }

    fn flush_file_removals(&mut self, root: &Path, paths: &mut Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if self.writes_paused() {
            self.defer_file_writes(root, paths);
        } else if let Some(index) = self.index.as_ref() {
            match index.remove_paths(paths) {
                Ok(removed) => {
                    self.changes += u64::from(removed > 0);
                    self.finish_file_writes(root, paths);
                }
                Err(err) => self.queue_file_retry(root, paths, IndexFileOp::Remove, &err),
            }
        }
        paths.clear();
    }

    fn index_locked(kind: ErrorKind) -> bool {
        matches!(kind, ErrorKind::DatabaseBusy | ErrorKind::DatabaseLocked)
    }

    fn index_write_blocked(kind: ErrorKind) -> bool {
        Self::index_locked(kind)
            || matches!(
                kind,
                ErrorKind::DiskFull
                    | ErrorKind::ReadOnly
                    | ErrorKind::Io
                    | ErrorKind::CannotOpen
                    | ErrorKind::PermissionDenied
                    | ErrorKind::DatabaseCorrupt
                    | ErrorKind::NotADatabase
            )
    }

    fn queue_file_retry(
        &mut self,
        root: &Path,
        paths: &[PathBuf],
        op: IndexFileOp,
        err: &crate::CoreError,
    ) {
        let added = self.defer_file_writes(root, paths);
        let diagnostic = err.diagnostic();
        if Self::index_write_blocked(diagnostic.kind) {
            if Self::index_locked(diagnostic.kind) {
                self.pause_note_queue();
            }
            self.file_writes_paused_at =
                Some((root.to_path_buf(), paths[0].clone(), diagnostic.kind));
            self.last_file_retry = Instant::now();
        }
        if let Some(log) = self.debug_log.as_ref().filter(|_| added) {
            log.record(LogEvent::IndexFileWriteFailed {
                op,
                source: None,
                diagnostic,
            });
        }
    }

    /// 未反映の資料を検索から外す。新たに再試行の対象にした資料があれば true。
    fn defer_file_writes(&mut self, root: &Path, paths: &[PathBuf]) -> bool {
        let mut shared = self.shared.lock().unwrap();
        if shared.file_retry.is_empty() && self.deferred_folders.is_empty() {
            self.last_file_retry = Instant::now();
        }
        let pending = shared.file_retry.entry(root.to_path_buf()).or_default();
        let before = pending.len();
        pending.extend(paths.iter().cloned());
        pending.len() > before
    }

    fn finish_file_writes(&self, root: &Path, paths: &[PathBuf]) {
        let mut shared = self.shared.lock().unwrap();
        if let Some(pending) = shared.file_retry.get_mut(root) {
            for path in paths {
                pending.remove(path);
            }
            if pending.is_empty() {
                shared.file_retry.remove(root);
            }
        }
    }

    /// この回に再試行するパスを集める。再試行でも失敗したパスは、次の回で取り出す。
    fn files_to_retry(&mut self, generation: u64) -> VecDeque<(PathBuf, PathBuf)> {
        let shared = self.shared.lock().unwrap();
        if self.suspended || !shared.enabled || shared.generation != generation {
            return VecDeque::new();
        }
        let mut files: VecDeque<_> = shared
            .file_retry
            .iter()
            .flat_map(|(root, paths)| paths.iter().map(move |path| (root.clone(), path.clone())))
            .collect();
        // フォルダとパスの順に、前回停止した資料の次から始めて先頭に戻る。
        if let Some((root, path, _)) = self.file_writes_paused_at.take() {
            let last = (root, path);
            let next = files.partition_point(|entry| entry <= &last);
            files.rotate_left(next);
        }
        files
    }

    /// ファイルの現在の状態を確かめて反映する。フォルダの残りをこの回に処理しない場合は true を返す。
    fn retry_file(&mut self, root: &Path, path: &Path, generation: u64) -> bool {
        let pending = {
            let shared = self.shared.lock().unwrap();
            shared.enabled
                && shared.generation == generation
                && shared
                    .file_retry
                    .get(root)
                    .is_some_and(|paths| paths.contains(path))
        };
        if !pending {
            return false;
        }
        if self.suspended || self.missing.contains(root) {
            return true;
        }
        let Some(place) = self.place_of(root) else {
            return true;
        };
        let Some(opened) = self.open_root(root) else {
            if self.unplaced.contains(root) && !self.stale(generation) {
                self.unwatch(root);
                self.set_aside_unplaced(root);
                self.emit(generation, IndexState::Ready, (0, 0), true, None);
            }
            return true;
        };
        // フォルダの実体が替わったときは、フォルダを調べ直す処理で反映する。
        if self.stale(generation) || !self.is_bound(root, &place, opened.id()) {
            return true;
        }
        let rescan = match opened.stat_watched(path) {
            // Windows でパスの表記を確かめられなければ、フォルダから実際の名前を取り直す。
            Ok(None) => true,
            Err(err) if err.kind() != std::io::ErrorKind::NotFound && !is_outside(&err) => false,
            Ok(Some(_)) | Err(_) => {
                let (files, removals) = match opened.inspect(path, self.limits) {
                    Some(file) => (vec![file], Vec::new()),
                    None => (Vec::new(), vec![path.to_path_buf()]),
                };
                !self.apply_file_updates(&opened, &files, removals, generation)
            }
        };
        if rescan && !self.stale(generation) {
            drop(opened);
            let (mut done, mut total) = (0, 0);
            self.emit_changed_counts(generation, None);
            if !self.stale(generation)
                && self.scan_folder(root, false, generation, &mut done, &mut total)
            {
                self.emit(generation, IndexState::Ready, (0, 0), true, None);
            }
        }
        rescan
    }

    /// フォルダの変更を見張る。見張れないフォルダは、見直す一覧に入れる。
    fn watch(&mut self, folders: &[SearchFolder]) {
        self.polled.clear();
        let tx = self.tx.clone();
        let handler = move |event: notify::Result<notify::Event>| {
            for message in watch_messages(event) {
                let _ = tx.send(message);
            }
        };
        // フォルダの中のリンクの先は見張らない（範囲の外の変更を受けない）
        // 資料の読み取りによる通知を除き、書き込み後に閉じたときの通知を受ける。
        use notify::EventKindMask;
        let config = notify::Config::default()
            .with_follow_symlinks(false)
            .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
        self.watcher = <notify::RecommendedWatcher as notify::Watcher>::new(handler, config).ok();
        self.watched.clear();
        // 足したときの実体を記録していないフォルダは、見張らず、見直さない（選び直すまで読まない）
        self.polled = folders
            .iter()
            .filter(|folder| folder.place.is_some())
            .map(|folder| PathBuf::from(&folder.path))
            .collect();
        // 調べ始める前なので、見張りに移したフォルダは、このあとすべて調べる
        let _ = self.rewatch();
        self.last_poll = Instant::now();
    }

    /// 見直す一覧のフォルダのうち、見張れるようになったもの（ドライブが戻ったなど）を、見張りに移す。
    /// 復帰したフォルダは、見張りの登録に失敗しても全体を調べ直す。
    fn rewatch(&mut self) -> Vec<PathBuf> {
        use notify::{RecursiveMode, Watcher};
        let mut rescan = Vec::new();
        for root in std::mem::take(&mut self.polled) {
            // リンクに替わったフォルダ・別の場所を指すようになったフォルダは見張らない
            let was_missing = self.missing.contains(&root);
            if (!was_missing && self.watcher.is_none()) || is_network_path(&root) {
                self.polled.push(root);
                continue;
            }
            let was_unplaced = self.unplaced.contains(&root);
            let opened = self.open_root(&root);
            let returned = opened.is_some() && was_missing;
            let watched = opened.is_some_and(|opened| {
                let Some(watcher) = self.watcher.as_mut() else {
                    return false;
                };
                if watcher.watch(&root, RecursiveMode::Recursive).is_err() {
                    return false;
                }
                self.watched.insert(root.clone(), opened.id());
                true
            });
            if watched || returned || was_unplaced != self.unplaced.contains(&root) {
                rescan.push(root.clone());
            }
            if !watched {
                self.polled.push(root);
            }
        }
        rescan
    }

    /// 個別の変更では、現在の表示と進捗を保つ。
    fn file_progress(&self) -> (IndexState, (usize, usize)) {
        let shared = self.shared.lock().unwrap();
        match shared.status.state {
            IndexState::Building => (
                IndexState::Building,
                (shared.status.done, shared.status.total),
            ),
            _ => (IndexState::Ready, (0, 0)),
        }
    }

    fn emit_file_counts(&mut self, generation: u64, force: bool) {
        let (state, progress) = self.file_progress();
        self.emit(generation, state, progress, force, None);
    }

    /// 次の一覧や資料の読み込みを待たず、件数やフォルダの状態が変わったときだけ知らせる。
    fn emit_changed_counts(&mut self, generation: u64, scan: Option<(usize, usize)>) {
        let (state, progress) = match scan {
            Some(progress) => (IndexState::Building, progress),
            None => self.file_progress(),
        };
        self.publish(generation, state, progress, None, true);
    }

    /// 検索を止めている間は全行を 0 件とし、検索から外したフォルダも数えない。
    /// 復帰や選び直しの後は、走査が完了するまで以前の件数を表示しない。
    /// 不在の間は索引の件数を保つ。上限を超えた行も、実体が変わっていなければそのまま数える。
    fn folder_count(&self, root: &Path, index: Option<&SearchIndex>) -> Option<usize> {
        if self.suspended {
            return Some(0);
        }
        let Some(index) = index else { return Some(0) };
        let shared = self.shared.lock().unwrap();
        if shared.hidden_folders.contains(root) || self.deferred_folders.contains(root) {
            return Some(0);
        }
        if self.awaiting_scan.contains(root) && !self.missing.contains(root) {
            return Some(0);
        }
        let retry = shared.file_retry.get(root).cloned();
        let verified = shared.verified_files.get(root).cloned();
        drop(shared);
        let excluded = retry.iter().flatten().map(PathBuf::as_path);
        index
            .count_folder_excluding(root, excluded, verified.as_ref())
            .ok()
    }

    /// 状態を更新して知らせる。`force` でなければ、`intervals.emit`（既定は 0.3 秒）に 1 回に間引く。
    /// `generation` のあとに新しい命令が出ていたら、古い状態なので知らせない。
    /// `updated_at` を渡したら、最後に更新し終えた時刻をそれにする。
    fn emit(
        &mut self,
        generation: u64,
        state: IndexState,
        progress: (usize, usize),
        force: bool,
        updated_at: Option<i64>,
    ) {
        if !force && self.last_emit.elapsed() < self.intervals.emit {
            return;
        }
        self.publish(generation, state, progress, updated_at, false);
    }

    fn publish(
        &mut self,
        generation: u64,
        state: IndexState,
        progress: (usize, usize),
        updated_at: Option<i64>,
        counts_only: bool,
    ) {
        // 「オフ」は、索引を消し終えたときだけ知らせる（消せていないあいだは「消している」のまま）
        if state == IndexState::Off && self.erasure != Erasure::Erased {
            return;
        }
        let folders = self.folders();
        // 「作っている」「できている」はオンのあいだだけ、「消している」「オフ」はオフのあいだだけ知らせる（鍵の中で確かめる）
        let enabled = matches!(state, IndexState::Building | IndexState::Ready);
        let current =
            |shared: &Shared| shared.generation == generation && shared.enabled == enabled;
        // 古い・合わない状態のために、索引を開かない（オフのあいだに索引のファイルを作らない）
        if !current(&self.shared.lock().unwrap()) {
            return;
        }
        if enabled && !self.suspended {
            self.open_file_index();
        }
        let index = if enabled { self.index.as_ref() } else { None };
        let mut count_retry = false;
        let mut rows = Vec::with_capacity(folders.len());
        for folder in &folders {
            let root = Path::new(&folder.path);
            let files = match self.folder_count(root, index) {
                Some(files) => files,
                None => {
                    // 集計できるまで前の件数を保つ。登録が外れた行は通知しない。
                    count_retry = true;
                    let shared = self.shared.lock().unwrap();
                    let Some(previous) = shared
                        .status
                        .folders
                        .iter()
                        .find(|row| row.path == folder.path)
                    else {
                        return;
                    };
                    previous.files
                }
            };
            rows.push(FolderStatus {
                path: folder.path.clone(),
                no_content: folder.no_content,
                files,
                missing: enabled && self.missing.contains(root),
                // 復帰後の上限超過は、新しい件数と一緒に知らせる。
                truncated: enabled
                    && self.truncated.contains_key(root)
                    && !self.awaiting_scan.contains(root),
                unconfirmed: folder.place.is_none() || (enabled && self.unplaced.contains(root)),
            });
        }
        let _order = self.order.lock().unwrap();
        let status = {
            let mut shared = self.shared.lock().unwrap();
            if !current(&shared) {
                return;
            }
            self.count_retry = count_retry;
            // 同じ世代の行は登録順に並ぶ。まだ表示していない行は初回の通知に任せる。
            if counts_only
                && !rows.iter().zip(&shared.status.folders).any(|(row, prior)| {
                    row.files != prior.files
                        || row.missing != prior.missing
                        || row.unconfirmed != prior.unconfirmed
                        || row.truncated != prior.truncated
                })
            {
                return;
            }
            // 調べているあいだに「中身を送らない」が変わっていたら、いまの値にする
            let rows: Vec<_> = rows
                .into_iter()
                .map(|row| {
                    let no_content = shared
                        .folders
                        .iter()
                        .find(|f| f.path == row.path)
                        .map_or(row.no_content, |f| f.no_content);
                    FolderStatus { no_content, ..row }
                })
                .collect();
            let status = IndexStatus {
                state,
                done: progress.0,
                total: progress.1,
                files: rows.iter().map(|r| r.files).sum(),
                // オフのあいだは索引を持たないので、更新した時刻も持たない
                updated_at: if enabled {
                    updated_at.or(shared.status.updated_at)
                } else {
                    None
                },
                folders: rows,
                browser: Vec::new(),
                revision: 0,
            };
            shared.set_status(status);
            shared.status.clone()
        };
        // 件数やフォルダの状態だけの通知では、次の進捗を知らせる時刻を遅らせない。
        if !counts_only {
            self.last_emit = Instant::now();
        }
        (self.on_status)(&status);
    }
}

/// 見張りの知らせを、作業用のスレッドへの知らせにする。取りこぼしがあったとき（知らせがあふれたなど）・
/// どのパスか分からないときは、すべて調べ直す。見張りに失敗したときは、見張り直してから、すべて調べ直す。
fn watch_messages(event: notify::Result<notify::Event>) -> Vec<Message> {
    match event {
        Ok(event) if !event.need_rescan() && !event.paths.is_empty() => {
            event.paths.into_iter().map(Message::Changed).collect()
        }
        Ok(_) => vec![Message::Rescan],
        Err(_) => vec![Message::WatchFailed],
    }
}

/// 一覧の行を、いまのフォルダの並びに合わせる（作業用のスレッドが調べ終えるまでは、前の件数のまま）。
/// 足したフォルダや外したフォルダが、コマンドの戻り値にすぐ表れるようにする。
fn list_folders(shared: &mut Shared) {
    let mut status = shared.status.clone();
    // 相棒がオンなら、作業用のスレッドが調べ始める前から「作っている」にする（戻り値が、処理の進み方で変わらないように）。
    // オフにした直後は、作業用のスレッドが索引を消し終えて「オフ」にするまで、前の状態のまま
    if shared.enabled {
        status.state = IndexState::Building;
        status.done = 0;
        status.total = 0;
    }
    let previous = std::mem::take(&mut status.folders);
    status.folders = shared
        .folders
        .iter()
        .map(|folder| {
            let before = previous.iter().find(|row| row.path == folder.path);
            FolderStatus {
                path: folder.path.clone(),
                no_content: folder.no_content,
                files: before.map_or(0, |row| row.files),
                missing: before.is_some_and(|row| row.missing),
                truncated: before.is_some_and(|row| row.truncated),
                unconfirmed: folder.place.is_none() || before.is_some_and(|row| row.unconfirmed),
            }
        })
        .collect();
    status.files = status.folders.iter().map(|row| row.files).sum();
    shared.set_status(status);
}

#[cfg(test)]
mod tests {
    use super::*;

    mod browser_apply;
    mod changes;
    mod note_log;
    mod open_log;
    mod recovery;

    const INDEX_WAIT: Duration = Duration::from_secs(20);

    fn kinds(messages: Vec<Message>) -> Vec<String> {
        messages
            .into_iter()
            .map(|message| match message {
                Message::Changed(path) => path.to_string_lossy().to_string(),
                Message::Rescan => "調べ直す".into(),
                Message::WatchFailed => "見張り直す".into(),
                _ => "ほか".into(),
            })
            .collect()
    }

    // [IDX-091]
    #[test]
    fn watch_errors_and_dropped_notifications_rescan_every_folder() {
        use notify::event::{EventKind, Flag};
        let changed = notify::Event::new(EventKind::Any).add_path(PathBuf::from("a.txt"));
        assert_eq!(kinds(watch_messages(Ok(changed))), ["a.txt"]);
        let overflowed = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert_eq!(
            kinds(watch_messages(Ok(overflowed))),
            ["調べ直す"],
            "知らせがあふれた"
        );
        assert_eq!(
            kinds(watch_messages(Ok(notify::Event::new(EventKind::Any)))),
            ["調べ直す"],
            "どのパスか分からない"
        );
        assert_eq!(
            kinds(watch_messages(Err(notify::Error::generic("失敗")))),
            ["見張り直す"],
            "見張りに失敗した"
        );
    }

    /// 見張りの知らせを取りこぼしたときと見張りに失敗したときは、すべてのフォルダの変更を反映する。
    /// 見張りに失敗したときは、見張り直す。
    // [IDX-091]
    #[test]
    fn lost_notifications_and_watch_failures_reflect_changes_in_every_folder() {
        for (message, watched) in [(Message::Rescan, 0), (Message::WatchFailed, 3)] {
            let dir = tempfile::tempdir().unwrap();
            let folders = rebuild_folders(dir.path());
            let (indexer, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
            // 見張りが止まり、変更の知らせが届かない状態にする
            worker.watcher = None;
            worker.watched.clear();
            for folder in &folders {
                std::fs::write(Path::new(&folder.path).join("b.txt"), "追加資料").unwrap();
            }

            let (tx, seen) = channel();
            for message in [
                message,
                Message::TestFlush,
                Message::TestInspect(Box::new(move |worker| {
                    tx.send(worker.watched.len()).unwrap();
                })),
                Message::Shutdown,
            ] {
                indexer.inner.tx.send(message).unwrap();
            }
            worker.run(rx);
            let status = indexer.status();
            assert!(status.folders.iter().all(|folder| folder.files == 2));
            assert_eq!(seen.recv().unwrap(), watched);
        }
    }

    impl Worker {
        /// 命令を直接渡すテストでも、受け付け時に検索用の接続を止める。
        fn handle(&mut self, generation: u64, command: Command) {
            if matches!(command, Command::Disable | Command::Rebuild) {
                self.block_reader();
            }
            self.handle_queued(generation, command);
        }
    }

    fn worker(
        index_path: PathBuf,
        shared: Arc<Mutex<Shared>>,
        seen: Arc<Mutex<Vec<IndexState>>>,
    ) -> Worker {
        let (tx, _rx) = channel();
        let on_status: StatusCallback =
            Arc::new(move |status: &IndexStatus| seen.lock().unwrap().push(status.state));
        Worker::new(
            index_path,
            Limits::default(),
            Intervals::default(),
            shared,
            Arc::new(Mutex::new(())),
            on_status,
            tx,
        )
    }

    const INDEX_FILE_FOR_TEST: &str = "search-index.db";

    /// 作業用のスレッドを止めて、終わるのを確かめてから破棄する。
    ///
    /// SQLite は、索引の最後の接続を閉じるときに、書き込みの内容を本体に反映してディスクと同期する。
    /// その時間はディスクの混み具合で変わるので、別の接続を開いておき、終了を待つ時間に含めない
    /// （反映は、作業用のスレッドが終わったあと、この接続を閉じるときに行われる）。
    fn stop(indexer: Indexer) {
        let connection = SearchIndex::open_existing(&indexer.inner.index_path).unwrap();
        assert!(indexer.shutdown_and_wait(Duration::from_secs(5)));
        drop(indexer);
        drop(connection);
    }

    // [IDX-009][IDX-100][IDX-043]
    #[test]
    fn watched_file_deletions_are_batched_before_additions() {
        for rescan in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("資料");
            let group = root.join("a-group");
            std::fs::create_dir_all(&group).unwrap();
            let removed = [group.join("1.txt"), group.join("2.txt")];
            let body = "削除対象の資料。".repeat(6_000);
            for path in &removed {
                std::fs::write(path, &body).unwrap();
            }
            let kept = root.join("b-kept.txt");
            let added = root.join("c-added.txt");
            std::fs::write(&kept, "残す資料").unwrap();

            let state = shared(true, 1);
            state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
            let mut worker = worker(
                dir.path().join(INDEX_FILE_FOR_TEST),
                state.clone(),
                Arc::default(),
            );
            worker.limits.max_files = 3;
            let (mut done, mut total) = (0, 0);
            assert!(worker.scan_folder(&root, false, 1, &mut done, &mut total));
            assert_eq!(
                worker.index.as_ref().unwrap().count_folder(&root).unwrap(),
                3
            );

            // セグメントを統合する一括削除でだけ、行の削除を許す。
            let conn = rusqlite::Connection::open(&worker.index_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER require_bulk_removal BEFORE DELETE ON docs
                 WHEN (SELECT v FROM docs_fts_config WHERE k = 'secure-delete') <> 0 BEGIN
                     SELECT RAISE(ABORT, '資料をまとめて削除してください');
                 END;",
            )
            .unwrap();

            std::fs::remove_dir_all(&group).unwrap();
            std::fs::write(&added, "新しく足した資料").unwrap();
            let mut changed = BTreeSet::from([added.clone()]);
            if rescan {
                changed.insert(group);
            } else {
                changed.extend(removed.iter().cloned());
            }
            let (counts, notifications) = channel();
            worker.on_status = Arc::new(move |status| counts.send(status.files).unwrap());
            worker.last_emit -= Duration::from_millis(300);
            worker.apply_changes(changed);
            assert_eq!(
                notifications.try_recv().unwrap(),
                1,
                "削除後、追加前の件数を知らせる"
            );

            let index = worker.index.as_ref().unwrap();
            assert!(index.search(&["削除対象".into()], 8).unwrap().is_empty());
            assert!(index.contains(&kept).unwrap());
            assert!(
                index.contains(&added).unwrap(),
                "削除で空いた枠に新しい資料を入れる"
            );
            assert_eq!(index.search(&["資料".into()], 8).unwrap().len(), 2);
            assert_eq!(state.lock().unwrap().status.files, 2);
        }
    }

    // [IDX-009]
    #[test]
    fn watched_rename_at_file_limit_keeps_the_file_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let before = root.join("b.txt");
        let after = root.join("a.txt");
        std::fs::write(&before, "予算の資料").unwrap();

        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        worker.limits.max_files = 1;
        let (mut done, mut total) = (0, 0);
        assert!(worker.scan_folder(&root, false, 1, &mut done, &mut total));
        assert!(worker.index.as_ref().unwrap().contains(&before).unwrap());

        std::fs::rename(&before, &after).unwrap();
        worker.apply_changes(BTreeSet::from([after.clone(), before.clone()]));

        let index = worker.index.as_ref().unwrap();
        assert!(index.contains(&after).unwrap());
        assert!(!index.contains(&before).unwrap());
        assert!(!state.lock().unwrap().status.folders[0].truncated);
    }

    // [IDX-094]
    #[cfg(windows)]
    #[test]
    fn watched_case_only_rename_uses_the_name_on_disk() {
        for (max_files, notify_new_name) in [(2, true), (1, true), (1, false)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("資料");
            std::fs::create_dir(&root).unwrap();
            let before = root.join("a.txt");
            let after = root.join("A.txt");
            std::fs::write(&before, "予算の資料").unwrap();

            let state = shared(true, 1);
            state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
            let mut worker = worker(
                dir.path().join(INDEX_FILE_FOR_TEST),
                state.clone(),
                Arc::default(),
            );
            worker.limits.max_files = max_files;
            let (mut done, mut total) = (0, 0);
            assert!(worker.scan_folder(&root, false, 1, &mut done, &mut total));
            assert!(worker.index.as_ref().unwrap().contains(&before).unwrap());

            std::fs::rename(&before, &after).unwrap();
            let opened = Root::open(&root).unwrap();
            assert!(
                opened.stat(&before).unwrap().is_file(),
                "Windows では改名前のパスでも開ける"
            );
            let mut changed = BTreeSet::from([before.clone()]);
            if notify_new_name {
                changed.insert(after.clone());
            }
            assert!(!worker.apply_files(&opened, &changed.iter().collect::<Vec<_>>(), 1));
            assert!(!worker.index.as_ref().unwrap().contains(&after).unwrap());
            drop(opened);

            worker.apply_changes(changed);

            let index = worker.index.as_ref().unwrap();
            assert!(index.contains(&after).unwrap());
            assert!(!index.contains(&before).unwrap());
            assert_eq!(index.stored_rows(&root).unwrap(), 1);
            let hits = index.search(&["予算".into()], 8).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].path, after);
            assert!(!state.lock().unwrap().status.folders[0].truncated);
        }
    }

    // [IDX-094]
    #[cfg(windows)]
    #[test]
    fn watched_case_only_rename_of_a_parent_directory_uses_the_name_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        let before_dir = root.join("Sub");
        let after_dir = root.join("sub");
        std::fs::create_dir_all(&before_dir).unwrap();
        let before = before_dir.join("a.txt");
        let after = after_dir.join("a.txt");
        std::fs::write(&before, "予算の資料").unwrap();

        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        let (mut done, mut total) = (0, 0);
        assert!(worker.scan_folder(&root, false, 1, &mut done, &mut total));
        assert!(worker.index.as_ref().unwrap().contains(&before).unwrap());

        std::fs::rename(&before_dir, &after_dir).unwrap();
        // 改名前のパスの知らせだけが届いた場合も、フォルダを調べ直す。
        worker.apply_changes(BTreeSet::from([before.clone()]));

        let index = worker.index.as_ref().unwrap();
        assert!(index.contains(&after).unwrap());
        assert!(!index.contains(&before).unwrap());
        assert_eq!(index.stored_rows(&root).unwrap(), 1);
        let hits = index.search(&["予算".into()], 8).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, after);
    }

    fn wait_for(indexer: &Indexer, what: &str, check: impl Fn(&IndexStatus) -> bool) {
        wait_for_status(|| indexer.status(), what, check);
    }

    fn wait_for_status(
        status: impl Fn() -> IndexStatus,
        what: &str,
        check: impl Fn(&IndexStatus) -> bool,
    ) {
        let start = Instant::now();
        loop {
            let status = status();
            if check(&status) {
                return;
            }
            assert!(
                start.elapsed() < INDEX_WAIT,
                "{what} になりませんでした（最後の索引の状態 {status:?}）"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // [IDX-010][IDX-098][IDX-050][IDX-052]
    #[cfg(windows)]
    #[test]
    fn case_renames_of_the_root_and_its_parent_keep_the_index_and_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("Parent");
        let root = parent.join("ÄDocs");
        std::fs::create_dir_all(&root).unwrap();
        let saved_path = root.join("a.txt");
        std::fs::write(&saved_path, "経費の資料").unwrap();
        let mut registered = SearchFolder::register(&root).unwrap();
        registered.no_content = true;
        let db = Arc::new(Mutex::new(crate::Database::open_in_memory().unwrap()));
        db.lock()
            .unwrap()
            .save_search_folders(std::slice::from_ref(&registered))
            .unwrap();
        let list = || db.lock().unwrap().load_search_folders().unwrap();
        let index_path = dir.path().join(INDEX_FILE_FOR_TEST);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let start = || {
            let seen = Arc::clone(&seen);
            let intervals = Intervals {
                root_check: Duration::from_millis(200),
                poll: Duration::from_secs(3600),
                ..Intervals::default()
            };
            let indexer = Indexer::spawn_with_folder_settings(
                index_path.clone(),
                intervals,
                db.clone(),
                move |status| {
                    seen.lock()
                        .unwrap()
                        .extend(status.folders.iter().map(|folder| folder.missing));
                },
            );
            indexer.enable(list());
            indexer
        };
        let binding = || {
            SearchIndex::open_existing(&index_path)
                .unwrap()
                .binding(&root)
                .unwrap()
                .unwrap()
        };
        let assert_open = |indexer: &Indexer, real_root: &Path| {
            let real = std::fs::canonicalize(real_root.join("a.txt")).unwrap();
            assert_eq!(
                indexer.file_to_open(&saved_path).as_deref(),
                Some(dunce::simplified(&real))
            );
        };

        let first = start();
        wait_for(&first, "最初の索引", |s| {
            s.state == IndexState::Ready && s.files == 1
        });
        let original_binding = binding();
        let renamed_root = parent.join("ädocs");
        std::fs::rename(&root, &renamed_root).unwrap();
        let chosen = SearchFolder::register(&renamed_root).unwrap();
        assert_eq!(
            super::super::overlap(std::slice::from_ref(&registered), &chosen.path),
            Some(super::super::Overlap::Same(&registered)),
        );
        let renamed = registered.reselected(&chosen).unwrap();
        assert_ne!(renamed.place, registered.place);
        wait_for(&first, "定期確認での設定の更新", |_| {
            list() == [renamed.clone()]
        });
        assert_eq!(
            binding(),
            original_binding,
            "設定の表記が変わっても索引は同じ実体を参照する"
        );
        assert_open(&first, &renamed_root);
        std::fs::write(renamed_root.join("a.txt"), "給与の資料を更新").unwrap();
        wait_for(
            &first,
            "登録フォルダの改名後に届いた変更",
            |_| first.search(&["給与".into()], None, 10).0.len() == 1,
        );
        stop(first);

        // Windows は子フォルダを開いていると親の改名を拒むことがある。見張りを閉じてから改名する。
        let renamed_parent = dir.path().join("parent");
        let rename_started = Instant::now();
        while let Err(err) = std::fs::rename(&parent, &renamed_parent) {
            assert!(
                rename_started.elapsed() < INDEX_WAIT,
                "親フォルダを改名できませんでした（{err}）"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let renamed_root = renamed_parent.join("ädocs");
        let second = start();
        wait_for(&second, "親の改名後の索引", |s| {
            s.state == IndexState::Ready && s.files == 1
        });
        let chosen = SearchFolder::register(&renamed_root).unwrap();
        assert_eq!(list(), [renamed.reselected(&chosen).unwrap()]);
        assert_eq!(binding(), original_binding);
        assert_open(&second, &renamed_root);
        let rebuilding = second.rebuild().unwrap();
        wait_for(&second, "索引の作り直し", |s| {
            s.state == IndexState::Ready && s.files == 1 && s.revision > rebuilding.revision
        });
        std::fs::write(renamed_root.join("c.txt"), "予算の資料").unwrap();
        wait_for(&second, "親の改名後に届いた変更", |_| {
            second.search(&["予算".into()], None, 10).0.len() == 1
        });
        assert_open(&second, &renamed_root);
        assert!(seen.lock().unwrap().iter().all(|missing| !missing));

        db.lock().unwrap().save_search_folders(&[]).unwrap();
        second.set_folders(Vec::new());
        wait_for(&second, "登録解除", |s| {
            s.state == IndexState::Ready && s.files == 0
        });
        assert_eq!(second.file_to_open(&saved_path), None);
        let index = SearchIndex::open_existing(&index_path).unwrap();
        assert!(index.binding(&root).unwrap().is_none());
        assert_eq!(index.stored_rows(&root).unwrap(), 0);
    }

    // [IDX-097][IDX-050][IDX-056]
    #[cfg(windows)]
    #[test]
    fn replacement_at_the_registered_place_is_indexed_after_confirming_a_case_rename() {
        check_replacement_after_a_case_rename("Docs");
    }

    // [IDX-097]
    #[cfg(windows)]
    #[test]
    fn replacement_at_the_last_confirmed_place_is_indexed() {
        check_replacement_after_a_case_rename("docs");
    }

    /// 大文字と小文字だけの改名を確認したあとで、`spelling` の表記でフォルダを作り直す。
    #[cfg(windows)]
    fn check_replacement_after_a_case_rename(spelling: &str) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Docs");
        let file = root.join("a.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&file, "経費の資料").unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let registered = SearchFolder::register(&root).unwrap();
        let original = registered.place.as_ref().unwrap();
        let db = Arc::new(Mutex::new(crate::Database::open_in_memory().unwrap()));
        db.lock()
            .unwrap()
            .save_search_folders(std::slice::from_ref(&registered))
            .unwrap();
        let saved = || db.lock().unwrap().load_search_folders().unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![registered.clone()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        worker.folder_settings = Some(db.clone());
        worker.build(1, false, 0);
        assert_eq!(worker.watched.get(&root).copied(), Some(original.id()));
        let old_binding = worker
            .index
            .as_ref()
            .unwrap()
            .binding(&root)
            .unwrap()
            .unwrap();

        let renamed = dir.path().join("docs");
        std::fs::rename(&root, &renamed).unwrap();
        worker.check_roots();
        let confirmed = registered
            .reselected(&SearchFolder::register(&renamed).unwrap())
            .unwrap();
        assert_ne!(confirmed, registered);
        assert_eq!(saved(), [confirmed]);

        std::fs::rename(&renamed, dir.path().join("退避")).unwrap();
        std::fs::create_dir(dir.path().join(spelling)).unwrap();
        // パス・大きさ・更新日時が同じでも、新しいフォルダの資料を読み直す。
        std::fs::write(&file, "予算の資料").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let replacement_id = Root::open(&root).unwrap().id();
        assert_ne!(replacement_id, original.id());
        worker.check_roots();

        assert!(!state.lock().unwrap().status.folders[0].missing);
        assert_eq!(worker.watched.get(&root).copied(), Some(replacement_id));
        let folders = saved();
        let saved_place = folders[0].place.as_ref().unwrap();
        assert!(saved_place.same_registration(original));
        assert_eq!(saved_place.id(), replacement_id);
        let index = worker.index.as_ref().unwrap();
        let new_binding = index.binding(&root).unwrap().unwrap();
        assert_eq!(new_binding, binding_of(original, replacement_id));
        assert_ne!(new_binding.root, old_binding.root);
        assert!(index.search(&["経費".into()], 8).unwrap().is_empty());
        let hits = index.search(&["予算".into()], 8).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, file);
    }

    // [IDX-095][IDX-050][CMP-072]
    #[cfg(windows)]
    #[test]
    fn a_case_different_replacement_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Docs");
        let path = root.join("a.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&path, "経費の資料").unwrap();
        let registered = SearchFolder::register(&root).unwrap();
        let start = || {
            let indexer = Indexer::spawn(dir.path().join(INDEX_FILE_FOR_TEST), |_| {});
            indexer.enable(vec![registered.clone()]);
            indexer
        };
        let first = start();
        wait_for(&first, "最初の索引", |s| {
            s.state == IndexState::Ready && s.files == 1
        });
        stop(first);

        std::fs::rename(&root, dir.path().join("退避")).unwrap();
        let replacement = dir.path().join("docs");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(replacement.join("a.txt"), "置換後の資料").unwrap();
        let chosen = SearchFolder::register(&replacement).unwrap();
        assert_ne!(
            registered.place.as_ref().unwrap().id(),
            chosen.place.as_ref().unwrap().id()
        );
        assert!(registered.reselected(&chosen).is_none());
        let indexer = start();
        wait_for(&indexer, "異なる実体の表示", |s| {
            s.state == IndexState::Ready && s.folders[0].missing
        });
        assert_eq!(
            indexer.search(&["経費".into()], None, 10).0.len(),
            1,
            "それまでの索引は残す"
        );
        assert!(indexer.search(&["置換後".into()], None, 10).0.is_empty());
        assert_eq!(indexer.file_to_open(&path), None);
    }

    // [IDX-052]
    #[cfg(windows)]
    #[test]
    fn opening_a_file_retries_saving_the_real_place_without_changing_the_binding() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Docs");
        let path = root.join("a.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&path, "経費の資料").unwrap();
        let registered = SearchFolder::register(&root).unwrap();
        let db = Arc::new(Mutex::new(crate::Database::open_in_memory().unwrap()));
        db.lock()
            .unwrap()
            .save_search_folders(std::slice::from_ref(&registered))
            .unwrap();
        let index_path = dir.path().join(INDEX_FILE_FOR_TEST);
        let interval = Duration::from_secs(3600);
        let intervals = Intervals {
            root_check: interval,
            poll: interval,
            ..Intervals::default()
        };
        let indexer =
            Indexer::spawn_with_folder_settings(index_path.clone(), intervals, db.clone(), |_| {});
        indexer.enable(vec![registered.clone()]);
        wait_for(&indexer, "最初の索引", |s| {
            s.state == IndexState::Ready && s.files == 1
        });
        let binding = || {
            SearchIndex::open_existing(&index_path)
                .unwrap()
                .binding(&root)
                .unwrap()
                .unwrap()
        };
        let original_binding = binding();

        db.lock()
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TRIGGER deny_folder_update BEFORE UPDATE ON settings
             BEGIN SELECT RAISE(ABORT, '設定を保存できません'); END;",
            )
            .unwrap();
        let renamed_root = dir.path().join("docs");
        std::fs::rename(&root, &renamed_root).unwrap();
        let opened = std::fs::canonicalize(renamed_root.join("a.txt")).unwrap();
        assert_eq!(
            indexer.file_to_open(&path).as_deref(),
            Some(dunce::simplified(&opened))
        );
        assert_eq!(
            db.lock().unwrap().load_search_folders().unwrap(),
            [registered.clone()]
        );
        assert_eq!(
            indexer.inner.shared.lock().unwrap().folders,
            [registered.clone()]
        );
        assert_eq!(binding(), original_binding);

        db.lock()
            .unwrap()
            .conn()
            .execute_batch("DROP TRIGGER deny_folder_update")
            .unwrap();
        assert_eq!(
            indexer.file_to_open(&path).as_deref(),
            Some(dunce::simplified(&opened))
        );
        let chosen = SearchFolder::register(&renamed_root).unwrap();
        let renamed = registered.reselected(&chosen).unwrap();
        assert_eq!(
            db.lock().unwrap().load_search_folders().unwrap(),
            [renamed.clone()]
        );
        assert_eq!(indexer.inner.shared.lock().unwrap().folders, [renamed]);
        assert_eq!(binding(), original_binding);
    }

    // [IDX-038][IDX-052]
    #[cfg(windows)]
    #[test]
    fn folder_options_update_the_place_only_for_the_same_registration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Docs");
        std::fs::create_dir(&root).unwrap();
        let registered = SearchFolder::register(&root).unwrap();
        let indexer = Indexer::spawn(dir.path().join(INDEX_FILE_FOR_TEST), |_| {});
        indexer.set_folders(vec![registered.clone()]);

        let renamed = dir.path().join("docs");
        std::fs::rename(&root, &renamed).unwrap();
        let reselected = registered
            .reselected(&SearchFolder::register(&renamed).unwrap())
            .unwrap();
        assert_ne!(reselected, registered);
        indexer.set_folder_options(vec![reselected.clone()]);
        assert_eq!(
            indexer.inner.shared.lock().unwrap().folders,
            [reselected.clone()]
        );

        std::fs::rename(&renamed, dir.path().join("退避")).unwrap();
        std::fs::create_dir(&root).unwrap();
        let replacement = SearchFolder {
            no_content: true,
            ..SearchFolder::register(&root).unwrap()
        };
        assert!(!replacement
            .place
            .as_ref()
            .unwrap()
            .same_registration(registered.place.as_ref().unwrap()));
        let status = indexer.set_folder_options(vec![replacement]);
        assert!(status.folders[0].no_content);
        assert_eq!(
            indexer.inner.shared.lock().unwrap().folders,
            [SearchFolder {
                no_content: true,
                ..reselected
            }]
        );
    }

    // [CMP-074]
    #[test]
    fn unc_paths_use_the_standard_form_when_the_name_and_length_allow_it() {
        for extension in ["docx", "xlsx", "pdf"] {
            let path = format!(r"\\?\UNC\server\share\経理\手順.{extension}");
            let expected = format!(r"\\server\share\経理\手順.{extension}");
            assert_eq!(ordinary_unc_path(&path).as_deref(), Some(expected.as_str()));
            #[cfg(windows)]
            assert_eq!(default_app_path(Path::new(&path)), Path::new(&expected));
        }

        for path in [
            r"\\?\UNC\server\share",
            r"\\?\UNC\server\share\..\手順.pdf",
            r"\\?\UNC\server\share\経理.\手順.pdf",
            r"\\?\UNC\server\share\経理 \手順.pdf",
            r"\\?\UNC\server\share\経理/手順.pdf",
            r"\\?\UNC\server\share\COM¹.pdf",
            r"\\?\UNC\server\share\NUL .pdf",
        ] {
            assert!(ordinary_unc_path(path).is_none(), "{path}");
            #[cfg(windows)]
            assert_eq!(default_app_path(Path::new(path)), Path::new(path));
        }

        let stem = "📄".repeat(120);
        let long = format!(r"\\?\UNC\server\share\{stem}.pdf");
        let normal = ordinary_unc_path(&long).unwrap();
        assert_eq!(normal.encode_utf16().count() + 1, 260);
        assert!(ordinary_unc_path(&format!(r"\\?\UNC\server\share\{stem}a.pdf")).is_none());
    }

    // [CMP-032][CMP-072][CMP-074][CMP-075]
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn opening_a_companion_file_checks_the_index_and_resolves_only_links_above_the_registered_root()
    {
        fn link_dir(from: &Path, to: &Path) {
            #[cfg(target_os = "linux")]
            std::os::unix::fs::symlink(to, from).unwrap();
            #[cfg(windows)]
            assert!(std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(from)
                .arg(to)
                .output()
                .unwrap()
                .status
                .success());
        }

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("実際の場所");
        let nested = real.join("資料").join("経理");
        std::fs::create_dir_all(&nested).unwrap();
        let expense = nested.join("手順.txt");
        std::fs::write(&expense, "経費の手順").unwrap();
        let alias = dir.path().join("上のリンク");
        link_dir(&alias, &real);
        let root = alias.join("資料");
        let path = root.join("経理").join("手順.txt");
        let indexer = Indexer::spawn(dir.path().join(INDEX_FILE_FOR_TEST), |_| {});
        let registered = SearchFolder::register(&root).unwrap();
        indexer.enable(vec![registered.clone()]);
        wait_for(&indexer, "索引", |s| {
            s.state == IndexState::Ready && s.files == 1
        });
        let opened = indexer.file_to_open(&path).unwrap();
        #[cfg(windows)]
        assert!(!opened.as_os_str().as_encoded_bytes().starts_with(br"\\?\"));
        let expected = std::fs::canonicalize(&expense).unwrap();
        assert_eq!(opened.as_path(), dunce::simplified(&expected));

        let unindexed = nested.join("対象外.lnk");
        std::fs::write(&unindexed, "ショートカット").unwrap();
        assert_eq!(
            indexer.file_to_open(&root.join("経理").join("対象外.lnk")),
            None
        );
        std::fs::remove_file(&expense).unwrap();
        assert_eq!(
            indexer.file_to_open(&path),
            None,
            "索引の行が残っていても開かない"
        );
        std::fs::remove_file(unindexed).unwrap();
        std::fs::remove_dir(&nested).unwrap();
        let external = dir.path().join("別の場所");
        std::fs::create_dir(&external).unwrap();
        std::fs::write(external.join("手順.txt"), "別の資料").unwrap();
        link_dir(&nested, &external);
        assert_eq!(
            indexer.file_to_open(&path),
            None,
            "登録したフォルダより内側のリンクはたどらない"
        );

        indexer.set_folders(Vec::new());
        assert_eq!(indexer.file_to_open(&path), None);
    }

    /// 開いたときに実際の場所が取れず、足したときと同じ場所かを確かめられないフォルダは、識別子と作成日時が同じでも
    /// 中身を読まない。それまでの索引も消し、「確認が必要」にする（選び直しても、確かめられなければ足せない）。
    /// 実際の場所を確かめられるようになったら、読み直す。
    // [IDX-053]
    #[test]
    fn a_folder_whose_real_place_cannot_be_confirmed_is_not_read() {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "経費").unwrap();
        let index_path = dir.path().join("data").join(INDEX_FILE_FOR_TEST);
        let intervals = Intervals {
            root_check: Duration::from_millis(100),
            poll: Duration::from_secs(3600),
            purge_retry: Duration::from_millis(100),
            ..Intervals::default()
        };
        let indexer =
            Indexer::spawn_with_intervals(index_path.clone(), Limits::default(), intervals, |_| {});
        let registered = SearchFolder::register(&root).unwrap();
        indexer.enable(vec![registered.clone()]);
        wait_for(&indexer, "索引", |s| {
            s.state == IndexState::Ready && s.files == 1
        });
        let found = |term: &str| {
            SearchIndex::open(&index_path)
                .unwrap()
                .search(&[term.to_string()], 8)
                .unwrap()
                .len()
        };
        let stored = || {
            SearchIndex::open(&index_path)
                .unwrap()
                .stored_rows(&root)
                .unwrap()
        };
        assert_eq!(found("経費"), 1);

        test_hooks::hide_real(&root, true);
        std::fs::write(root.join("b.txt"), "予算").unwrap();
        wait_for(&indexer, "確認が必要な表示", |s| {
            s.state == IndexState::Ready
                && s.files == 0
                && s.folders[0].unconfirmed
                && !s.folders[0].missing
        });
        assert_eq!(
            (found("経費"), found("予算"), stored()),
            (0, 0, 0),
            "中身を読まず、それまでの行も消す"
        );
        assert!(
            SearchFolder::register(&root).is_err(),
            "確かめられないフォルダは、選び直しても足せない"
        );
        let rebuilt = indexer.rebuild().unwrap();
        wait_for(&indexer, "作り直し", |s| {
            s.state == IndexState::Ready && s.revision > rebuilt.revision
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!((found("予算"), stored()), (0, 0), "作り直しても読まない");
        assert!(indexer.status().folders[0].unconfirmed);

        test_hooks::hide_real(&root, false);
        wait_for(&indexer, "読み直し", |s| {
            s.state == IndexState::Ready && s.files == 2 && !s.folders[0].unconfirmed
        });
        assert_eq!(found("予算"), 1);
        stop(indexer);
    }

    /// オフにしたときに索引を消せなければ、すぐに検索を止め、消去待ちを記録する（起動し直しても続く）。
    /// 消し終える前にオンに戻しても、消去待ちのまま消し直し、消し終えてから検索を再開して、いまの中身を読み直す。
    // [IDX-117]
    #[test]
    fn an_index_that_could_not_be_erased_when_turned_off_stays_out_of_search() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "経費").unwrap();
        let folders = vec![SearchFolder::register(&root).unwrap()];
        // 索引のファイルの場所に、中身のあるフォルダがある（消すことも、空にすることもできない）
        let index_path = dir.path().join("data").join(INDEX_FILE_FOR_TEST);
        std::fs::create_dir_all(index_path.join("中")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let state = shared(false, 1);
        state.lock().unwrap().folders = folders.clone();
        let mut first = worker(index_path.clone(), state.clone(), seen.clone());

        first.handle(1, Command::Disable);
        assert_eq!(first.erasure, Erasure::Pending);
        assert!(
            first.suspended && is_search_suspended(&index_path),
            "消せなければ、すぐに検索を止める"
        );
        assert!(erase_marker(&index_path).exists(), "消去待ちを記録する");
        drop(first);

        // 起動し直しても、消去待ちのまま
        let mut worker = worker(index_path.clone(), state.clone(), seen.clone());
        assert!(worker.suspended, "記録から、消去待ちを引き継ぐ");

        // 消し終える前にオンに戻しても、消去待ちのまま
        set(&state, true, 2);
        worker.handle(2, Command::Enable(folders.clone()));
        assert!(
            worker.suspended && erase_marker(&index_path).exists(),
            "オンに戻しても、消し終えるまで検索しない"
        );

        // 消せるようになったら消し直し、消去待ちを解いて、いまの中身を読み直す
        std::fs::remove_dir_all(&index_path).unwrap();
        worker.invalidate_all();
        assert!(
            !worker.suspended && !erase_marker(&index_path).exists(),
            "消し終えたら、消去待ちを解く"
        );
        assert!(worker.rescan, "すべてのフォルダを読み直す");
        let all = folders
            .iter()
            .map(|folder| PathBuf::from(&folder.path))
            .collect();
        worker.apply_changes(all);
        let hits = SearchIndex::open(&index_path)
            .unwrap()
            .search(&["経費".to_string()], 8)
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    /// 消去待ちのままオンに戻したあと、消せるようになってから「索引を作り直す」を押したときも、空にし終えたら
    /// 消去待ちを解いて検索を再開する（作り直し終えたあとに、検索が止まったまま残らない）。
    // [IDX-104][IDX-117]
    #[test]
    fn rebuilding_an_index_waiting_to_be_erased_resumes_search() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "経費").unwrap();
        let folders = vec![SearchFolder::register(&root).unwrap()];
        // 索引のファイルの場所に、中身のあるフォルダがある（消すことも、空にすることもできない）
        let index_path = dir.path().join("data").join(INDEX_FILE_FOR_TEST);
        std::fs::create_dir_all(index_path.join("中")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let state = shared(false, 1);
        state.lock().unwrap().folders = folders.clone();
        let mut worker = worker(index_path.clone(), state.clone(), seen.clone());
        worker.handle(1, Command::Disable);
        set(&state, true, 2);
        worker.handle(2, Command::Enable(folders.clone()));
        assert!(worker.suspended, "消し終えるまで、消去待ちのまま");

        std::fs::remove_dir_all(&index_path).unwrap();
        set(&state, true, 3);
        worker.handle(3, Command::Rebuild);
        assert!(
            !worker.suspended && !is_search_suspended(&index_path),
            "空にし終えたら、消去待ちを解く"
        );
        assert!(!erase_marker(&index_path).exists(), "消去待ちの記録も消す");
        let hits = SearchIndex::open(&index_path)
            .unwrap()
            .search(&["経費".to_string()], 8)
            .unwrap();
        assert_eq!(hits.len(), 1, "作り直した索引を検索する");
    }

    /// オフにしたときに中身を空にできず、ファイルも消せないときは、ファイルを消す前に検索を止める
    /// （消せなかった直後に開いた接続からも、残った中身を検索させない）。
    // [IDX-117]
    #[test]
    fn search_is_suspended_before_the_index_files_fail_to_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        // 索引のファイルの場所に、中身のあるフォルダがある（消すことも、空にすることもできない）
        let index_path = dir.path().join("data").join(INDEX_FILE_FOR_TEST);
        std::fs::create_dir_all(index_path.join("中")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut worker = worker(index_path.clone(), shared(false, 1), seen);
        super::super::store::test_hooks::SUSPENDED_WHEN_REMOVAL_FAILED.set(None);
        worker.handle(1, Command::Disable);
        assert_eq!(worker.erasure, Erasure::Pending);
        assert_eq!(
            super::super::store::test_hooks::SUSPENDED_WHEN_REMOVAL_FAILED.get(),
            Some(true),
            "消せなかった時点で、検索を止めている"
        );
    }

    /// オフのまま起動したときも、前回の起動から消去待ちの索引は、命令を待たずに消し、消去待ちを解く。
    // [IDX-117]
    #[test]
    fn an_index_waiting_to_be_erased_is_erased_after_starting_while_off() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("data").join(INDEX_FILE_FOR_TEST);
        {
            let index = SearchIndex::open(&index_path).unwrap();
            index.close().unwrap();
        }
        std::fs::write(erase_marker(&index_path), "erase\n").unwrap();
        let intervals = Intervals {
            root_check: Duration::from_millis(100),
            poll: Duration::from_secs(3600),
            purge_retry: Duration::from_millis(100),
            ..Intervals::default()
        };
        let indexer =
            Indexer::spawn_with_intervals(index_path.clone(), Limits::default(), intervals, |_| {});
        wait_for(&indexer, "消去待ちの索引の削除", |_| {
            !erase_marker(&index_path).exists() && !index_path.exists()
        });
        assert_eq!(indexer.status().state, IndexState::Off);
        assert!(indexer.shutdown_and_wait(Duration::from_secs(5)));
    }

    fn shared(enabled: bool, generation: u64) -> Arc<Mutex<Shared>> {
        Arc::new(Mutex::new(Shared {
            status: IndexStatus {
                state: IndexState::Erasing,
                done: 0,
                total: 0,
                files: 0,
                updated_at: None,
                folders: Vec::new(),
                browser: Vec::new(),
                revision: 0,
            },
            browser_failures: Vec::new(),
            enabled,
            notes: false,
            notes_generation: 0,
            removed_notes: HashSet::new(),
            recording_note: None,
            notes_stale: false,
            notes_cleared: 0,
            unsynced_notes: HashSet::new(),
            file_retry: BTreeMap::new(),
            hidden_folders: HashSet::new(),
            verified_files: HashMap::new(),
            folders: Vec::new(),
            generation,
            rebuild_generation: None,
            discarded_folders: HashSet::new(),
        }))
    }

    /// テスト用のノートの原本（一覧やノートを、読めなくすることもできる）。
    #[derive(Default)]
    struct MemoryNotes {
        notes: Mutex<Vec<NoteDoc>>,
        reads: std::sync::atomic::AtomicUsize,
        failing: std::sync::atomic::AtomicBool,
    }

    impl MemoryNotes {
        fn with(notes: Vec<NoteDoc>) -> Arc<Self> {
            Arc::new(Self {
                notes: Mutex::new(notes),
                ..Default::default()
            })
        }

        fn fail(&self, failing: bool) {
            self.failing
                .store(failing, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl NoteSource for MemoryNotes {
        fn note_ids(&self) -> crate::error::Result<Vec<String>> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::CoreError::Other("読めません".into()));
            }
            Ok(self
                .notes
                .lock()
                .unwrap()
                .iter()
                .map(|n| n.note_id.clone())
                .collect())
        }

        fn note(&self, note_id: &str) -> crate::error::Result<Option<NoteDoc>> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::CoreError::Other("読めません".into()));
            }
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self
                .notes
                .lock()
                .unwrap()
                .iter()
                .find(|n| n.note_id == note_id)
                .cloned())
        }
    }

    fn note_doc(id: &str, memo: &str) -> NoteDoc {
        NoteDoc {
            note_id: id.into(),
            title: "定例".into(),
            created_at: 1,
            memo: memo.into(),
            minutes: String::new(),
            transcript: String::new(),
        }
    }

    fn file_retry_intervals() -> Intervals {
        Intervals {
            poll: Duration::from_secs(3600),
            root_check: Duration::from_secs(3600),
            purge_retry: Duration::from_millis(100),
            ..Intervals::default()
        }
    }

    // [IDX-035]
    #[test]
    fn file_write_retries_without_rescanning_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let failing = root.join("a.txt");
        let other = root.join("b.txt");
        std::fs::write(&failing, "再試行試験").unwrap();
        std::fs::write(&other, "別の資料").unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        SearchIndex::open(&path).unwrap().close().unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_file BEFORE INSERT ON docs
             WHEN NEW.file_name = 'a.txt' BEGIN SELECT RAISE(ABORT, '試験用の書き込み失敗'); END;",
        )
        .unwrap();

        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let (tx, rx) = channel();
        let mut worker = Worker::new(
            path.clone(),
            Limits::default(),
            file_retry_intervals(),
            state.clone(),
            Arc::default(),
            Arc::new(|_| {}),
            tx.clone(),
        );
        // タイマーによる再試行を確認するため、ファイル監視は開始せずに初回の走査を実行する。
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let index = SearchIndex::open_existing(&path).unwrap();
        let search = |term: &str| index.search(&[term.to_string()], 8).unwrap();
        assert!(search("再試行試験").is_empty());
        assert_eq!(search("別の資料")[0].path, other);

        // フォルダを走査した場合だけ、索引から削除した別の資料が再登録される。
        index.remove_path(&other).unwrap();
        conn.execute_batch("DROP TRIGGER reject_file;").unwrap();
        let thread = std::thread::spawn(move || worker.run(rx));
        wait_for_status(
            || state.lock().unwrap().status.clone(),
            "失敗した資料の検索結果が 1 件",
            |_| search("再試行試験").len() == 1,
        );
        tx.send(Message::Shutdown).unwrap();
        thread.join().unwrap();
        let hits = search("再試行試験");
        assert_eq!(hits.len(), 1, "失敗した資料が検索に出る");
        assert_eq!(hits[0].path, failing);
        assert!(search("別の資料").is_empty());
    }

    type FolderHook = (PathBuf, Box<dyn FnOnce()>);

    thread_local! {
        pub(super) static ON_OPEN: std::cell::RefCell<Option<FolderHook>> = const { std::cell::RefCell::new(None) };
        pub(super) static ON_WALK: std::cell::RefCell<Option<FolderHook>> = const { std::cell::RefCell::new(None) };
        pub(super) static ON_CONTENT_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        pub(super) static CONTENT_READS: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
    }

    // [IDX-110][IDX-115]
    #[test]
    fn read_only_index_limits_content_reads_and_resumes_at_next_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        // フォルダの登録後に、資料の書き込みだけが失敗する状態にする。
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        worker.index.as_ref().unwrap().set_query_only(true);
        let files = ["a.txt", "b.txt", "c.txt"].map(|name| root.join(name));
        for file in &files {
            std::fs::write(file, "資料の内容").unwrap();
        }
        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        worker.debug_log = Some(log.clone());
        CONTENT_READS.set(Some(Vec::new()));
        assert!(worker.scan_folder(&root, true, 1, &mut 0, &mut 0));
        let first = CONTENT_READS.replace(Some(Vec::new())).unwrap();
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let rescan = CONTENT_READS.replace(Some(Vec::new())).unwrap();

        // 再試行の期限を進め、全件を処理できる回数だけループを進める。
        worker.last_file_retry -= worker.intervals.purge_retry;
        let (tx, rx) = channel();
        for _ in &files {
            tx.send(Message::SetDebugLog(log.clone())).unwrap();
        }
        tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        let retry = CONTENT_READS.take().unwrap();
        assert_eq!(retry, [files[1].clone()], "次の資料だけを再試行する");
        assert_eq!(first, [files[0].clone()]);
        assert!(rescan.is_empty());
        assert_eq!(
            state.lock().unwrap().file_retry[&root],
            BTreeSet::from(files)
        );
        assert_eq!(
            std::fs::read_to_string(&log.files()[0])
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn file_updates_report_counts_before_the_last_file() {
        for retry in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("資料");
            std::fs::create_dir(&root).unwrap();
            let state = shared(true, 1);
            state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
            let mut worker = worker(dir.path().join(INDEX_FILE_FOR_TEST), state, Arc::default());
            assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
            let files = [root.join("a.txt"), root.join("b.txt")];
            for file in &files {
                std::fs::write(file, "資料の内容").unwrap();
            }
            if retry {
                worker.index.as_ref().unwrap().set_query_only(true);
                assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
                assert!(worker.file_writes_paused_at.is_some());
                worker.index.as_ref().unwrap().set_query_only(false);
            }

            let (counts, notifications) = channel();
            worker.on_status =
                Arc::new(move |status| counts.send((status.state, status.files)).unwrap());
            worker.last_emit -= Duration::from_millis(300);
            if retry {
                // 1 件につき 1 回ループを進め、全件の再試行後に終了する。
                worker.last_file_retry -= worker.intervals.purge_retry;
                let (tx, rx) = channel();
                let log = DebugLog::open(dir.path().join("logs")).unwrap();
                for _ in &files {
                    tx.send(Message::SetDebugLog(log.clone())).unwrap();
                }
                tx.send(Message::Shutdown).unwrap();
                worker.run(rx);
            } else {
                worker.apply_changes(BTreeSet::from(files));
            }
            let counts: Vec<_> = notifications.try_iter().collect();
            assert_eq!(
                counts.first(),
                Some(&(IndexState::Ready, 1)),
                "再試行の有無 {retry}"
            );
            assert_eq!(
                counts.last(),
                Some(&(IndexState::Ready, 2)),
                "再試行の有無 {retry}"
            );
        }
    }

    fn check_pending_commands(
        commands: impl FnOnce(&mut Vec<SearchFolder>, &Path) -> Vec<Command>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let mut folders = vec![SearchFolder::register(&root).unwrap()];
        let state = shared(true, 1);
        state.lock().unwrap().folders = folders.clone();
        let seen = Arc::default();
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::clone(&seen),
        );
        worker.handle(1, Command::Enable(folders.clone()));
        seen.lock().unwrap().clear();

        // 変更の反映を待つ間に命令を受け、共有状態だけが先に更新された時点を再現する。
        let added = root.join("plan.txt");
        std::fs::write(&added, "展示会の計画").unwrap();
        let pending = commands(&mut folders, dir.path());
        {
            let mut shared = state.lock().unwrap();
            shared.generation += pending.len() as u64;
            shared.folders = folders;
            list_folders(&mut shared);
        }
        worker.apply_changes(BTreeSet::from([added.clone()]));
        assert!(
            seen.lock().unwrap().is_empty(),
            "命令の処理前に完了を通知しない"
        );
        assert_eq!(state.lock().unwrap().status.state, IndexState::Building);
        assert!(!worker.index.as_ref().unwrap().contains(&added).unwrap());

        for (generation, command) in (2..).zip(pending) {
            worker.handle(generation, command);
        }
        let status = state.lock().unwrap().status.clone();
        assert_eq!(
            (status.state, status.files, status.folders[0].files),
            (IndexState::Ready, 1, 1)
        );
        let hits = worker
            .index
            .as_ref()
            .unwrap()
            .search(&["展示会".into()], 8)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, added);

        // 命令の処理後は、次の変更も通常どおり反映する。
        let next = root.join("schedule.txt");
        std::fs::write(&next, "開催日程").unwrap();
        worker.apply_changes(BTreeSet::from([next]));
        assert_eq!(state.lock().unwrap().status.files, 2);
    }

    // [IDX-089]
    #[test]
    fn pending_rebuild_includes_file_changes_before_reporting_ready() {
        check_pending_commands(|_, _| vec![Command::Rebuild]);
    }

    // [IDX-089]
    #[test]
    fn pending_folder_addition_includes_file_changes_before_reporting_ready() {
        check_pending_commands(|folders, dir| {
            let other = dir.join("配布物");
            std::fs::create_dir(&other).unwrap();
            folders.push(SearchFolder::register(&other).unwrap());
            vec![Command::SetFolders(folders.clone())]
        });
    }

    // [IDX-089]
    #[test]
    fn pending_disable_and_enable_include_file_changes_before_reporting_ready() {
        check_pending_commands(|folders, _| {
            vec![Command::Disable, Command::Enable(folders.clone())]
        });
    }

    // [IDX-088]
    #[test]
    fn file_updates_preserve_build_progress_until_completion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(dir.path().join(INDEX_FILE_FOR_TEST), state, Arc::default());
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let files = [root.join("a.txt"), root.join("b.txt")];
        for file in &files {
            std::fs::write(file, "資料の内容").unwrap();
        }

        worker.emit(1, IndexState::Building, (3, 5), true, None);
        let (tx, rx) = channel();
        worker.on_status = Arc::new(move |s| tx.send((s.state, s.done, s.total, s.files)).unwrap());
        worker.last_emit -= Duration::from_millis(300);
        worker.apply_changes(BTreeSet::from(files));
        assert_eq!(rx.try_recv().unwrap(), (IndexState::Building, 3, 5, 1));
        assert_eq!(rx.try_recv().unwrap(), (IndexState::Ready, 0, 0, 2));
    }

    // [IDX-043]
    #[test]
    fn file_updates_preserve_build_progress_after_deletion_and_between_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("原稿");
        let other = dir.path().join("図表");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other).unwrap();
        let old = root.join("old.txt");
        std::fs::write(&old, "旧版").unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![
            SearchFolder::register(&root).unwrap(),
            SearchFolder::register(&other).unwrap(),
        ];
        let mut worker = worker(dir.path().join(INDEX_FILE_FOR_TEST), state, Arc::default());
        for folder in [&root, &other] {
            assert!(worker.scan_folder(folder, false, 1, &mut 0, &mut 0));
        }

        let (tx, rx) = channel();
        worker.on_status = Arc::new(move |s| tx.send((s.state, s.done, s.total, s.files)).unwrap());
        let mut check = |files, initial, interim, final_count| {
            worker.emit(1, IndexState::Building, (3, 5), true, None);
            assert_eq!(
                rx.try_recv().unwrap(),
                (IndexState::Building, 3, 5, initial)
            );
            worker.last_emit -= Duration::from_millis(300);
            worker.apply_changes(files);
            assert_eq!(
                rx.try_recv().unwrap(),
                (IndexState::Building, 3, 5, interim)
            );
            assert_eq!(
                rx.try_recv().unwrap(),
                (IndexState::Ready, 0, 0, final_count)
            );
        };

        // 同じフォルダで削除を反映し、追加を反映する前の通知を確かめる。
        let draft = root.join("draft.txt");
        std::fs::remove_file(&old).unwrap();
        std::fs::write(&draft, "原稿の本文").unwrap();
        check(BTreeSet::from([old, draft]), 1, 0, 1);

        // 各フォルダに 1 件ずつ追加し、片方だけに反映した時点の通知を確かめる。
        let files = [root.join("appendix.txt"), other.join("figure.txt")];
        for file in &files {
            std::fs::write(file, "補足資料").unwrap();
        }
        check(BTreeSet::from(files), 1, 2, 3);
    }

    // [IDX-089]
    #[test]
    fn file_retry_due_before_rebuild_does_not_report_ready() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let seen = Arc::default();
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::clone(&seen),
        );
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let file = root.join("a.txt");
        std::fs::write(&file, "再試行を待つ資料").unwrap();
        worker.index.as_ref().unwrap().set_query_only(true);
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        worker.index.as_ref().unwrap().set_query_only(false);
        assert!(state.lock().unwrap().file_retry[&root].contains(&file));

        // 再試行の期限に、作り直しの命令より先にログの設定を受け取る。
        seen.lock().unwrap().clear();
        worker.last_file_retry -= worker.intervals.purge_retry;
        set(&state, true, 2);
        list_folders(&mut state.lock().unwrap());
        worker.block_reader();
        let (tx, rx) = channel();
        tx.send(Message::SetDebugLog(
            DebugLog::open(dir.path().join("logs")).unwrap(),
        ))
        .unwrap();
        tx.send(Message::Command(2, Command::Rebuild)).unwrap();
        tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert_eq!(seen.lock().unwrap().first(), Some(&IndexState::Building));
        assert_eq!(seen.lock().unwrap().last(), Some(&IndexState::Ready));
        assert_eq!(state.lock().unwrap().status.files, 1);
    }

    /// 更新日時と大きさを保って本文を変える。差分だけを反映すると、前の本文が残る。
    fn replace_text(file: &Path, text: &str) {
        let modified = std::fs::metadata(file).unwrap().modified().unwrap();
        std::fs::write(file, text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// 命令を受け付けた後、任意の時点で作業用のスレッドを動かす。
    fn queued_indexer(
        path: &Path,
        folders: &[SearchFolder],
    ) -> (Indexer, Worker, Receiver<Message>) {
        let (indexer, mut worker, rx) = pending_indexer(path, folders);
        worker.handle(1, Command::Enable(folders.to_vec()));
        (indexer, worker, rx)
    }

    fn pending_indexer(
        path: &Path,
        folders: &[SearchFolder],
    ) -> (Indexer, Worker, Receiver<Message>) {
        let state = shared(true, 1);
        state.lock().unwrap().folders = folders.to_vec();
        let worker = worker(path.into(), state.clone(), Arc::default());
        let (tx, rx) = channel();
        let indexer = Indexer {
            inner: Arc::new(Inner {
                tx,
                shared: state,
                order: worker.order.clone(),
                thread: Mutex::new(None),
                index_path: path.into(),
                reader: worker.reader.clone(),
                note_source: worker.note_source.clone(),
                #[cfg(windows)]
                folder_settings: None,
                browser: Arc::new(BrowserSync::spawn(
                    path.with_extension("copy"),
                    PURGE_RETRY,
                    || {},
                )),
            }),
        };
        (indexer, worker, rx)
    }

    fn restart_and_check(path: &Path, folders: &[SearchFolder], reads: usize) {
        let state = shared(true, 1);
        state.lock().unwrap().folders = folders.to_vec();
        let mut worker = worker(path.into(), state.clone(), Arc::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        worker.on_status =
            Arc::new(move |status| seen.lock().unwrap().push((status.state, status.files)));
        CONTENT_READS.set(Some(Vec::new()));
        worker.handle(1, Command::Enable(folders.to_vec()));
        assert_eq!(CONTENT_READS.take().unwrap().len(), reads);
        let events = events.lock().unwrap();
        assert_eq!(
            events.first(),
            Some(&(IndexState::Building, folders.len() - reads))
        );
        assert_eq!(events.last(), Some(&(IndexState::Ready, folders.len())));
        assert!(!worker.suspended && !erase_marker(path).exists());
        let index = worker.index.as_ref().unwrap();
        assert_eq!(
            index.search(&["改訂版".into()], 8).unwrap().len(),
            folders.len()
        );
        assert!(index.search(&["初回版".into()], 8).unwrap().is_empty());
    }

    fn rebuild_folders(dir: &Path) -> [SearchFolder; 3] {
        ["資料", "別紙", "参考"].map(|name| {
            let root = dir.join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("a.txt"), "初回版").unwrap();
            SearchFolder::register(&root).unwrap()
        })
    }

    fn revise_files(folders: &[SearchFolder]) {
        for folder in folders {
            replace_text(&Path::new(&folder.path).join("a.txt"), "改訂版");
        }
    }

    // [IDX-102][IDX-104]
    #[test]
    fn rebuild_search_during_scan() {
        check_rebuild_search(None, false);
    }

    // [IDX-102][IDX-104]
    #[test]
    fn rebuild_search_after_folder_change() {
        check_rebuild_search(Some(true), false);
        check_rebuild_search(Some(false), false);
    }

    // [IDX-102][IDX-104][IDX-106]
    #[test]
    fn rebuild_search_after_queued_folder_change() {
        check_rebuild_search(Some(true), true);
        check_rebuild_search(Some(false), true);
    }

    fn check_rebuild_search(add_folder: Option<bool>, before_start: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let first = Path::new(&folders[0].path).join("a.txt");
        let second = Path::new(&folders[1].path).join("a.txt");
        let initial = if add_folder == Some(true) {
            &folders[..2]
        } else {
            &folders[..]
        };
        std::fs::write(Path::new(&folders[2].path).join("b.txt"), "参考資料").unwrap();
        let (indexer, mut worker, rx) = queued_indexer(&path, initial);
        revise_files(&folders);
        let mut notes = vec![note_doc("a", "出張費の精算")];
        notes.extend((1..8).map(|i| note_doc(&i.to_string(), "精算")));
        indexer.set_note_source(MemoryNotes::with(notes));
        indexer.rebuild().unwrap();
        indexer.set_notes(true);
        if before_start {
            indexer.set_folders(if add_folder == Some(true) {
                folders.to_vec()
            } else {
                folders[1..].to_vec()
            });
        }
        let checked = Arc::new(Mutex::new(false));
        let seen = checked.clone();
        let notes_at_start = Mutex::new(0);
        let checked_second = Arc::new(Mutex::new(false));
        let seen_second = checked_second.clone();
        let search = indexer.clone();
        worker.on_status = Arc::new(move |status| {
            if status.state == IndexState::Ready {
                search.inner.tx.send(Message::Shutdown).unwrap();
                return;
            }
            let count_notes = || search.search(&["精算".into()], None, 8).1.len();
            if status.done == 0 {
                // フォルダ変更の命令を受け取る間にもノートが入る。
                *notes_at_start.lock().unwrap() = count_notes();
                // 次の資料の進捗が通知の間引きにかからないようにする。
                std::thread::sleep(Duration::from_millis(300));
            }
            if status.done == 1 {
                if let Some(add) = add_folder {
                    // 通知中は命令の順序を守るロックを持つ。フォルダ変更の受け付けを再現する。
                    let mut shared = search.inner.shared.lock().unwrap();
                    if shared.generation == 2 {
                        let current = if add {
                            folders.to_vec()
                        } else {
                            folders[1..].to_vec()
                        };
                        shared.folders = current.clone();
                        list_folders(&mut shared);
                        shared.generation += 1;
                        search
                            .inner
                            .tx
                            .send(Message::Command(
                                shared.generation,
                                Command::SetFolders(current),
                            ))
                            .unwrap();
                        return;
                    }
                }
                assert!(erase_marker(&path).exists());
                let hits = search.search(&["改訂版".into()], None, 8).0;
                let removed = add_folder == Some(false);
                let expected = if removed { &second } else { &first };
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].path, *expected);
                assert!(search.file_to_open(expected).is_some());
                if removed {
                    assert!(search.file_to_open(&first).is_none());
                }
                assert_eq!(search.search(&["出張費".into()], None, 8).1.len(), 1);
                assert_eq!(count_notes(), *notes_at_start.lock().unwrap() + 1);
                assert_eq!(search.inner.reader.lock().unwrap().blocks, 0);
                *seen.lock().unwrap() = true;
                std::thread::sleep(Duration::from_millis(300));
            }
            if status.done == 2 {
                assert!(erase_marker(&path).exists());
                assert_eq!(count_notes(), *notes_at_start.lock().unwrap() + 2);
                *seen_second.lock().unwrap() = true;
            }
        });
        worker.run(rx);
        assert!(*checked.lock().unwrap());
        assert!(*checked_second.lock().unwrap());
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
    }

    // [IDX-102]
    #[test]
    fn rebuild_reloads_every_note_except_the_one_being_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let indexer = Indexer::spawn(path.clone(), |_| {});
        indexer.set_note_source(MemoryNotes::with(
            ["a", "b", "c"].map(|id| note_doc(id, "精算")).to_vec(),
        ));
        indexer.enable(Vec::new());
        indexer.set_recording_note(Some("b"));
        indexer.set_notes(true);
        // 録音中のノートは検索にも出ないので、索引の行を読んで確かめる。
        let stored = || {
            let index = SearchIndex::open_existing(&path).unwrap();
            let mut ids = index.note_ids().unwrap();
            ids.sort();
            ids
        };
        let found = || indexer.search(&["精算".into()], None, 8).1.len();
        wait_for(&indexer, "ノートの索引", |_| found() == 2);
        assert_eq!(stored(), ["a", "c"]);

        // 「索引を作り直す」のコマンドと同じ順で呼ぶ。
        indexer.rebuild().unwrap();
        indexer.set_notes(true);
        wait_for(&indexer, "ノートの入れ直し", |_| found() == 2);
        assert_eq!(stored(), ["a", "c"]);
        stop(indexer);
    }

    // [IDX-105][IDX-125]
    #[test]
    fn rebuild_search_defers_notes_while_locked() {
        // 全件を読み直す場合と、フォルダ変更後に変更のない資料だけが残った場合。
        for (all, file_first) in [(true, true), (true, false), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let root = dir.path().join("資料");
            std::fs::create_dir(&root).unwrap();
            for i in 0..8 {
                std::fs::write(root.join(format!("{i}.txt")), "予算").unwrap();
            }
            let (indexer, mut worker, rx) =
                queued_indexer(&path, &[SearchFolder::register(&root).unwrap()]);
            indexer.set_note_source(MemoryNotes::with(
                (0..8).map(|i| note_doc(&i.to_string(), "精算")).collect(),
            ));
            worker.reset_notes(indexer.set_notes(true));
            if file_first {
                indexer.set_recording_note(Some("0"));
            }
            // フォルダの登録とノートの一覧の取得が済んだ時点で、別の接続が書き込みを始める。
            indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
            // 実行時間に依存しないように、SQLite がロック解除を待とうとした回数を数える。
            let waits = worker.index.as_mut().unwrap().count_lock_waits();
            let lock = rusqlite::Connection::open(&path).unwrap();
            lock.execute_batch("BEGIN IMMEDIATE").unwrap();
            worker.build(1, all, worker.changes);
            assert_eq!(indexer.status().state, IndexState::Ready);
            worker.load_next_note();
            assert_eq!(
                waits.try_iter().count(),
                usize::from(all) + usize::from(!file_first)
            );
            assert_eq!(worker.file_writes_paused_at.is_some(), all);
            lock.execute_batch("ROLLBACK").unwrap();

            worker.intervals = file_retry_intervals();
            let thread = std::thread::spawn(move || worker.run(rx));
            let expected = if file_first { 7 } else { 8 };
            wait_for(
                &indexer,
                "資料と録音中を除くノートの再試行",
                |_| {
                    indexer.search(&["精算".into()], None, 8).1.len() == expected
                        && indexer.search(&["予算".into()], None, 8).0.len() == 8
                },
            );
            indexer.shutdown();
            thread.join().unwrap();
        }
    }

    // [IDX-105][IDX-125]
    #[test]
    fn rebuild_lock_retries_note_during_scan() {
        check_note_retry_during_scan(false);
    }

    // [IDX-105][IDX-122]
    #[test]
    fn rebuild_lock_retries_clear_during_scan() {
        check_note_retry_during_scan(true);
    }

    fn check_note_retry_during_scan(reset: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        indexer.set_note_source(MemoryNotes::with(vec![
            note_doc("a", "精算"),
            note_doc("b", "精算"),
        ]));
        worker.reset_notes(indexer.set_notes(true));
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        if reset {
            worker.load_next_note();
            indexer.set_notes(false);
            indexer.set_notes(true);
        }
        // フォルダ変更後の走査で、最初の資料は変更がなく、ノートだけがロックに当たる。
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (mut done, mut total) = (0, 0);
        assert!(worker.scan_folder(Path::new(&folders[0].path), false, 1, &mut done, &mut total));
        assert_eq!(waits.try_iter().count(), 1);
        assert!(indexer.search(&["精算".into()], None, 8).1.is_empty());
        lock.execute_batch("ROLLBACK").unwrap();

        // 時計を待たずに再試行の時刻にし、最後のフォルダを読む前に検索する。
        worker.last_note_retry -= worker.intervals.purge_retry;
        assert!(worker.scan_folder(Path::new(&folders[1].path), true, 1, &mut done, &mut total));
        assert_eq!(done, 2);
        assert_eq!(
            indexer.search(&["精算".into()], None, 8).1.len(),
            if reset { 1 } else { 2 }
        );
    }

    // [IDX-105][IDX-125]
    #[test]
    fn rebuild_lock_waits_once_across_note_retry_interval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        indexer.set_note_source(MemoryNotes::with(vec![
            note_doc("a", "精算"),
            note_doc("b", "精算"),
        ]));
        worker.reset_notes(indexer.set_notes(true));
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        worker.load_next_note();
        worker.last_note_retry -= worker.intervals.purge_retry;
        worker.build(1, false, worker.changes);
        assert_eq!(indexer.status().state, IndexState::Ready);
        assert_eq!(waits.try_iter().count(), 1);
        assert!(worker.note_queue_paused);
        assert!(!worker.note_retry_due());
        worker.retry_notes();
        assert_eq!(
            waits.try_iter().count(),
            1,
            "走査の外ではロックの解除を待つ"
        );
        lock.execute_batch("ROLLBACK").unwrap();
        worker.retry_notes();
        worker.load_next_note();
        assert_eq!(indexer.search(&["精算".into()], None, 8).1.len(), 2);
    }

    // [IDX-125]
    #[test]
    fn rebuild_lock_resumes_notes_on_new_request() {
        for rebuild in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let (indexer, mut worker, _rx) = queued_indexer(&path, &rebuild_folders(dir.path()));
            indexer.set_note_source(MemoryNotes::with(vec![
                note_doc("a", "精算"),
                note_doc("b", "精算"),
            ]));
            worker.reset_notes(indexer.set_notes(true));
            indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
            let waits = worker.index.as_mut().unwrap().count_lock_waits();
            let lock = rusqlite::Connection::open(&path).unwrap();
            lock.execute_batch("BEGIN IMMEDIATE").unwrap();
            worker.load_next_note();
            assert_eq!(waits.try_iter().count(), 1);
            assert!(worker.note_queue_paused);
            lock.execute_batch("ROLLBACK").unwrap();
            if rebuild {
                indexer.rebuild().unwrap();
                indexer.set_notes(true);
                worker.handle_queued(2, Command::Rebuild);
            } else {
                worker.reset_notes(indexer.set_notes(false));
                worker.reset_notes(indexer.set_notes(true));
                worker.load_next_note();
                worker.load_next_note();
            }
            assert_eq!(
                indexer.search(&["精算".into()], None, 8).1.len(),
                2,
                "作り直し={rebuild}"
            );
        }
    }

    // [IDX-105][IDX-125]
    #[test]
    fn rebuild_lock_defers_deleted_notes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        for n in 0..12 {
            std::fs::write(Path::new(&folders[0].path).join(format!("{n}.txt")), "予算").unwrap();
        }
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        let source = MemoryNotes::with((0..12).map(|n| note_doc(&n.to_string(), "精算")).collect());
        indexer.set_note_source(source.clone());
        worker.reset_notes(indexer.set_notes(true));
        source.notes.lock().unwrap().clear();
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        worker.build(1, false, worker.changes);
        assert_eq!(waits.try_iter().count(), 1);
        assert_eq!(worker.note_queue.len(), 11);
        lock.execute_batch("ROLLBACK").unwrap();
    }

    // [IDX-111][IDX-112]
    #[test]
    fn rebuild_lock_defers_folder_registration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders: Vec<_> = (0..6)
            .map(|n| {
                let root = dir.path().join(format!("資料{n}"));
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("a.txt"), "初回版").unwrap();
                SearchFolder::register(&root).unwrap()
            })
            .collect();
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        revise_files(&folders);
        // 索引を空にした直後、最初のフォルダの登録からロックに当たる。
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = Arc::new(Mutex::new(rusqlite::Connection::open(&path).unwrap()));
        let writer = lock.clone();
        worker.on_status = Arc::new(move |status| {
            if status.state == IndexState::Building && status.done == 0 {
                writer
                    .lock()
                    .unwrap()
                    .execute_batch("BEGIN IMMEDIATE")
                    .unwrap();
            }
        });
        indexer.rebuild().unwrap();
        worker.handle_queued(2, Command::Rebuild);
        assert_eq!(indexer.status().state, IndexState::Ready);
        assert_eq!(indexer.status().files, 0);
        assert!(indexer.status().folders.iter().all(|row| row.files == 0));
        assert_eq!(waits.try_iter().count(), 1);
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        worker.on_status = Arc::new(|_| {});
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Command(2, Command::Rebuild))
        ));
        indexer.set_folders(folders[1..].to_vec());
        worker.handle_queued(3, Command::SetFolders(folders[1..].to_vec()));
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Command(3, Command::SetFolders(_)))
        ));
        assert_eq!(waits.try_iter().count(), 0);
        assert!(indexer.search(&["改訂版".into()], None, 8).0.is_empty());
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        lock.lock().unwrap().execute_batch("ROLLBACK").unwrap();

        worker.intervals = file_retry_intervals();
        let thread = std::thread::spawn(move || worker.run(rx));
        wait_for(&indexer, "見送ったフォルダの再登録", |status| {
            status.files == 5 && status.state == IndexState::Ready
        });
        assert!(indexer.status().folders.iter().all(|row| row.files == 1));
        let hits = indexer.search(&["改訂版".into()], None, 8).0;
        assert_eq!(hits.len(), 5);
        assert!(hits
            .iter()
            .all(|hit| !hit.path.starts_with(&folders[0].path)));
        indexer.shutdown();
        thread.join().unwrap();
    }

    // [IDX-109]
    #[test]
    fn rebuild_lock_keeps_registering_after_local_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_first BEFORE INSERT ON bindings
            WHEN NEW.folder LIKE '%資料' BEGIN SELECT RAISE(ABORT, '登録不可'); END;",
        )
        .unwrap();
        revise_files(&folders);
        indexer.rebuild().unwrap();
        worker.handle_queued(2, Command::Rebuild);
        assert_eq!(indexer.status().state, IndexState::Ready);
        assert_eq!(indexer.status().files, 2);
        assert_eq!(indexer.status().folders[0].files, 0);
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 2);
    }

    #[test]
    fn rebuild_lock_waits_for_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        indexer.set_note_source(MemoryNotes::with(vec![note_doc("a", "精算")]));
        worker.reset_notes(indexer.set_notes(true));
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        assert!(worker.receive_timeout(ROOT_CHECK_INTERVAL, false).is_zero());
        worker.pause_note_queue();
        assert_eq!(
            worker.receive_timeout(ROOT_CHECK_INTERVAL, false),
            ROOT_CHECK_INTERVAL
        );
        assert!(worker.receive_timeout(ROOT_CHECK_INTERVAL, true).is_zero());
    }

    // [IDX-056][IDX-111]
    #[test]
    fn folder_lock_at_startup_keeps_other_sources() {
        check_folder_lock(true, false);
    }

    // [IDX-056][IDX-111]
    #[test]
    fn folder_lock_on_change_keeps_other_sources() {
        check_folder_lock(false, false);
    }

    // [IDX-056][IDX-111]
    #[test]
    fn folder_lock_after_file_failure_keeps_other_sources() {
        check_folder_lock(false, true);
    }

    fn check_folder_lock(startup: bool, file_first: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let other = PathBuf::from(&folders[1].path).join("a.txt");
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        let source = MemoryNotes::with(vec![note_doc("a", "精算")]);
        indexer.set_note_source(source.clone());
        worker.reset_notes(indexer.set_notes(true));
        worker.load_next_note();
        // 同じ場所に作り直したフォルダの前の識別子を残す。
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute(
            "UPDATE bindings SET root = 'old' WHERE folder = ?1",
            [root.to_string_lossy()],
        )
        .unwrap();
        revise_files(&folders[..1]);
        if startup {
            worker.index = None;
            worker.open_index().unwrap();
        }
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        // 最初の書き込みの待ちが終わると同時にロックを解除する。
        let waits = worker
            .index
            .as_mut()
            .unwrap()
            .on_lock_wait(move || lock.execute_batch("ROLLBACK").unwrap());
        if file_first {
            let file = PathBuf::from(&folders[2].path).join("a.txt");
            std::fs::write(&file, "予算の変更").unwrap();
            worker.apply_changes(BTreeSet::from([file]));
            assert!(worker.writes_paused());
        }
        CONTENT_READS.set(Some(Vec::new()));
        if startup {
            worker.handle(1, Command::Enable(folders.to_vec()));
        } else {
            worker.apply_changes(BTreeSet::from([root.clone()]));
        }
        let check_search = || {
            let hits = indexer.search(&["初回版".into()], None, 8).0;
            assert!(hits.iter().any(|hit| hit.path == other));
            assert!(!hits.iter().any(|hit| hit.path.starts_with(&root)));
            assert_eq!(indexer.search(&["精算".into()], None, 8).1.len(), 1);
        };
        assert_eq!(waits.try_iter().count(), 1);
        assert!(!worker.suspended && !erase_marker(&path).exists());
        assert_eq!(worker.index.as_ref().unwrap().binding(&root).unwrap(), None);
        check_search();
        let _ = worker.files_to_retry(1);
        let deferred = std::mem::take(&mut worker.deferred_folders);
        worker.apply_changes(deferred);
        worker.load_next_note();
        check_search();
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 1);
        assert_eq!(CONTENT_READS.take().unwrap(), [root.join("a.txt")]);
        assert_eq!(source.reads.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    // [IDX-111][IDX-114]
    #[test]
    fn rebuild_lock_resumes_folders_on_new_request() {
        for rebuild in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let folders = rebuild_folders(dir.path());
            let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
            indexer.set_folders(folders.to_vec());
            let waits = worker.index.as_mut().unwrap().count_lock_waits();
            let lock = rusqlite::Connection::open(&path).unwrap();
            lock.execute_batch("BEGIN IMMEDIATE").unwrap();
            worker.handle_queued(2, Command::SetFolders(folders.to_vec()));
            assert_eq!(waits.try_iter().count(), 1);
            assert_eq!(worker.deferred_folders.len(), 3);
            drop(lock);
            if rebuild {
                indexer.rebuild().unwrap();
                worker.handle_queued(3, Command::Rebuild);
            } else {
                indexer.disable();
                worker.handle_queued(3, Command::Disable);
                indexer.enable(folders.to_vec());
                worker.handle_queued(4, Command::Enable(folders.to_vec()));
            }
            assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 3);
            assert!(worker.deferred_folders.is_empty());
        }
    }

    // [IDX-111]
    #[test]
    fn rebuild_lock_skips_deletions_and_note_reset_after_deferred_registration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        worker
            .index
            .as_ref()
            .unwrap()
            .remove_folder(Path::new(&folders[0].path))
            .unwrap();
        std::fs::remove_file(Path::new(&folders[1].path).join("a.txt")).unwrap();
        indexer.set_note_source(MemoryNotes::with(vec![note_doc("a", "精算")]));
        indexer.set_notes(true);
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        worker.build(1, false, worker.changes);
        assert_eq!(waits.try_iter().count(), 1);
        assert_eq!(indexer.status().files, 1);
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 1);
    }

    // [IDX-105]
    #[test]
    fn rebuild_lock_restores_timeout_after_scan_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        indexer.set_note_source(MemoryNotes::with(vec![note_doc("a", "精算")]));
        let generation = indexer.set_notes(true);
        worker.reset_notes(generation);
        worker.pause_note_queue();
        worker.last_note_retry -= worker.intervals.purge_retry;
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        worker.load_scan_note(generation);
        assert!(worker.notes_need_retry());
        assert_eq!(worker.index.as_ref().unwrap().lock_wait_ms(), 2000);
        drop(lock);
        worker.last_note_retry -= worker.intervals.purge_retry;
        worker.load_scan_note(generation);
        assert!(!worker.notes_need_retry());
        assert_eq!(worker.index.as_ref().unwrap().lock_wait_ms(), 2000);
    }

    // [IDX-111]
    #[test]
    fn folder_lock_defers_erasing_unbound_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        for folder in &folders {
            worker
                .index
                .as_ref()
                .unwrap()
                .unbind(Path::new(&folder.path))
                .unwrap();
        }
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        indexer.set_folders(Vec::new());
        worker.handle_queued(2, Command::SetFolders(Vec::new()));
        assert!(matches!(rx.try_recv(), Ok(Message::Command(2, _))));
        assert_eq!(waits.try_iter().count(), 1);
        assert!(!worker.suspended);
        assert_eq!(worker.unverified.len(), 3);
        drop(lock);
        worker.intervals = file_retry_intervals();
        let thread = std::thread::spawn(move || worker.run(rx));
        wait_for(&indexer, "登録を外した資料の消去", |_| {
            SearchIndex::open_existing(&path)
                .unwrap()
                .folders()
                .unwrap()
                .is_empty()
        });
        indexer.shutdown();
        thread.join().unwrap();
    }

    // [IDX-126]
    #[test]
    fn full_index_keeps_small_notes_during_retry() {
        check_full_note(false);
    }

    // [IDX-126]
    #[test]
    fn full_index_keeps_small_notes_during_rebuild() {
        check_full_note(true);
    }

    fn check_full_note(rebuild: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        let large = note_doc("a", &"精算".repeat(20000));
        indexer.set_note_source(MemoryNotes::with(vec![
            large.clone(),
            note_doc("b", "精算"),
            note_doc("c", "精算"),
        ]));
        worker.reset_notes(indexer.set_notes(true));
        let index = worker.index.as_ref().unwrap();
        index.limit_free_pages();
        assert_eq!(
            index.upsert_note(&large).unwrap_err().diagnostic().kind,
            crate::error::ErrorKind::DiskFull
        );
        if rebuild {
            indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
            worker.build(1, false, worker.changes);
        } else {
            worker.note_retry.extend(worker.note_queue.drain(..));
            worker.retry_notes();
        }
        assert_eq!(indexer.search(&["精算".into()], None, 8).1.len(), 2);
        assert_eq!(worker.note_retry, BTreeSet::from(["a".into()]));
    }

    // [IDX-056]
    #[test]
    fn full_index_keeps_changes_after_folder_removal() {
        check_full_folder(true, false);
    }

    // [IDX-056]
    #[test]
    fn full_index_keeps_changes_after_folder_replacement() {
        check_full_folder(false, false);
    }

    // [IDX-056]
    #[test]
    fn full_index_registers_another_folder_during_replacement() {
        check_full_folder(false, true);
    }

    fn check_full_folder(remove: bool, add: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        std::fs::write(root.join("a.txt"), "削除対象").unwrap();
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders[..2]);
        let conn = rusqlite::Connection::open(&path).unwrap();
        // 最初のフォルダの行を消すときだけ、空き容量を超える書き込みを行う。
        conn.execute_batch(
            "CREATE TABLE scratch (data BLOB);
            CREATE TRIGGER fill_on_delete BEFORE DELETE ON docs
            WHEN OLD.body = '削除対象' BEGIN INSERT INTO scratch VALUES (zeroblob(1048576)); END;",
        )
        .unwrap();
        if !remove {
            conn.execute(
                "UPDATE bindings SET root = 'old' WHERE folder = ?1",
                [root.to_string_lossy()],
            )
            .unwrap();
        }
        let index = worker.index.as_ref().unwrap();
        index.limit_free_pages();
        assert_eq!(
            index.remove_folder(&root).unwrap_err().diagnostic().kind,
            crate::error::ErrorKind::DiskFull
        );
        if remove || add {
            let current = if remove {
                folders[1..2].to_vec()
            } else {
                folders.to_vec()
            };
            indexer.set_folders(current.clone());
            worker.handle_queued(2, Command::SetFolders(current));
        } else {
            worker.apply_changes(BTreeSet::from([root.clone()]));
        }
        if add {
            assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 2);
        } else {
            let file = Path::new(&folders[1].path).join("b.txt");
            std::fs::write(&file, "追加資料").unwrap();
            worker.apply_changes(BTreeSet::from([file]));
            assert_eq!(indexer.search(&["追加資料".into()], None, 8).0.len(), 1);
        }
        assert!(indexer.search(&["削除対象".into()], None, 8).0.is_empty());
        assert!(worker.unverified.contains(&root));
    }

    fn replace_watched_folder(root: &Path) {
        std::fs::rename(root, root.with_extension("old")).unwrap();
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join("b.txt"), "改訂版").unwrap();
    }

    fn check_recreated_folder(indexer: &Indexer, worker: &Worker, root: &Path) {
        let status = indexer.status();
        let folder = status
            .folders
            .iter()
            .find(|f| Path::new(&f.path) == root)
            .unwrap();
        assert!(!folder.missing);
        assert!(!folder.unconfirmed);
        assert_eq!(folder.files, 0);
        assert_eq!(worker.watched[root], Root::open(root).unwrap().id());
    }

    // 変更通知をまとめている間に、期限を迎えた再試行を 1 回処理する。
    fn run_retry(indexer: &Indexer, worker: Worker, rx: Receiver<Message>) {
        indexer.inner.tx.send(Message::Rescan).unwrap();
        indexer.inner.tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
    }

    /// 同じ場所で作り直したフォルダの資料は、新しい実体から読み直して索引に入ってから開ける。
    // [CMP-073]
    #[test]
    fn a_file_in_a_recreated_folder_is_opened_after_it_is_indexed_again() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let file = root.join("a.txt");
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        assert!(indexer.file_to_open(&file).is_some());

        replace_watched_folder(root);
        std::fs::write(&file, "改訂版").unwrap();
        assert!(
            indexer.file_to_open(&file).is_none(),
            "索引にあるのは、前の実体の資料"
        );
        worker.check_roots();
        assert_eq!(
            indexer.search(&["改訂版".into()], None, 8).0.len(),
            2,
            "新しい実体から読み直す"
        );
        assert!(indexer.file_to_open(&file).is_some());
    }

    // [IDX-097][IDX-056][IDX-111]
    #[test]
    fn recreated_folder_waits_for_retry_after_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let other = Path::new(&folders[1].path);
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..2]);
        replace_watched_folder(root);
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let waits = worker
            .index
            .as_mut()
            .unwrap()
            .on_lock_wait(move || drop(lock));
        worker.check_roots();
        assert_eq!(waits.try_iter().count(), 1);
        assert!(worker.deferred_folders.contains(root));
        check_recreated_folder(&indexer, &worker, root);

        // 登録を見送っている間に作り直した別のフォルダも、見張りに戻す。
        replace_watched_folder(other);
        worker.check_roots();
        assert!(worker.deferred_folders.contains(other));
        check_recreated_folder(&indexer, &worker, other);
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        std::fs::write(root.join("c.txt"), "追記").unwrap();
        worker.check_roots();
        assert_eq!(indexer.status().files, 0);
        assert_eq!(waits.try_iter().count(), 0);
        worker.last_file_retry -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        assert_eq!(indexer.status().files, 3);
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 2);
        assert_eq!(indexer.search(&["追記".into()], None, 8).0.len(), 1);
    }

    fn fill_index_on_delete(worker: &Worker) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(&worker.index_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE scratch (data BLOB);
            CREATE TRIGGER fill_on_delete BEFORE DELETE ON docs
            BEGIN INSERT INTO scratch VALUES (zeroblob(1048576)); END;",
        )
        .unwrap();
        worker.index.as_ref().unwrap().limit_free_pages();
        conn
    }

    fn truncated_folder(dir: &Path) -> (Indexer, Worker, Receiver<Message>, PathBuf) {
        let folders = rebuild_folders(dir);
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.join(INDEX_FILE_FOR_TEST), &folders[..1]);
        worker.limits.max_files = 1;
        std::fs::write(root.join("extra.txt"), "追加資料").unwrap();
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert_eq!(indexer.status().files, 1);
        assert!(indexer.status().folders[0].truncated);
        (indexer, worker, rx, root)
    }

    // [IDX-097]
    #[test]
    fn truncated_folder_recreated_during_lock_shows_only_zero() {
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root) = truncated_folder(dir.path());
        replace_watched_folder(&root);
        let lock = rusqlite::Connection::open(&worker.index_path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let waits = worker
            .index
            .as_mut()
            .unwrap()
            .on_lock_wait(move || drop(lock));
        worker.check_roots();
        assert_eq!(waits.try_iter().count(), 1);
        assert!(worker.deferred_folders.contains(&root));
        check_recreated_folder(&indexer, &worker, &root);
        assert!(!indexer.status().folders[0].truncated);
    }

    // [IDX-097]
    #[test]
    fn truncated_folder_recreated_on_full_disk_shows_only_zero() {
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root) = truncated_folder(dir.path());
        replace_watched_folder(&root);
        let _conn = fill_index_on_delete(&worker);
        worker.check_roots();
        assert!(worker.unverified.contains(&root));
        check_recreated_folder(&indexer, &worker, &root);
        assert!(!indexer.status().folders[0].truncated);
    }

    // [IDX-042]
    #[test]
    fn truncated_folder_reselected_on_full_disk_shows_only_zero() {
        check_truncated_folder_reselection(false);
    }

    // [IDX-042]
    #[test]
    fn truncated_folder_reselected_while_index_is_locked_shows_only_zero() {
        check_truncated_folder_reselection(true);
    }

    fn check_truncated_folder_reselection(locked: bool) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root) = truncated_folder(dir.path());
        replace_watched_folder(&root);
        let _conn = if locked {
            worker.index = None;
            OPEN_WAITS.set(Some(0));
            exclusive_lock(&worker.index_path)
        } else {
            fill_index_on_delete(&worker)
        };
        let folders = vec![SearchFolder::register(&root).unwrap()];
        let initial = indexer.set_folders(folders.clone());
        let events = Arc::new(Mutex::new(vec![initial]));
        let seen = events.clone();
        worker.on_status = Arc::new(move |status| seen.lock().unwrap().push(status.clone()));
        worker.handle_queued(2, Command::SetFolders(folders));
        if locked {
            assert_eq!(OPEN_WAITS.take(), Some(1));
            assert!(worker.reopen_pending);
        } else {
            assert!(worker.unverified.contains(&root));
        }
        check_recreated_folder(&indexer, &worker, &root);
        assert!(!indexer.status().folders[0].truncated);
        for status in events.lock().unwrap().iter() {
            assert_eq!(status.files, 0);
            assert!(!status.folders[0].truncated);
        }
    }

    // [IDX-003]
    #[test]
    fn truncated_folder_over_limit_again_after_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, rx, root) = truncated_folder(dir.path());
        replace_watched_folder(&root);
        std::fs::write(root.join("c.txt"), "追記").unwrap();
        let conn = fill_index_on_delete(&worker);
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert!(worker.unverified.contains(&root));
        assert!(!indexer.status().folders[0].truncated);
        conn.execute_batch("DROP TRIGGER fill_on_delete").unwrap();
        worker.last_retry -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        assert_eq!(indexer.status().files, 1);
        assert!(indexer.status().folders[0].truncated);
    }

    // [IDX-003][IDX-097]
    #[test]
    fn truncated_folder_keeps_limit_until_replaced_while_index_is_locked() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root) = truncated_folder(dir.path());
        worker.on_status = Arc::new(|status| assert!(status.folders[0].truncated));
        worker.last_emit -= Duration::from_millis(300);
        worker.apply_changes(BTreeSet::from([root.clone()]));
        worker.index = None;
        let _lock = exclusive_lock(&worker.index_path);
        OPEN_WAITS.set(Some(0));
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert!(worker.reopen_pending);
        assert!(indexer.status().folders[0].truncated);

        worker.on_status = Arc::new(|_| {});
        replace_watched_folder(&root);
        worker.check_roots();
        assert_eq!(OPEN_WAITS.take(), Some(2));
        check_recreated_folder(&indexer, &worker, &root);
        assert!(!indexer.status().folders[0].truncated);
    }

    // [IDX-003][IDX-097]
    #[test]
    fn folder_status_after_recreation_while_index_is_locked() {
        check_return_while_locked(false);
    }

    // [IDX-003]
    #[test]
    fn folder_status_after_original_returns_while_index_is_locked() {
        check_return_while_locked(true);
    }

    fn check_return_while_locked(original: bool) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, rx, root) = truncated_folder(dir.path());
        worker.index = None;
        let lock = exclusive_lock(&worker.index_path);
        OPEN_WAITS.set(Some(0));
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert!(worker.reopen_pending);
        assert!(indexer.status().folders[0].truncated);

        let moved = root.with_extension("old");
        std::fs::rename(&root, &moved).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[0].missing);
        if original {
            std::fs::rename(moved, &root).unwrap();
        } else {
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("b.txt"), "改訂版").unwrap();
        }
        worker.check_roots();
        assert_eq!(OPEN_WAITS.take(), Some(3));
        check_recreated_folder(&indexer, &worker, &root);
        assert!(!indexer.status().folders[0].truncated);

        drop(lock);
        worker.last_reopen -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        let row = &indexer.status().folders[0];
        assert_eq!(row.files, 1);
        assert!(!row.missing);
        assert_eq!(row.truncated, original);
    }

    // [IDX-095]
    #[test]
    fn folder_status_after_disappearance_during_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root) = truncated_folder(dir.path());
        std::fs::rename(&root, root.with_extension("old")).unwrap();
        worker.build(1, false, worker.changes);
        assert!(indexer.status().folders[0].missing);
        assert!(!indexer.status().folders[0].truncated);
    }

    // [IDX-038]
    #[test]
    fn folder_status_after_reselecting_truncated_during_rebuild() {
        check_reselection_during_scan(true, false);
    }

    // [IDX-038][IDX-039]
    #[test]
    fn folder_status_after_reselecting_missing_during_rebuild() {
        check_reselection_during_scan(true, true);
    }

    // [IDX-038][IDX-039]
    #[test]
    fn folder_status_after_reselecting_missing_before_next_check() {
        check_reselection_during_scan(false, true);
    }

    fn process_command(worker: &mut Worker, rx: &Receiver<Message>) {
        let Message::Command(generation, command) = rx.try_recv().unwrap() else {
            panic!("一覧の操作による命令")
        };
        worker.handle_queued(generation, command);
    }

    // [IDX-095]
    #[test]
    fn folder_status_pending_missing() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[1].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        std::fs::rename(root, root.with_extension("old")).unwrap();
        worker.mark_missing(root);
        assert!(!indexer.status().folders[1].missing);

        // 一覧の変更が続き、最初の命令は古い世代になる。
        indexer.set_folders(folders.to_vec());
        indexer.enable(folders.to_vec());
        worker.on_status = Arc::new(|s| assert!(s.folders[1].missing));
        process_command(&mut worker, &rx);
        process_command(&mut worker, &rx);
        assert!(indexer.status().folders[1].missing);
    }

    // [IDX-003]
    #[test]
    fn folder_status_pending_limit_and_confirmation() {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let first = Path::new(&folders[0].path);
        let second = Path::new(&folders[1].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        worker.limits.max_files = 1;
        std::fs::write(first.join("extra.txt"), "追加資料").unwrap();
        worker.last_emit = Instant::now();
        assert!(worker.scan_folder(first, false, 1, &mut 0, &mut 0));
        test_hooks::hide_real(second, true);
        assert!(worker.scan_folder(second, false, 1, &mut 0, &mut 0));
        test_hooks::hide_real(second, false);
        assert!(!indexer.status().folders[0].truncated);
        assert!(!indexer.status().folders[1].unconfirmed);

        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| tx.send(s.clone()).unwrap());
        indexer.rebuild().unwrap();
        indexer.set_folders(folders.to_vec());
        process_command(&mut worker, &rx);
        process_command(&mut worker, &rx);
        let first = events.try_recv().unwrap();
        assert!(first.folders[0].truncated);
        assert!(first.folders[1].unconfirmed);
        assert!(!indexer.status().folders[1].unconfirmed);
    }

    // [IDX-038][IDX-039]
    #[test]
    fn folder_status_queued_rebuild_then_reselection() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        let limit = PathBuf::from(&folders[1].path);
        let missing = PathBuf::from(&folders[2].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        worker.limits.max_files = 1;
        std::fs::write(limit.join("extra.txt"), "追加資料").unwrap();
        worker.apply_changes(BTreeSet::from([limit.clone()]));
        std::fs::rename(&missing, missing.with_extension("old")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[1].truncated);
        assert!(indexer.status().folders[2].missing);
        replace_watched_folder(&limit);
        std::fs::create_dir(&missing).unwrap();
        std::fs::write(missing.join("b.txt"), "改訂版").unwrap();
        folders[1] = SearchFolder::register(&limit).unwrap();
        folders[2] = SearchFolder::register(&missing).unwrap();

        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| tx.send(s.clone()).unwrap());
        indexer.rebuild().unwrap();
        let initial = indexer.set_folders(folders.to_vec());
        process_command(&mut worker, &rx);
        process_command(&mut worker, &rx);
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(events.first().unwrap().state, IndexState::Building);
        assert_eq!(events.last().unwrap().state, IndexState::Ready);
        for status in std::iter::once(&initial).chain(&events) {
            for row in &status.folders[1..] {
                assert!(!row.truncated && !row.missing, "{row:?}");
            }
        }
        assert!(indexer.status().folders[1..]
            .iter()
            .all(|row| row.files == 1));
    }

    // [IDX-003]
    #[test]
    fn folder_status_locked_on_folder_change() {
        check_locked_scan_results(false, Command::SetFolders(Vec::new()));
    }

    // [IDX-003]
    #[test]
    fn folder_status_locked_on_enable() {
        check_locked_scan_results(false, Command::Enable(Vec::new()));
    }

    // [IDX-003]
    #[test]
    fn folder_status_locked_on_rebuild() {
        check_locked_scan_results(false, Command::Rebuild);
    }

    // [IDX-003]
    #[cfg(unix)]
    #[test]
    fn folder_status_locked_on_network() {
        check_locked_scan_results(true, Command::SetFolders(Vec::new()));
    }

    fn check_locked_scan_results(network: bool, command: Command) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        if network {
            for folder in &mut folders {
                *folder = SearchFolder::register(Path::new(&format!("/{}", folder.path))).unwrap();
            }
        }
        let changed = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        assert_eq!(worker.polled.contains(&changed), network);
        worker.limits.max_files = 1;
        for folder in &folders[..2] {
            std::fs::write(Path::new(&folder.path).join("extra.txt"), "追加資料").unwrap();
        }
        worker.apply_changes(
            folders[..2]
                .iter()
                .map(|f| PathBuf::from(&f.path))
                .collect(),
        );
        assert!(indexer.status().folders.iter().all(|row| row.truncated));

        worker.index = None;
        let _lock = exclusive_lock(&worker.index_path);
        OPEN_WAITS.set(Some(0));
        worker.apply_changes(BTreeSet::from([changed.clone()]));
        assert!(worker.reopen_pending);
        replace_watched_folder(&changed);
        match command {
            Command::SetFolders(_) => indexer.set_folders(folders.to_vec()),
            Command::Enable(_) => indexer.enable(folders[..2].to_vec()),
            Command::Rebuild => {
                // 開けない索引を削除して作り直すこともできない状態にする。
                worker.index_path = dir.path().join("消せない");
                std::fs::create_dir(&worker.index_path).unwrap();
                indexer.rebuild().unwrap()
            }
            Command::Disable => unreachable!(),
        };
        process_command(&mut worker, &rx);
        OPEN_WAITS.take();
        assert!(worker.index.is_none());
        let status = indexer.status();
        let row = &status.folders[0];
        assert_eq!(row.files, 0);
        assert!(
            !row.missing && !row.unconfirmed && !row.truncated,
            "{row:?}"
        );
        assert!(status.folders[1].truncated);
    }

    // [IDX-095][IDX-096]
    #[test]
    fn folder_status_two_returning_roots() {
        check_two_roots(false);
    }

    // [IDX-097]
    #[test]
    fn folder_status_two_recreated_roots() {
        check_two_roots(true);
    }

    fn check_initial_counts(before: &IndexStatus, start: &IndexStatus, old: usize, new: usize) {
        assert_eq!((before.files, start.files), (old, new));
        assert_ne!(before.files, start.files);
        assert_eq!(
            (start.state, start.done, start.total),
            (IndexState::Building, 0, 0)
        );
    }

    fn check_two_roots(recreated: bool) {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let roots = folders[..2]
            .iter()
            .map(|f| PathBuf::from(&f.path))
            .collect::<Vec<_>>();
        if recreated {
            for root in &roots {
                replace_watched_folder(root);
            }
        } else {
            for root in &roots {
                std::fs::rename(root, root.with_extension("old")).unwrap();
            }
            worker.check_roots();
            assert!(indexer.status().folders.iter().all(|row| row.missing));
            for root in &roots {
                let moved = root.with_extension("old");
                std::fs::write(moved.join("b.txt"), "追加資料").unwrap();
                std::fs::rename(moved, root).unwrap();
            }
        }
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| tx.send(s.clone()).unwrap());
        worker.last_emit -= Duration::from_millis(300);
        let before = indexer.status();
        worker.check_roots();
        let start = events.try_recv().unwrap();
        check_initial_counts(&before, &start, 2, if recreated { 1 } else { 0 });
        assert!(start.folders.iter().all(|row| !row.missing));
        let first = events.try_recv().unwrap();
        assert_eq!((first.state, first.done), (IndexState::Building, 1));
        assert_eq!(first.files, if recreated { 2 } else { 0 });
        assert!(first.folders.iter().all(|row| !row.missing));
        if !recreated {
            assert!(first.folders.iter().all(|row| row.files == 0), "{first:?}");
        }
        for root in roots {
            assert_eq!(worker.watched[&root], Root::open(&root).unwrap().id());
        }
        let text = if recreated {
            "改訂版"
        } else {
            "追加資料"
        };
        assert_eq!(indexer.search(&[text.into()], None, 8).0.len(), 2);
    }

    fn check_return_notifications(
        network: bool,
        run: impl FnOnce(&Indexer, &mut Worker, &Receiver<Message>, Vec<SearchFolder>),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        if network {
            for folder in &mut folders[..2] {
                *folder = SearchFolder::register(Path::new(&format!("/{}", folder.path))).unwrap();
            }
        }
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let roots: Vec<_> = folders[..2]
            .iter()
            .map(|folder| PathBuf::from(&folder.path))
            .collect();
        for root in &roots {
            std::fs::rename(root, root.with_extension("old")).unwrap();
        }
        worker.apply_changes(roots.iter().cloned().collect());
        assert!(indexer.status().folders.iter().all(|row| row.missing));
        for root in &roots {
            let moved = root.with_extension("old");
            std::fs::write(moved.join("b.txt"), "追加資料").unwrap();
            std::fs::rename(moved, root).unwrap();
        }
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |status| tx.send(status.clone()).unwrap());
        worker.last_emit -= Duration::from_millis(300);
        run(&indexer, &mut worker, &rx, folders.to_vec());
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(events.first().unwrap().state, IndexState::Building);
        assert_eq!(events.last().unwrap().state, IndexState::Ready);
        for status in events {
            assert!(status.folders.iter().all(|row| !row.missing), "{status:?}");
        }
        for root in roots {
            if network {
                assert!(worker.polled.contains(&root));
            } else {
                assert_eq!(worker.watched[&root], Root::open(&root).unwrap().id());
            }
        }
        assert_eq!(indexer.search(&["追加資料".into()], None, 8).0.len(), 2);
    }

    // [IDX-095]
    #[test]
    fn folder_status_return_on_add() {
        check_return_notifications(false, |indexer, worker, rx, folders| {
            indexer.set_folders(folders);
            process_command(worker, rx);
        });
    }

    // [IDX-095]
    #[test]
    fn folder_status_return_on_rebuild() {
        check_return_notifications(false, |indexer, worker, rx, _| {
            indexer.rebuild().unwrap();
            process_command(worker, rx);
        });
    }

    // [IDX-095]
    #[test]
    fn folder_status_return_on_enable() {
        check_return_notifications(false, |indexer, worker, rx, folders| {
            indexer.enable(folders[..2].to_vec());
            process_command(worker, rx);
        });
    }

    // [IDX-095]
    #[test]
    fn folder_status_return_on_file_change() {
        check_return_notifications(false, |_, worker, _, folders| {
            worker.apply_changes(BTreeSet::from([Path::new(&folders[0].path).join("a.txt")]));
        });
    }

    // [IDX-095]
    #[test]
    fn folder_status_return_on_reopen() {
        check_return_notifications(false, |_, worker, _, folders| {
            worker.index = None;
            worker.reopen_pending = true;
            worker.reopen();
            assert!(std::mem::take(&mut worker.rescan));
            worker.apply_changes(
                folders[..2]
                    .iter()
                    .map(|folder| PathBuf::from(&folder.path))
                    .collect(),
            );
        });
    }

    // [IDX-095]
    #[test]
    fn folder_status_return_on_watcher_failure() {
        check_return_notifications(false, |_, worker, _, folders| {
            worker.reset_watcher();
            worker.apply_changes(
                folders[..2]
                    .iter()
                    .map(|folder| PathBuf::from(&folder.path))
                    .collect(),
            );
        });
    }

    // [IDX-095]
    #[cfg(unix)]
    #[test]
    fn folder_status_return_on_network_poll() {
        check_return_notifications(true, |_, worker, _, _| {
            worker.apply_changes(worker.polled.iter().cloned().collect());
        });
    }

    // [IDX-095]
    #[cfg(unix)]
    #[test]
    fn folder_status_return_on_network_build() {
        check_return_notifications(true, |indexer, worker, rx, folders| {
            indexer.set_folders(folders);
            process_command(worker, rx);
        });
    }

    fn folder_notifications(worker: &mut Worker) -> Receiver<IndexStatus> {
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |status| tx.send(status.clone()).unwrap());
        worker.last_emit -= Duration::from_millis(300);
        events
    }

    // [IDX-045]
    #[test]
    fn progress_notifications_follow_the_emit_interval() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        let events = folder_notifications(&mut worker);
        worker.intervals.emit = Duration::MAX;
        worker.emit_file_counts(1, false);
        assert_eq!(events.try_iter().count(), 0);
        worker.emit_file_counts(1, true);
        assert_eq!(events.try_iter().count(), 1);
        worker.intervals.emit = Duration::ZERO;
        worker.emit_file_counts(1, false);
        assert_eq!(events.try_iter().count(), 1);
    }

    /// 既定の間隔では、前の進捗の通知から 0.3 秒たつまで、次の進捗を知らせない。
    // [IDX-045]
    #[test]
    fn progress_is_not_notified_again_within_three_hundred_milliseconds() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        assert_eq!(worker.intervals.emit, Duration::from_millis(300));
        let events = folder_notifications(&mut worker);
        // 実行の速さに左右されないよう、前の通知の時刻をいまより後にする
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        worker.emit(1, IndexState::Building, (1, 5), false, None);
        assert_eq!(events.try_iter().count(), 0);
        worker.last_emit = Instant::now() - Duration::from_millis(300);
        worker.emit(1, IndexState::Building, (2, 5), false, None);
        assert_eq!(events.recv().unwrap().done, 2);
    }

    // [IDX-095]
    #[test]
    fn folder_status_counts_clear_on_remove_and_disable() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        let root = Path::new(&folders[0].path);
        std::fs::rename(root, root.with_extension("old")).unwrap();
        worker.check_roots();
        std::fs::rename(root.with_extension("old"), root).unwrap();
        worker.reset_watcher();
        assert!(worker.awaiting_scan.contains(root));

        // 調べ直す前に再び外れた場合も、不在の間は以前の資料を残す。
        std::fs::rename(root, root.with_extension("old")).unwrap();
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        let status = indexer.status();
        assert!(status.folders[0].missing);
        assert_eq!(status.folders[0].files, 1);
        indexer.set_folders(folders[1..].to_vec());
        process_command(&mut worker, &rx);
        assert!(worker.awaiting_scan.is_empty());

        let other = Path::new(&folders[1].path);
        std::fs::rename(other, other.with_extension("old")).unwrap();
        worker.check_roots();
        std::fs::rename(other.with_extension("old"), other).unwrap();
        worker.reset_watcher();
        assert!(worker.awaiting_scan.contains(other));
        indexer.disable();
        process_command(&mut worker, &rx);
        assert!(worker.awaiting_scan.is_empty());
    }

    // [IDX-096]
    #[test]
    fn folder_status_counts_return_during_scan() {
        check_counts_during_scan(false, 3);
    }

    // [IDX-096][IDX-097]
    #[test]
    fn folder_status_counts_recreated_during_scan() {
        check_counts_during_scan(true, 3);
    }

    // [IDX-003][IDX-096]
    #[test]
    fn folder_status_counts_return_over_limit() {
        check_counts_during_scan(false, 2);
    }

    // [IDX-003]
    #[test]
    fn folder_status_counts_replaced_index_shows_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        let root = Path::new(&folders[0].path);
        recreate_over_limit(&mut worker, root);
        let before = indexer.status();
        let events = folder_notifications(&mut worker);
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        let events: Vec<_> = events.try_iter().collect();
        check_initial_counts(&before, &events[0], 1, 0);
        assert_eq!(events[0].folders[0].files, 0);
        assert!(events[0].folders[0].truncated);
        assert_eq!((events[1].state, events[1].done), (IndexState::Building, 1));
        assert_eq!(events.last().unwrap().state, IndexState::Ready);
        for status in &events[1..] {
            assert_eq!(status.folders[0].files, 1, "{status:?}");
            assert!(status.folders[0].truncated);
        }
    }

    fn check_counts_during_scan(recreated: bool, limit: usize) {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, second, last] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        std::fs::write(second.join("b.txt"), "初回版").unwrap();
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        std::fs::rename(&first, first.with_extension("old")).unwrap();
        worker.apply_changes(BTreeSet::from([first.clone()]));
        std::fs::rename(&second, second.with_extension("old")).unwrap();

        worker.limits.max_files = limit;
        let changed = BTreeSet::from([second.clone(), last]);
        let (tx, events) = channel();
        let reader = indexer.clone();
        worker.on_status = Arc::new(move |status| {
            let hits = reader.search(&["初回版".into()], None, 8).0;
            tx.send((
                status.clone(),
                hits.iter().filter(|h| h.path.starts_with(&second)).count(),
            ))
            .unwrap();
            if status.folders[1].missing && status.done == 1 && !first.exists() {
                // 最後のフォルダの進捗通知で、先頭の 2 つを戻す。
                std::fs::rename(first.with_extension("old"), &first).unwrap();
                if recreated {
                    std::fs::create_dir(&second).unwrap();
                } else {
                    std::fs::rename(second.with_extension("old"), &second).unwrap();
                }
                std::fs::write(second.join("c.txt"), "初回版").unwrap();
                std::thread::sleep(Duration::from_millis(300));
            } else if status.done == 2 {
                // 2 つ目のフォルダの最初の資料を反映した直後も確認する。
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        worker.last_emit -= Duration::from_millis(300);
        worker.apply_changes(changed);
        let events: Vec<_> = events.try_iter().collect();
        let (early, hits) = &events[0];
        assert_eq!(
            (early.state, early.done, early.total),
            (IndexState::Ready, 0, 0)
        );
        assert_eq!((early.files, early.folders[1].files, *hits), (4, 2, 2));
        assert!(early.folders[0].missing && early.folders[1].missing);
        let (progress, hits) = &events[1];
        assert_eq!(
            (progress.state, progress.done, progress.total),
            (IndexState::Building, 1, 1)
        );
        assert_eq!(
            (progress.files, progress.folders[1].files, *hits),
            (4, 2, 2)
        );
        assert!(progress.folders[0].missing && progress.folders[1].missing);
        assert!(events.iter().any(|(s, _)| s.done == 2));
        assert!(events.iter().any(|(s, _)| s.done == 3));
        let expected = if recreated { 1 } else { limit };
        for (status, hits) in &events[2..] {
            let row = &status.folders[1];
            assert!(!row.missing);
            if status.state == IndexState::Building {
                assert_eq!(row.files, 0, "{status:?}");
                assert!(!row.truncated, "{status:?}");
                if status.done == 2 {
                    assert_eq!(*hits, 2);
                }
            }
        }
        let (last, hits) = events.last().unwrap();
        assert_eq!(
            (last.state, last.folders[1].files, *hits),
            (IndexState::Ready, expected, expected)
        );
        assert_eq!(last.folders[1].truncated, !recreated && limit == 2);
    }

    // [IDX-042][IDX-056]
    #[test]
    fn folder_status_counts_hidden_until_retry() {
        use super::super::walk::test_hooks::hide_real;
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[1].path);
        drop(queued_indexer(&path, &folders[..2]));
        let lock = exclusive_lock(&path);
        hide_real(&root, true);
        OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..2]);
        OPEN_WAITS.take();
        hide_real(&root, false);
        drop(lock);
        assert!(worker.reopen_pending && indexer.status().folders[1].unconfirmed);
        std::fs::write(root.join("b.txt"), "初回版").unwrap();

        let (tx, events) = channel();
        let reader = indexer.clone();
        let count = move || {
            reader
                .search(&["初回版".into()], None, 8)
                .0
                .iter()
                .filter(|h| h.path.starts_with(&root))
                .count()
        };
        let initial = indexer.set_folders(folders.to_vec());
        assert_eq!((initial.folders[1].files, count()), (0, 0));
        worker.on_status = Arc::new(move |status| tx.send((status.clone(), count())).unwrap());
        process_command(&mut worker, &rx);
        let hidden: Vec<_> = events.try_iter().collect();
        assert_eq!(hidden.first().unwrap().0.state, IndexState::Building);
        assert_eq!(hidden.last().unwrap().0.state, IndexState::Ready);
        for (status, hits) in hidden {
            assert_eq!((status.folders[1].files, hits), (0, 0), "{status:?}");
        }

        worker.last_retry -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        let retried: Vec<_> = events.try_iter().collect();
        for (status, hits) in &retried {
            assert_eq!(status.folders[1].files, *hits, "{status:?}");
        }
        assert_eq!(retried.last().unwrap().1, 2);
    }

    // [IDX-039][IDX-096][IDX-108]
    #[test]
    fn folder_status_counts_reselected_after_lock() {
        check_counts_after_lock(false);
    }

    // [IDX-096][IDX-108]
    #[test]
    fn folder_status_counts_two_additions_after_lock() {
        check_counts_after_lock(true);
    }

    fn check_counts_after_lock(add_twice: bool) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[1].path);
        drop(queued_indexer(&path, &folders[..2]));
        std::fs::rename(&root, root.with_extension("old")).unwrap();
        let lock = exclusive_lock(&path);
        OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..2]);
        OPEN_WAITS.take();
        drop(lock);
        assert!(worker.reopen_pending && indexer.status().folders[1].missing);
        std::fs::rename(root.with_extension("old"), &root).unwrap();
        std::fs::write(root.join("b.txt"), "初回版").unwrap();
        let (tx, events) = channel();
        let reader = indexer.clone();
        worker.on_status = Arc::new(move |s| {
            let hits = reader.search(&["初回版".into()], None, 8).0;
            tx.send((
                s.clone(),
                hits.iter().filter(|h| h.path.starts_with(&root)).count(),
            ))
            .unwrap();
        });
        if add_twice {
            let extra = dir.path().join("補足");
            std::fs::create_dir(&extra).unwrap();
            let mut all = folders.to_vec();
            all.push(SearchFolder::register(&extra).unwrap());
            let initial = indexer.set_folders(folders.to_vec());
            assert_eq!(initial.folders[1].files, 0);
            // 最初のフォルダを読んでいる間に一覧を変更し、走査を中断する。
            std::fs::write(Path::new(&folders[0].path).join("a.txt"), "改訂した資料").unwrap();
            let writer = indexer.clone();
            ON_CONTENT_READ.set(Some(Box::new(move || {
                let next = writer.set_folders(all);
                assert_eq!(next.folders[1].files, 0);
            })));
            process_command(&mut worker, &rx);
        } else {
            let initial = indexer.reselect_folder(&folders[1], folders[..2].to_vec());
            assert_eq!(initial.folders[1].files, 0);
        }
        process_command(&mut worker, &rx);
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(
            events
                .iter()
                .filter(|(s, _)| s.state == IndexState::Building && s.done == 0)
                .count(),
            if add_twice { 2 } else { 1 }
        );
        // 3 件目は 2 番目のフォルダの最後の資料。進捗通知の後に走査完了を知らせる。
        let finished = add_twice.then(|| events.iter().rposition(|(s, _)| s.done == 3).unwrap());
        for (position, (status, hits)) in events.iter().enumerate() {
            let row = &status.folders[1];
            assert!(!row.missing);
            if status.state == IndexState::Building
                && status.done <= 3
                && finished != Some(position)
            {
                assert_eq!(row.files, 0, "{status:?}");
                if status.done <= 1 {
                    assert_eq!(*hits, 1);
                }
            } else {
                assert_eq!((row.files, *hits), (2, 2), "{status:?}");
            }
        }
        let (last, hits) = events.last().unwrap();
        assert_eq!(
            (last.state, last.folders[1].files, *hits),
            (IndexState::Ready, 2, 2)
        );
    }

    // [IDX-044]
    #[test]
    fn folder_status_counts_before_next_on_add() {
        check_before_next_scan(ScanAction::Add, 2);
    }

    // [IDX-044]
    #[test]
    fn folder_status_counts_before_next_on_rescan() {
        check_before_next_scan(ScanAction::Rescan, 2);
    }

    // [IDX-044]
    #[test]
    fn folder_status_counts_before_next_on_late_return() {
        check_before_next_scan(ScanAction::LateReturn, 2);
    }

    // [IDX-044]
    #[test]
    fn folder_status_counts_before_next_on_reselection() {
        check_before_next_scan(ScanAction::Reselect, 2);
    }

    // [IDX-003][IDX-044]
    #[test]
    fn folder_status_counts_before_next_over_limit() {
        for action in [ScanAction::Add, ScanAction::Rescan, ScanAction::Reselect] {
            check_before_next_scan(action, 1);
        }
    }

    // [IDX-044]
    #[test]
    fn folder_status_counts_during_next_list_change() {
        check_before_next_scan(ScanAction::Interrupt, 2);
    }

    enum ScanAction {
        Add,
        Rescan,
        LateReturn,
        Reselect,
        Interrupt,
    }

    fn check_before_next_scan(action: ScanAction, limit: usize) {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, second, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        std::fs::rename(&first, first.with_extension("old")).unwrap();
        if matches!(action, ScanAction::LateReturn) {
            std::fs::rename(&second, second.with_extension("old")).unwrap();
        }
        worker.check_roots();
        assert!(indexer.status().folders[0].missing);
        std::fs::rename(first.with_extension("old"), &first).unwrap();
        std::fs::write(first.join("b.txt"), "初回版").unwrap();
        worker.limits.max_files = limit;

        // 次の一覧の取得を始めた時点で、直前のフォルダの件数を確かめる。
        let reader = indexer.clone();
        let list = folders.to_vec();
        let root = first.clone();
        let interrupt = matches!(action, ScanAction::Interrupt);
        ON_WALK.set(Some((
            second.clone(),
            Box::new(move || {
                let hits = reader.search(&["初回版".into()], None, 8).0;
                let count = hits.iter().filter(|h| h.path.starts_with(&root)).count();
                assert_eq!(count, limit);
                assert_eq!(reader.status().state, IndexState::Building);
                let status = if interrupt {
                    reader.set_folders(list)
                } else {
                    reader.status()
                };
                let row = &status.folders[0];
                assert_eq!(
                    (row.files, row.truncated),
                    (count, limit == 1),
                    "{status:?}"
                );
            }),
        )));
        match action {
            ScanAction::Add => {
                indexer.set_folders(folders.to_vec());
                process_command(&mut worker, &rx);
            }
            ScanAction::Reselect => {
                indexer.reselect_folder(&folders[0], folders[..2].to_vec());
                process_command(&mut worker, &rx);
            }
            ScanAction::LateReturn => {
                // 最初のフォルダを読んでいる間に、次のフォルダも戻る。
                ON_CONTENT_READ.set(Some(Box::new(move || {
                    std::fs::rename(second.with_extension("old"), second).unwrap();
                })));
                worker.apply_changes(BTreeSet::from([first]));
            }
            ScanAction::Rescan | ScanAction::Interrupt => {
                worker.apply_changes(BTreeSet::from([first, second]))
            }
        }
        assert!(ON_WALK.take().is_none());
        if interrupt {
            process_command(&mut worker, &rx);
        }
        assert_eq!(indexer.status().state, IndexState::Ready);
    }

    // [IDX-043]
    #[test]
    fn folder_status_counts_removals_before_read() {
        for returning in [true, false] {
            for build in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let mut folders = rebuild_folders(dir.path());
                folders.sort_by(|a, b| a.path.cmp(&b.path));
                let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
                let list = if returning {
                    &folders[..2]
                } else {
                    &folders[1..2]
                };
                for name in ["b.txt", "c.txt"] {
                    std::fs::write(next.join(name), "初回版").unwrap();
                }
                let (indexer, mut worker, _rx) =
                    queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), list);
                if returning {
                    std::fs::rename(&first, first.with_extension("old")).unwrap();
                    worker.check_roots();
                    std::fs::rename(first.with_extension("old"), first).unwrap();
                }
                for name in ["b.txt", "c.txt"] {
                    std::fs::remove_file(next.join(name)).unwrap();
                }
                std::fs::write(next.join("a.txt"), "改訂版の資料").unwrap();
                let reader = indexer.clone();
                ON_WALK.set(Some((
                    next.clone(),
                    Box::new(move || {
                        let before = reader.status();
                        assert_eq!(before.folders.last().unwrap().files, 3);
                        ON_CONTENT_READ.set(Some(Box::new(move || {
                            let status = reader.status();
                            let hits = reader.search(&["初回版".into()], None, 8).0;
                            assert_eq!(status.revision, before.revision + 1);
                            assert_eq!(status.state, IndexState::Building);
                            assert_eq!(status.files, hits.len());
                            assert_eq!(status.folders.last().unwrap().files, 1);
                            assert_eq!(
                                hits.iter().filter(|h| h.path.starts_with(&next)).count(),
                                1
                            );
                        })));
                    }),
                )));
                if build {
                    worker.build(1, false, worker.changes);
                } else {
                    worker.emit(1, IndexState::Ready, (0, 0), true, None);
                    worker.apply_changes(list.iter().map(|f| PathBuf::from(&f.path)).collect());
                }
                assert!(ON_WALK.take().is_none() && ON_CONTENT_READ.take().is_none());
            }
        }
    }

    // [IDX-041]
    #[test]
    fn folder_status_counts_rebuild_result() {
        check_command_counts(true);
    }

    // [IDX-041]
    #[test]
    fn folder_status_counts_disable_result() {
        check_command_counts(false);
    }

    fn check_command_counts(rebuild: bool) {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        let root = PathBuf::from(&folders[0].path);
        std::fs::write(root.join("b.txt"), "初回版").unwrap();
        worker.limits.max_files = 1;
        worker.apply_changes(BTreeSet::from([root]));
        assert!(indexer.status().folders[0].truncated);
        assert_eq!(indexer.status().files, 3);
        let check = |status: IndexStatus| {
            assert_eq!(status.files, 0);
            assert_eq!(status.folders.len(), 3);
            assert!(status.folders.iter().all(|row| row.files == 0));
            assert!(status.folders[0].truncated);
            assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        };
        if rebuild {
            check(indexer.rebuild().unwrap());
        } else {
            check(indexer.disable());
            check(indexer.enable(folders.to_vec()));
            process_command(&mut worker, &rx);
        }
        process_command(&mut worker, &rx);
        let hits = indexer.search(&["初回版".into()], None, 8).0;
        assert_eq!(hits.len(), 3);
        assert_eq!(indexer.status().files, hits.len());
        for row in indexer.status().folders {
            assert_eq!(
                row.files,
                hits.iter()
                    .filter(|hit| hit.path.starts_with(&row.path))
                    .count()
            );
        }
    }

    // [IDX-041][IDX-057]
    #[test]
    fn folder_status_counts_stop_during_scan() {
        for build in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let mut folders = rebuild_folders(dir.path());
            folders.sort_by(|a, b| a.path.cmp(&b.path));
            let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
            replace_watched_folder(Path::new(&folders[0].path));
            let lock = rusqlite::Connection::open(&path).unwrap();
            lock.execute_batch("BEGIN IMMEDIATE").unwrap();
            let _waits = worker.index.as_mut().unwrap().count_lock_waits();
            let reader = indexer.clone();
            let before = reader.status().revision;
            ON_WALK.set(Some((
                PathBuf::from(&folders[1].path),
                Box::new(move || {
                    let stopped = reader.status();
                    // 全件の作成では、開始時にも 1 回通知する。
                    assert_eq!(stopped.revision, before + if build { 2 } else { 1 });
                    assert_eq!((stopped.state, stopped.files), (IndexState::Building, 0));
                    assert!(stopped.folders.iter().all(|row| row.files == 0));
                    assert!(reader.search(&["初回版".into()], None, 8).0.is_empty());
                }),
            )));
            #[cfg(unix)]
            crate::search::store::test_hooks::DENY_REMOVAL.set(true);
            if build {
                worker.build(1, false, worker.changes);
            } else {
                worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
            }
            #[cfg(unix)]
            crate::search::store::test_hooks::DENY_REMOVAL.set(false);
            assert!(worker.suspended && ON_WALK.take().is_none());
        }
    }

    // [IDX-041]
    #[test]
    fn folder_status_counts_stop_on_erase_retry() {
        for locked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let folders = rebuild_folders(dir.path());
            let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
            // 場所を確認できず、消し直しを待っている行を作る。
            let root = PathBuf::from(&folders[1].path);
            worker.unverified.insert(root.clone());
            worker.shared.lock().unwrap().hidden_folders.insert(root);
            worker.emit(1, IndexState::Ready, (0, 0), true, None);
            assert_eq!(indexer.status().files, 2);
            let lock = rusqlite::Connection::open(&path).unwrap();
            if locked {
                lock.execute_batch("BEGIN IMMEDIATE").unwrap();
            }
            let _waits = worker.index.as_mut().unwrap().count_lock_waits();
            worker.last_retry -= worker.intervals.purge_retry;
            let events = folder_notifications(&mut worker);
            #[cfg(unix)]
            crate::search::store::test_hooks::DENY_REMOVAL.set(true);
            run_retry(&indexer, worker, rx);
            #[cfg(unix)]
            crate::search::store::test_hooks::DENY_REMOVAL.set(false);
            let statuses: Vec<_> = events.try_iter().collect();
            assert_eq!(is_search_suspended(&path), locked);
            if locked {
                assert_eq!(statuses.len(), 1);
                assert_eq!(
                    (statuses[0].state, statuses[0].files),
                    (IndexState::Ready, 0)
                );
                assert!(statuses[0].folders.iter().all(|row| row.files == 0));
            } else {
                assert_eq!(
                    statuses
                        .iter()
                        .filter(|s| s.state == IndexState::Ready)
                        .count(),
                    1
                );
                assert_eq!(statuses.last().unwrap().files, 3);
            }
        }
    }

    // [IDX-058]
    #[test]
    fn folder_status_counts_retry_empty_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..1]);
        worker.shared.lock().unwrap().folders.clear();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let _waits = worker.index.as_mut().unwrap().count_lock_waits();
        #[cfg(unix)]
        crate::search::store::test_hooks::DENY_REMOVAL.set(true);
        worker.reopen();
        #[cfg(unix)]
        crate::search::store::test_hooks::DENY_REMOVAL.set(false);
        assert!(worker.suspended && is_search_suspended(&path));
        assert_eq!(indexer.status().state, IndexState::Ready);
        assert!(indexer.status().folders.is_empty());
        drop(lock);
        worker.last_retry -= worker.intervals.purge_retry;
        run_retry(&indexer, worker, rx);
        assert!(!is_search_suspended(&path));
        assert_eq!(indexer.status().state, IndexState::Ready);
    }

    // [IDX-095][IDX-056]
    #[test]
    fn folder_status_counts_retry_readded_drive() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let [a, r, removed, pending, replaced] =
            ["A", "R", "D", "P", "B"].map(|name| dir.path().join(name));
        let mut folders = Vec::new();
        for root in [&a, &r, &removed, &pending, &replaced] {
            std::fs::create_dir(root).unwrap();
            for i in 0..5 {
                std::fs::write(root.join(format!("{i}.txt")), "初回版").unwrap();
            }
            folders.push(SearchFolder::register(root).unwrap());
        }
        drop(queued_indexer(&path, &folders));
        let lock = exclusive_lock(&path);
        OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        indexer.set_folders(folders[..1].to_vec());
        process_command(&mut worker, &rx);
        OPEN_WAITS.take();
        drop(lock);
        assert!(worker.reopen_pending);
        let file = a.join("0.txt");
        std::fs::write(&file, "改訂版の資料").unwrap();
        worker.apply_changes(BTreeSet::from([file]));
        let hits = |root: &Path| {
            indexer
                .search(&["初回版".into()], None, 32)
                .0
                .iter()
                .filter(|h| h.path.starts_with(root))
                .count()
        };
        for root in [&r, &removed, &pending, &replaced] {
            assert!(worker.shared.lock().unwrap().hidden_folders.contains(root));
            assert_eq!(hits(root), 0);
            assert!(indexer.file_to_open(&root.join("0.txt")).is_none());
        }
        // 消去待ちの行と、選び直して実体が替わった行は戻さない。
        worker.unverified.insert(pending.clone());
        replace_watched_folder(&replaced);
        std::fs::write(replaced.join("0.txt"), "改訂版").unwrap();
        folders.remove(2);
        folders[3] = SearchFolder::register(&replaced).unwrap();
        indexer.set_folders(folders);
        let drive = r.clone();
        let reader = indexer.clone();
        let excluded = [removed.clone(), pending.clone(), replaced.clone()];
        ON_WALK.set(Some((
            a,
            Box::new(move || {
                let hits = reader.search(&["初回版".into()], None, 32).0;
                for root in excluded {
                    assert!(!hits.iter().any(|hit| hit.path.starts_with(&root)));
                    assert!(reader.file_to_open(&root.join("0.txt")).is_none());
                }
                std::fs::rename(&drive, drive.with_extension("old")).unwrap();
            }),
        )));
        process_command(&mut worker, &rx);
        assert!(ON_WALK.take().is_none());
        for root in [&removed, &pending, &replaced] {
            assert_eq!(hits(root), 0);
        }
        for root in [&removed, &pending] {
            assert!(indexer.file_to_open(&root.join("0.txt")).is_none());
        }
        let row = &indexer.status().folders[1];
        assert!(row.missing);
        assert_eq!((row.files, hits(&r)), (5, 5));
    }

    // [IDX-041][IDX-057]
    #[test]
    fn folder_status_counts_retry_resume_build() {
        check_resume_before_walk(true);
    }

    // [IDX-041][IDX-057]
    #[test]
    fn folder_status_counts_retry_resume_changes() {
        check_resume_before_walk(false);
    }

    fn check_resume_before_walk(build: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        replace_watched_folder(Path::new(&folders[0].path));
        let reader = indexer.clone();
        ON_WALK.set(Some((
            PathBuf::from(&folders[1].path),
            Box::new(move || {
                let status = reader.status();
                assert_eq!((status.state, status.files), (IndexState::Building, 0));
                assert!(status.folders.iter().all(|row| row.files == 0));
                assert!(reader.search(&["初回版".into()], None, 8).0.is_empty());
            }),
        )));
        let conn = rusqlite::Connection::open(&path).unwrap();
        let index = worker.index.as_mut().unwrap();
        if build {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            let waits = index.unlock_during_clear(conn);
            worker.build(1, false, worker.changes);
            assert_eq!(waits.try_iter().count(), 3);
        } else {
            // 登録の変更と解除だけ容量不足にする。索引を空にするときは資料が先に消える。
            conn.execute_batch("CREATE TABLE scratch (data BLOB);
                CREATE TRIGGER fill_on_update BEFORE UPDATE ON bindings
                BEGIN INSERT INTO scratch VALUES (zeroblob(1048576)); END;
                CREATE TRIGGER fill_on_delete BEFORE DELETE ON bindings WHEN EXISTS (SELECT 1 FROM docs)
                BEGIN INSERT INTO scratch VALUES (zeroblob(1048576)); END;").unwrap();
            index.limit_free_pages();
            worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
        }
        assert!(!worker.suspended && worker.rescan && ON_WALK.take().is_none());
    }

    // [IDX-057]
    #[test]
    fn folder_status_counts_retry_resume_erase() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        let root = PathBuf::from(&folders[1].path);
        worker.unverified.insert(root.clone());
        worker.shared.lock().unwrap().hidden_folders.insert(root);
        worker.emit(1, IndexState::Ready, (0, 0), true, None);
        assert_eq!(indexer.status().files, 2);
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let waits = worker.index.as_mut().unwrap().unlock_during_clear(lock);
        worker.last_retry -= worker.intervals.purge_retry;
        let events = folder_notifications(&mut worker);
        run_retry(&indexer, worker, rx);
        assert_eq!(waits.try_iter().count(), 3);
        assert!(!is_search_suspended(&path));
        let status = events.try_recv().unwrap();
        assert_eq!((status.state, status.files), (IndexState::Ready, 0));
        assert!(status.folders.iter().all(|row| row.files == 0));
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
    }

    // [IDX-041]
    #[test]
    fn folder_status_counts_retry_resume_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        worker.shared.lock().unwrap().folders.pop();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let waits = worker.index.as_mut().unwrap().unlock_during_clear(lock);
        let events = folder_notifications(&mut worker);
        worker.reopen();
        assert_eq!(waits.try_iter().count(), 3);
        assert!(!worker.suspended && worker.rescan);
        let status = events.try_recv().unwrap();
        assert_eq!((status.state, status.files), (IndexState::Building, 0));
        assert!(status.folders.iter().all(|row| row.files == 0));
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
    }

    // [IDX-044][IDX-096]
    #[test]
    fn folder_update_return_during_build() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let [first, returning, last] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        std::fs::rename(&returning, returning.with_extension("old")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[1].missing);
        let (reader, before_walk) = (indexer.clone(), indexer.clone());
        ON_WALK.set(Some((
            first,
            Box::new(move || {
                std::fs::rename(returning.with_extension("old"), &returning).unwrap();
                ON_WALK.set(Some((
                    returning,
                    Box::new(move || {
                        // 戻ったフォルダは、調べ終えるまで 0 件と表示する。
                        let row = &before_walk.status().folders[1];
                        assert_eq!((row.missing, row.files), (false, 0));
                        ON_WALK.set(Some((
                            last,
                            Box::new(move || {
                                let row = &reader.status().folders[1];
                                assert_eq!((row.missing, row.files), (false, 1));
                            }),
                        )));
                    }),
                )));
            }),
        )));
        worker.build(1, false, worker.changes);
        assert!(ON_WALK.take().is_none());
    }

    // [IDX-044]
    #[test]
    fn folder_update_empty_return() {
        check_empty_return(false);
    }

    // [IDX-044][IDX-053]
    #[test]
    fn folder_update_location_confirmed() {
        check_empty_return(true);
    }

    fn check_empty_return(unconfirmed: bool) {
        use super::super::walk::test_hooks::hide_real;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        std::fs::remove_file(first.join("a.txt")).unwrap();
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        if unconfirmed {
            hide_real(&first, true);
            worker.check_roots();
            hide_real(&first, false);
        } else {
            std::fs::rename(&first, first.with_extension("old")).unwrap();
            worker.check_roots();
            std::fs::rename(first.with_extension("old"), &first).unwrap();
        }
        let row = &indexer.status().folders[0];
        assert_eq!(
            (row.files, row.missing, row.unconfirmed),
            (0, !unconfirmed, unconfirmed)
        );
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        let reader = indexer.clone();
        ON_WALK.set(Some((
            next.clone(),
            Box::new(move || {
                let row = &reader.status().folders[0];
                assert_eq!((row.files, row.missing, row.unconfirmed), (0, false, false));
            }),
        )));
        worker.apply_changes([first, next].into());
        assert!(ON_WALK.take().is_none());
    }

    // [IDX-044][IDX-095]
    #[test]
    fn folder_update_missing_before_large_file() {
        check_before_large_file(true);
    }

    // [IDX-044][IDX-003]
    #[test]
    fn folder_update_limit_before_large_file() {
        check_before_large_file(false);
    }

    fn check_before_large_file(missing: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        worker.limits.max_files = 1;
        let changed = if missing {
            std::fs::rename(&first, first.with_extension("old")).unwrap();
            first
        } else {
            let extra = first.join("b.txt");
            std::fs::write(&extra, "追加資料").unwrap();
            extra
        };
        let large = next.join("a.txt");
        std::fs::write(&large, "初回版".repeat(150_000)).unwrap();
        let reader = indexer.clone();
        ON_CONTENT_READ.set(Some(Box::new(move || {
            let row = &reader.status().folders[0];
            assert_eq!(
                (row.files, row.missing, row.truncated),
                (1, missing, !missing)
            );
        })));
        worker.apply_changes([changed, large].into());
        assert!(ON_CONTENT_READ.take().is_none());
    }

    // [IDX-044]
    #[test]
    fn folder_update_retry_before_new_directory() {
        check_retry_before_new_directory(true);
    }

    // [IDX-044]
    #[test]
    fn folder_update_retry_without_count_change() {
        check_retry_before_new_directory(false);
    }

    fn check_retry_before_new_directory(changed: bool) {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        let file = root.join("a.txt");
        assert!(worker.defer_file_writes(&root, std::slice::from_ref(&file)));
        worker.emit_file_counts(1, true);
        assert_eq!(indexer.status().files, 0);
        let events = folder_notifications(&mut worker);
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        if !changed {
            std::fs::remove_file(&file).unwrap();
        }
        let (folder, path) = worker.files_to_retry(1).pop_front().unwrap();
        assert!(!worker.retry_file(&folder, &path, 1));
        worker.emit_file_counts(1, false);
        assert_eq!(events.try_iter().count(), 0);
        let subdir = root.join("追加");
        std::fs::create_dir(&subdir).unwrap();
        let reader = indexer.clone();
        ON_WALK.set(Some((
            root.clone(),
            Box::new(move || {
                check_notified_count(&reader, &root, usize::from(changed));
            }),
        )));
        worker.apply_changes([subdir].into());
        assert_eq!(events.try_iter().count(), 1 + usize::from(changed));
        assert!(ON_WALK.take().is_none());
    }

    // [IDX-044]
    #[test]
    fn folder_update_same_total() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let [first, second, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        assert!(worker.defer_file_writes(&first, &[first.join("a.txt")]));
        worker.emit_file_counts(1, true);
        assert_eq!(indexer.status().files, 1);
        worker.finish_file_writes(&first, &[first.join("a.txt")]);
        assert!(worker.defer_file_writes(&second, &[second.join("a.txt")]));
        worker.emit_changed_counts(1, None);
        check_notified_count(&indexer, &first, 1);
        check_notified_count(&indexer, &second, 0);
    }

    // [IDX-045]
    #[test]
    fn folder_update_keeps_progress_time() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        worker.emit(1, IndexState::Building, (2, 5), true, Some(123));
        worker.last_emit -= Duration::from_secs(1);
        let last_emit = worker.last_emit;
        assert!(worker.defer_file_writes(root, &[root.join("a.txt")]));
        worker.emit_changed_counts(1, None);
        let status = indexer.status();
        assert_eq!((status.files, status.updated_at), (0, Some(123)));
        assert_eq!(
            (status.state, status.done, status.total),
            (IndexState::Building, 2, 5)
        );
        assert_eq!(worker.last_emit, last_emit);
    }

    // [IDX-111]
    #[test]
    fn folder_update_replaced_while_writes_paused() {
        let dir = tempfile::tempdir().unwrap();
        let (indexer, mut worker, _rx, root) = truncated_folder(dir.path());
        let file = root.join("a.txt");
        let lock = rusqlite::Connection::open(&worker.index_path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let waits = worker
            .index
            .as_mut()
            .unwrap()
            .on_lock_wait(move || drop(lock));
        std::fs::write(&file, "改訂した資料").unwrap();
        worker.apply_changes([file].into());
        assert_eq!(waits.try_iter().count(), 1);
        assert!(worker.folder_writes_paused() && indexer.status().folders[0].truncated);
        replace_watched_folder(&root);
        worker.apply_changes([root.clone()].into());
        assert!(worker.deferred_folders.contains(&root));
        let row = &indexer.status().folders[0];
        assert_eq!((row.files, row.truncated), (0, false));
    }

    // [IDX-044]
    #[test]
    fn folder_update_stops_before_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let [first, second, last] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        ON_WALK.set(Some((
            first,
            Box::new(move || {
                std::fs::rename(&second, second.with_extension("old")).unwrap();
                ON_OPEN.set(Some((
                    last,
                    Box::new(|| panic!("古い世代で次のフォルダを開いた")),
                )));
            }),
        )));
        let shared = worker.shared.clone();
        worker.on_status = Arc::new(move |status| {
            if status.folders[1].missing {
                shared.lock().unwrap().generation += 1;
            }
        });
        worker.build(1, false, worker.changes);
        assert_eq!(worker.generation(), 2);
        assert!(ON_OPEN.take().is_some());
    }

    // [IDX-044]
    #[test]
    fn folder_update_stops_before_rebound_walk() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        replace_watched_folder(&root);
        ON_WALK.set(Some((
            root.clone(),
            Box::new(|| panic!("古い世代で一覧を取得した")),
        )));
        let shared = worker.shared.clone();
        worker.on_status = Arc::new(move |status| {
            assert_eq!(status.files, 0);
            shared.lock().unwrap().generation += 1;
        });
        worker.apply_changes([root].into());
        assert_eq!(worker.generation(), 2);
        assert!(ON_WALK.take().is_some());
    }

    // [IDX-044]
    #[test]
    fn folder_update_stops_before_large_read() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        let small = root.join("b.txt");
        let large = root.join("c.txt");
        std::fs::write(&small, "資料").unwrap();
        std::fs::write(&large, "初回版".repeat(150_000)).unwrap();
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        let shared = worker.shared.clone();
        worker.on_status = Arc::new(move |status| {
            assert_eq!(status.files, 2);
            shared.lock().unwrap().generation += 1;
        });
        CONTENT_READS.set(Some(Vec::new()));
        worker.apply_changes([small.clone(), large].into());
        assert_eq!(worker.generation(), 2);
        assert_eq!(CONTENT_READS.take().unwrap(), [small]);
    }

    // [IDX-044][IDX-003]
    #[test]
    fn folder_update_status_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        let before = indexer.status();
        let events = folder_notifications(&mut worker);
        let id = Root::open(&root).unwrap().id();
        for active in [true, false] {
            if active {
                worker.truncated.insert(root.clone(), id);
            } else {
                worker.truncated.remove(&root);
            }
            worker.emit_changed_counts(1, None);
            let status = events.try_recv().unwrap();
            assert_eq!((status.files, status.folders[0].truncated), (1, active));
        }
        for active in [true, false] {
            if active {
                worker.unplaced.insert(root.clone());
            } else {
                worker.unplaced.remove(&root);
            }
            worker.emit_changed_counts(1, None);
            let status = events.try_recv().unwrap();
            assert_eq!((status.files, status.folders[0].unconfirmed), (1, active));
        }
        assert_eq!(indexer.status().folders, before.folders);
    }

    // [IDX-044][IDX-096]
    #[test]
    fn folder_update_return_while_starting_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let [first, returning, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        std::fs::rename(&returning, returning.with_extension("old")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[1].missing);
        worker.on_status = Arc::new(move |status| {
            if status.folders[1].missing && !returning.exists() {
                std::fs::rename(returning.with_extension("old"), &returning).unwrap();
            }
        });
        let reader = indexer.clone();
        ON_WALK.set(Some((
            first,
            Box::new(move || {
                let row = &reader.status().folders[1];
                assert_eq!((row.missing, row.files), (false, 0));
            }),
        )));
        worker.build(1, false, worker.changes);
        assert!(ON_WALK.take().is_none());
        assert_eq!(indexer.status().folders[1].files, 1);
    }

    // [IDX-044][IDX-096]
    #[test]
    fn folder_update_return_before_directory_removal_scan() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, returning, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let removed = first.join("削除");
        std::fs::create_dir(&removed).unwrap();
        std::fs::rename(&returning, returning.with_extension("old")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[1].missing);
        std::fs::rename(returning.with_extension("old"), &returning).unwrap();
        std::fs::remove_dir(&removed).unwrap();
        let reader = indexer.clone();
        ON_WALK.set(Some((
            first,
            Box::new(move || {
                let row = &reader.status().folders[1];
                assert_eq!((row.missing, row.files), (false, 0));
            }),
        )));
        worker.apply_changes([removed].into());
        assert!(ON_WALK.take().is_none());
        assert_eq!(indexer.status().folders[1].files, 1);
    }

    fn check_notified_count(indexer: &Indexer, root: &Path, expected: usize) {
        let status = indexer.status();
        let hits = indexer.search(&["初回版".into()], None, 16).0;
        let count = hits.iter().filter(|hit| hit.path.starts_with(root)).count();
        assert_eq!(count, expected);
        let row = status
            .folders
            .iter()
            .find(|row| Path::new(&row.path) == root)
            .unwrap();
        assert_eq!(row.files, count, "{status:?}");
        assert_eq!(
            status.files,
            status.folders.iter().map(|row| row.files).sum::<usize>()
        );
    }

    // [IDX-044]
    #[test]
    fn count_update_after_write_failure() {
        check_failed_writes(false);
    }

    // [IDX-044]
    #[test]
    fn count_update_after_deferred_writes() {
        check_failed_writes(true);
    }

    fn check_failed_writes(locked: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        std::fs::write(first.join("b.txt"), "初回版").unwrap();
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders[..2]);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        if locked {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::fs::write(first.join("b.txt"), "初回版の変更").unwrap();
        } else {
            conn.execute_batch("CREATE TRIGGER fail_write BEFORE UPDATE ON docs BEGIN SELECT RAISE(ABORT, 'test'); END;").unwrap();
        }
        std::fs::write(first.join("a.txt"), "初回版の変更").unwrap();
        ON_WALK.set(Some((
            next,
            Box::new(move || {
                check_notified_count(&indexer, &first, if locked { 0 } else { 1 });
            }),
        )));
        worker.build(1, false, worker.changes);
        assert!(ON_WALK.take().is_none());
        assert_eq!(waits.try_iter().count(), usize::from(locked));
    }

    // [IDX-044]
    #[test]
    fn count_update_after_unconfirmed_location() {
        use super::super::walk::test_hooks::hide_real;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let reader = indexer.clone();
        let root = first.clone();
        ON_OPEN.set(Some((
            next.clone(),
            Box::new(move || check_notified_count(&reader, &root, 0)),
        )));
        let root = first.clone();
        ON_WALK.set(Some((
            next.clone(),
            Box::new(move || {
                hide_real(&root, false);
                check_notified_count(&indexer, &root, 0);
            }),
        )));
        hide_real(&first, true);
        worker.apply_changes(BTreeSet::from([first, next]));
        assert!(ON_OPEN.take().is_none() && ON_WALK.take().is_none());
    }

    // [IDX-044]
    #[test]
    fn count_update_before_recreated_folder_walk() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        replace_watched_folder(&root);
        let changed = BTreeSet::from([root.clone()]);
        ON_WALK.set(Some((
            root.clone(),
            Box::new(move || check_notified_count(&indexer, &root, 0)),
        )));
        worker.apply_changes(changed);
        assert!(ON_WALK.take().is_none());
    }

    // [IDX-044]
    #[test]
    fn count_update_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            pending_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let reader = indexer.clone();
        let root = first.clone();
        let second = next.clone();
        ON_CONTENT_READ.set(Some(Box::new(move || {
            ON_OPEN.set(Some((
                second,
                Box::new(move || check_notified_count(&reader, &root, 1)),
            )));
        })));
        ON_WALK.set(Some((
            next,
            Box::new(move || check_notified_count(&indexer, &first, 1)),
        )));
        worker.handle(1, Command::Enable(folders[..2].to_vec()));
        assert!(
            ON_CONTENT_READ.take().is_none()
                && ON_OPEN.take().is_none()
                && ON_WALK.take().is_none()
        );
    }

    // [IDX-044]
    #[test]
    fn count_update_before_large_file_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        let old = root.join("a.txt");
        let new = root.join("b.txt");
        let large = root.join("c.txt");
        std::fs::rename(&old, &new).unwrap();
        std::fs::write(&large, "初回版".repeat(150_000)).unwrap();
        ON_CONTENT_READ.set(Some(Box::new(move || {
            ON_CONTENT_READ.set(Some(Box::new(move || {
                assert_eq!(indexer.status().state, IndexState::Ready);
                check_notified_count(&indexer, &root, 1);
            })));
        })));
        worker.apply_changes(BTreeSet::from([old, new, large]));
        assert!(ON_CONTENT_READ.take().is_none());
    }

    // [IDX-044]
    #[test]
    fn count_update_before_late_return() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, last, returning] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        std::fs::rename(&returning, returning.with_extension("old")).unwrap();
        worker.check_roots();
        let edit = first.join("a.txt");
        let deleted = last.join("a.txt");
        std::fs::write(&edit, "初回版の変更").unwrap();
        std::fs::remove_file(&deleted).unwrap();
        ON_WALK.set(Some((
            returning.clone(),
            Box::new(move || check_notified_count(&indexer, &last, 0)),
        )));
        ON_CONTENT_READ.set(Some(Box::new(move || {
            std::fs::rename(returning.with_extension("old"), returning).unwrap();
        })));
        worker.apply_changes(BTreeSet::from([edit, deleted]));
        assert!(ON_WALK.take().is_none() && ON_CONTENT_READ.take().is_none());
    }

    #[test]
    fn count_update_between_retried_folders() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        for folder in &folders[..2] {
            let root = Path::new(&folder.path);
            assert!(worker.defer_file_writes(root, &[root.join("a.txt")]));
        }
        worker.emit_file_counts(1, true);
        assert_eq!(indexer.status().files, 0);
        worker.last_file_retry -= worker.intervals.purge_retry;
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        let first = PathBuf::from(&folders[0].path);
        let reader = indexer.clone();
        ON_CONTENT_READ.set(Some(Box::new(move || {
            ON_CONTENT_READ.set(Some(Box::new(move || {
                check_notified_count(&reader, &first, 1)
            })));
        })));
        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        for _ in 0..2 {
            indexer
                .inner
                .tx
                .send(Message::SetDebugLog(log.clone()))
                .unwrap();
        }
        indexer.inner.tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert!(ON_CONTENT_READ.take().is_none());
        assert_eq!(indexer.status().files, 2);
    }

    // [IDX-044]
    #[test]
    fn count_update_before_large_file_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        std::fs::write(root.join("b.txt"), vec![b'x'; 1024 * 1024]).unwrap();
        let (indexer, mut worker, _rx) =
            pending_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        ON_CONTENT_READ.set(Some(Box::new(move || {
            ON_CONTENT_READ.set(Some(Box::new(move || {
                let status = indexer.status();
                assert_eq!(status.state, IndexState::Building);
                check_notified_count(&indexer, &root, 1);
            })));
        })));
        worker.handle(1, Command::Enable(folders[..1].to_vec()));
        assert!(ON_CONTENT_READ.take().is_none());
    }

    // [IDX-044][IDX-108]
    #[test]
    fn count_update_before_reopened_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker) = locked_start(&path, &folders[..2]);
        let other = PathBuf::from(&folders[1].path);
        let file = Path::new(&folders[0].path).join("a.txt");
        std::fs::write(&file, "初回版の変更").unwrap();
        assert_eq!(indexer.status().files, 0);
        ON_CONTENT_READ.set(Some(Box::new(move || {
            assert_eq!(indexer.status().state, IndexState::Ready);
            check_notified_count(&indexer, &other, 1);
        })));
        worker.apply_changes(BTreeSet::from([file]));
        assert!(ON_CONTENT_READ.take().is_none());
    }

    // [IDX-043]
    #[test]
    fn count_update_after_partial_progress_and_deletion() {
        for rescan in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let folders = rebuild_folders(dir.path());
            let root = PathBuf::from(&folders[0].path);
            let group = root.join("group");
            std::fs::create_dir(&group).unwrap();
            let removed = group.join("old.txt");
            let (indexer, mut worker, _rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
            // 先頭の 1 件だけを通知した後、残りの進捗を間引く。
            worker.emit(1, IndexState::Building, (1, 2), true, None);
            std::fs::write(&removed, "初回版").unwrap();
            worker.last_emit = Instant::now() + Duration::from_secs(60);
            assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
            assert_eq!(indexer.status().files, 1);
            std::fs::remove_dir_all(&group).unwrap();
            let added = root.join("new.txt");
            std::fs::write(&added, "初回版").unwrap();
            let events = folder_notifications(&mut worker);
            worker.apply_changes(BTreeSet::from([
                if rescan { group } else { removed },
                added,
            ]));
            assert_eq!(events.try_recv().unwrap().files, 1);
            assert_eq!(indexer.status().files, 2);
        }
    }

    // [IDX-044]
    #[test]
    fn count_update_skips_unchanged_folders() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        let events = folder_notifications(&mut worker);
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
        assert_eq!(events.try_recv().unwrap().state, IndexState::Ready);
        assert_eq!(events.try_iter().count(), 0);
    }

    #[test]
    fn folder_status_stays_ready_between_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let mut changed = BTreeSet::new();
        for folder in &folders[..2] {
            let file = Path::new(&folder.path).join("b.txt");
            std::fs::write(&file, "初回版").unwrap();
            changed.insert(file);
        }
        assert_eq!(indexer.status().state, IndexState::Ready);
        // 2 件目を読む直前に、1 件目だけが反映された状態を確かめる。
        ON_CONTENT_READ.set(Some(Box::new(move || {
            ON_CONTENT_READ.set(Some(Box::new(move || {
                let status = indexer.status();
                let hits = indexer.search(&["初回版".into()], None, 8).0;
                assert_eq!(status.state, IndexState::Ready);
                assert_eq!(hits.len(), 3);
                assert_eq!(status.files, hits.len());
                for row in status.folders {
                    assert_eq!(
                        row.files,
                        hits.iter()
                            .filter(|h| h.path.starts_with(&row.path))
                            .count()
                    );
                }
            })));
        })));
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        worker.apply_changes(changed);
        assert!(ON_CONTENT_READ.take().is_none());
    }

    // [IDX-043]
    #[test]
    fn folder_status_counts_retry_before_read() {
        check_individual_removals(false);
    }

    // [IDX-043]
    #[test]
    fn folder_status_counts_retry_before_walk() {
        check_individual_removals(true);
    }

    fn check_individual_removals(walk: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let [first, next, _] = folders.each_ref().map(|f| PathBuf::from(&f.path));
        for root in [&first, &next] {
            std::fs::write(root.join("b.txt"), "初回版").unwrap();
        }
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let mut changed = BTreeSet::new();
        for root in [&first, &next] {
            let file = root.join("b.txt");
            std::fs::remove_file(&file).unwrap();
            changed.insert(file);
        }
        let file = next.join("a.txt");
        std::fs::write(&file, "改訂版の資料").unwrap();
        let check = Box::new(move || {
            let status = indexer.status();
            let hits = indexer.search(&["初回版".into()], None, 8).0;
            assert_eq!(hits.len(), if walk { 3 } else { 2 });
            assert_eq!(status.files, hits.len());
            for row in status.folders {
                assert_eq!(
                    row.files,
                    hits.iter()
                        .filter(|h| h.path.starts_with(&row.path))
                        .count()
                );
            }
        });
        if walk {
            ON_WALK.set(Some((next.clone(), check)));
            changed.insert(next);
        } else {
            ON_CONTENT_READ.set(Some(check));
            changed.insert(file);
        }
        worker.last_emit = Instant::now() + Duration::from_secs(60);
        worker.apply_changes(changed);
        assert!(ON_CONTENT_READ.take().is_none() && ON_WALK.take().is_none());
    }

    // [IDX-041][IDX-057]
    #[test]
    fn folder_status_counts_stop_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let _waits = worker.index.as_mut().unwrap().count_lock_waits();
        worker.shared.lock().unwrap().folders.pop();
        let events = folder_notifications(&mut worker);
        #[cfg(unix)]
        crate::search::store::test_hooks::DENY_REMOVAL.set(true);
        worker.reopen();
        #[cfg(unix)]
        crate::search::store::test_hooks::DENY_REMOVAL.set(false);
        assert!(worker.suspended && worker.rescan);
        let status = events.try_recv().unwrap();
        assert_eq!((status.state, status.files), (IndexState::Building, 0));
        assert!(status.folders.iter().all(|row| row.files == 0));
        assert_eq!(indexer.status().revision, status.revision);
        assert!(events.try_recv().is_err());
    }

    // [IDX-042][IDX-095][IDX-056]
    #[test]
    fn folder_status_counts_reopen_preserves_other_folders() {
        for case in [
            Reopen::Normal,
            Reopen::Locked,
            Reopen::Full,
            Reopen::CannotRemove,
        ] {
            check_reopen_on_change(case);
        }
    }

    // [IDX-042]
    #[test]
    fn folder_status_counts_reopen_restores_hidden_folders() {
        for case in [
            Reopen::Scan,
            Reopen::Original,
            Reopen::AddAgain,
            Reopen::Enable,
        ] {
            check_reopen_on_change(case);
        }
    }

    enum Reopen {
        Scan,
        Original,
        AddAgain,
        Enable,
        Normal,
        Locked,
        Full,
        CannotRemove,
        WatchFailed,
    }

    fn check_reopen_on_change(case: Reopen) {
        use crate::search::store::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let [a, b, c, missing, removed] =
            ["A", "B", "C", "M", "R"].map(|name| dir.path().join(name));
        let mut folders = Vec::new();
        for (root, count) in [(&a, 3), (&b, 5), (&c, 4), (&missing, 6), (&removed, 1)] {
            std::fs::create_dir(root).unwrap();
            for i in 0..count {
                std::fs::write(root.join(format!("{i}.txt")), "初回版").unwrap();
            }
            folders.push(SearchFolder::register(root).unwrap());
        }
        drop(queued_indexer(&path, &folders));
        let old = folders.pop().unwrap();
        std::fs::rename(&missing, missing.with_extension("old")).unwrap();
        replace_watched_folder(&b);
        std::fs::write(b.join("c.txt"), "改訂版").unwrap();
        folders[1] = SearchFolder::register(&b).unwrap();
        let lock = exclusive_lock(&path);
        test_hooks::OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        assert_eq!(test_hooks::OPEN_WAITS.take(), Some(1));
        drop(lock);
        assert!(worker.reopen_pending);
        let file = a.join("0.txt");
        std::fs::write(&file, "改訂版の資料").unwrap();
        let count = |indexer: &Indexer, root: &Path| {
            let hits = indexer
                .search(&["初回版".into(), "改訂版".into()], None, 32)
                .0;
            hits.iter().filter(|hit| hit.path.starts_with(root)).count()
        };
        if matches!(case, Reopen::WatchFailed) {
            worker.reset_watcher();
            let events = folder_notifications(&mut worker);
            let before = indexer.status();
            worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
            let start = events.try_recv().unwrap();
            check_initial_counts(&before, &start, 0, 13);
            assert_eq!(start.folders[1].files, 0);
            let first = events.try_recv().unwrap();
            assert_eq!(
                (first.state, first.done, first.folders[1].files),
                (IndexState::Building, 1, 0)
            );
            for status in events
                .try_iter()
                .filter(|s| s.state == IndexState::Building && s.done <= 3)
            {
                assert_eq!(status.folders[1].files, 0);
            }
            assert_eq!(
                (indexer.status().folders[1].files, count(&indexer, &b)),
                (2, 2)
            );
            return;
        }
        worker.open_index().unwrap();
        let index = worker.index.as_mut().unwrap();
        let waits = index.count_lock_waits();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let locked = matches!(case, Reopen::Locked | Reopen::CannotRemove);
        if locked {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        } else if matches!(case, Reopen::Full) {
            conn.execute_batch(
                "CREATE TABLE scratch (data BLOB);
                CREATE TRIGGER fill_on_unbind BEFORE DELETE ON bindings
                BEGIN INSERT INTO scratch VALUES (zeroblob(1048576)); END;",
            )
            .unwrap();
            index.limit_free_pages();
            assert_eq!(
                index.unbind(&b).unwrap_err().diagnostic().kind,
                crate::error::ErrorKind::DiskFull
            );
        }
        #[cfg(unix)]
        test_hooks::DENY_REMOVAL.set(matches!(case, Reopen::CannotRemove));
        worker.apply_changes(BTreeSet::from([file]));
        #[cfg(unix)]
        test_hooks::DENY_REMOVAL.set(false);
        assert_eq!(waits.try_iter().count(), usize::from(locked));
        assert!(!worker.suspended);
        assert_eq!(
            (indexer.status().folders[1].files, count(&indexer, &b)),
            (0, 0)
        );
        assert_eq!(
            (indexer.status().folders[2].files, count(&indexer, &c)),
            (4, 4)
        );
        assert_eq!(
            (indexer.status().folders[3].files, count(&indexer, &missing)),
            (6, 6)
        );
        assert_eq!(count(&indexer, &removed), 0);
        drop(conn);
        assert_eq!(worker.index.as_ref().unwrap().stored_rows(&b).unwrap(), 5);
        assert!(worker.shared.lock().unwrap().hidden_folders.contains(&b));
        match case {
            Reopen::Scan => {
                worker.apply_changes(BTreeSet::from([b.clone()]));
                assert_eq!(count(&indexer, &b), 2);
                assert_eq!(count(&indexer, &removed), 0);
                assert!(worker
                    .shared
                    .lock()
                    .unwrap()
                    .hidden_folders
                    .contains(&removed));
                worker.reopen();
            }
            Reopen::Original => {
                // 消す前に同じ登録が一覧に戻れば、登録の書き換えは不要。
                folders.push(old);
                indexer.set_folders(folders);
                process_command(&mut worker, &rx);
                assert_eq!(count(&indexer, &removed), 1);
            }
            Reopen::AddAgain => {
                let mut list = folders.clone();
                list.remove(1);
                indexer.set_folders(list);
                process_command(&mut worker, &rx);
                indexer.set_folders(folders);
                process_command(&mut worker, &rx);
            }
            Reopen::Enable => {
                indexer.disable();
                indexer.enable(folders);
                process_command(&mut worker, &rx);
                process_command(&mut worker, &rx);
            }
            Reopen::Normal => {
                let (reader, _worker, _rx) = pending_indexer(&path, &folders);
                assert_eq!(count(&reader, &removed), 0);
                assert_eq!(count(&reader, &c), 4);
                drop(reader);
                worker.reopen();
                worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
                assert_eq!(
                    worker
                        .index
                        .as_ref()
                        .unwrap()
                        .stored_rows(&removed)
                        .unwrap(),
                    0
                );
            }
            _ => return,
        }
        assert_eq!(
            (indexer.status().folders[1].files, count(&indexer, &b)),
            (2, 2)
        );
        assert!(worker.shared.lock().unwrap().hidden_folders.is_empty());
    }

    // [IDX-041]
    #[test]
    fn folder_status_counts_suspended_at_startup() {
        check_suspended_counts(Suspension::Startup);
    }

    // [IDX-041][IDX-057]
    #[test]
    fn folder_status_counts_suspended_on_replacement() {
        check_suspended_counts(Suspension::Replacement);
    }

    // [IDX-041]
    #[test]
    fn folder_status_counts_suspended_on_rebuild() {
        check_suspended_counts(Suspension::Rebuild);
    }

    enum Suspension {
        Startup,
        Replacement,
        Rebuild,
    }

    fn check_suspended_counts(case: Suspension) {
        use crate::search::store::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = if matches!(case, Suspension::Startup) {
            let (indexer, _worker, _rx) = queued_indexer(&path, &folders[..2]);
            indexer.rebuild().unwrap();
            pending_indexer(&path, &folders[..2])
        } else {
            queued_indexer(&path, &folders[..2])
        };
        let events = folder_notifications(&mut worker);
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        test_hooks::OPEN_WAITS.set(Some(0));
        let _waits = worker.index.as_mut().map(SearchIndex::count_lock_waits);
        // Windows と同様に、使用中の索引は消し直しても削除できない。
        #[cfg(unix)]
        test_hooks::DENY_REMOVAL.set(true);
        match case {
            Suspension::Startup => worker.handle(1, Command::Enable(folders[..2].to_vec())),
            Suspension::Replacement => {
                replace_watched_folder(Path::new(&folders[0].path));
                worker.check_roots();
            }
            Suspension::Rebuild => {
                indexer.rebuild().unwrap();
                process_command(&mut worker, &rx);
            }
        }
        #[cfg(unix)]
        test_hooks::DENY_REMOVAL.set(false);
        test_hooks::OPEN_WAITS.take();
        assert!(worker.suspended && is_search_suspended(&path));
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        let stopped: Vec<_> = events.try_iter().collect();
        assert!(!stopped.is_empty());
        for status in stopped {
            assert_eq!(status.folders.len(), 2);
            assert!(
                status.folders.iter().all(|row| row.files == 0),
                "{status:?}"
            );
            assert_eq!(status.files, 0);
        }
        drop(lock);
        worker.invalidate_all();
        assert!(worker.rescan && !worker.suspended);
        worker.apply_changes(
            folders[..2]
                .iter()
                .map(|f| PathBuf::from(&f.path))
                .collect(),
        );
        let last = events.try_iter().last().unwrap();
        assert_eq!((last.state, last.files), (IndexState::Ready, 2));
        let hits = indexer
            .search(&["初回版".into(), "改訂版".into()], None, 8)
            .0;
        for row in last.folders {
            assert_eq!(row.files, 1);
            assert_eq!(
                row.files,
                hits.iter()
                    .filter(|hit| hit.path.starts_with(&row.path))
                    .count()
            );
        }
    }

    // [IDX-042]
    #[test]
    fn folder_status_counts_reopen_on_change() {
        check_reopen_on_change(Reopen::WatchFailed);
        check_reopened_binding(|_, worker, _, folders| {
            let file = Path::new(&folders[0].path).join("a.txt");
            std::fs::write(&file, "初回版を更新").unwrap();
            worker.apply_changes(BTreeSet::from([file]));
        });
    }

    // [IDX-042][IDX-056]
    #[test]
    fn folder_status_counts_reopen_before_change_by_note() {
        check_reopened_binding(|_, worker, _, folders| {
            worker.remove_note("削除したノート".into());
            assert!(worker.index.is_some());
            worker.apply_changes(BTreeSet::from([PathBuf::from(&folders[0].path)]));
        });
    }

    // [IDX-042][IDX-108][IDX-056]
    #[test]
    fn folder_status_counts_reopen_on_retry() {
        check_reopened_binding(|_, worker, _, folders| {
            worker.reopen();
            // 全件の再走査を始める前に、以前の実体の資料を消しておく。
            let index = worker.index.as_ref().unwrap();
            assert_eq!(index.stored_rows(Path::new(&folders[1].path)).unwrap(), 0);
        });
    }

    // [IDX-042][IDX-056]
    #[test]
    fn folder_status_counts_reopen_on_add() {
        check_reopened_binding(reopen_on_add);
    }

    fn check_reopened_binding(
        run: impl FnOnce(&Indexer, &mut Worker, &Receiver<Message>, &[SearchFolder]),
    ) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let mut folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[1].path);
        for i in 1..5 {
            std::fs::write(root.join(format!("{i}.txt")), "初回版").unwrap();
        }
        drop(queued_indexer(&path, &folders[..2]));
        // 選び直した登録だけが保存され、索引には以前の実体の行が残っている。
        replace_watched_folder(&root);
        std::fs::write(root.join("c.txt"), "改訂版").unwrap();
        folders[1] = SearchFolder::register(&root).unwrap();
        let lock = exclusive_lock(&path);
        OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..2]);
        assert_eq!(OPEN_WAITS.take(), Some(1));
        assert!(worker.reopen_pending);
        drop(lock);

        let reader = indexer.clone();
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| {
            let hits = reader
                .search(&["初回版".into(), "改訂版".into()], None, 8)
                .0;
            tx.send((
                s.folders[1].files,
                hits.iter().filter(|h| h.path.starts_with(&root)).count(),
            ))
            .unwrap();
        });
        run(&indexer, &mut worker, &rx, &folders);
        if worker.reopen_pending {
            worker.reopen();
        }
        if std::mem::take(&mut worker.rescan) {
            worker.apply_changes(
                folders[..2]
                    .iter()
                    .map(|f| PathBuf::from(&f.path))
                    .collect(),
            );
        }
        let events: Vec<_> = events.try_iter().collect();
        for &(files, hits) in &events {
            assert_eq!(files, hits, "{events:?}");
        }
        assert_eq!(events.last(), Some(&(2, 2)));
    }

    // [IDX-108]
    #[test]
    fn folder_status_counts_change_while_locked() {
        check_startup_reopen_with_event(
            |worker, folders| {
                worker.apply_changes(BTreeSet::from([Path::new(&folders[0].path).join("a.txt")]));
            },
            reopen_on_add,
        );
    }

    // [IDX-108]
    #[test]
    fn folder_status_counts_watcher_failure_while_locked() {
        check_startup_reopen_with_event(
            |worker, folders| {
                worker.reset_watcher();
                worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
            },
            reopen_on_add,
        );
    }

    fn reopen_on_add(
        indexer: &Indexer,
        worker: &mut Worker,
        rx: &Receiver<Message>,
        folders: &[SearchFolder],
    ) {
        indexer.set_folders(folders.to_vec());
        process_command(worker, rx);
    }

    fn check_startup_reopen(
        run: impl FnOnce(&Indexer, &mut Worker, &Receiver<Message>, &[SearchFolder]),
    ) {
        check_startup_reopen_with_event(|_, _| {}, run);
    }

    fn check_startup_reopen_with_event(
        while_locked: impl FnOnce(&mut Worker, &[SearchFolder]),
        run: impl FnOnce(&Indexer, &mut Worker, &Receiver<Message>, &[SearchFolder]),
    ) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        drop(queued_indexer(&path, &folders[..2]));
        let lock = exclusive_lock(&path);
        OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..2]);
        while_locked(&mut worker, &folders[..2]);
        OPEN_WAITS.take();
        assert!(worker.reopen_pending);
        let before = indexer.status();
        assert_eq!(before.files, 0);
        drop(lock);

        let events = folder_notifications(&mut worker);
        run(&indexer, &mut worker, &rx, &folders);
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(events.first().unwrap().state, IndexState::Building);
        assert_eq!(events.last().unwrap().state, IndexState::Ready);
        for status in events {
            assert_eq!(status.folders[1].files, 1, "{status:?}");
        }
        assert!(before.updated_at.is_none());
        assert!(indexer.status().updated_at.is_some());
    }

    // [IDX-108][IDX-046]
    #[test]
    fn folder_status_startup_reopen_on_retry() {
        check_startup_reopen(|_, worker, _, folders| {
            worker.reopen();
            assert!(std::mem::take(&mut worker.rescan));
            worker.apply_changes(
                folders[..2]
                    .iter()
                    .map(|f| PathBuf::from(&f.path))
                    .collect(),
            );
        });
    }

    // [IDX-108][IDX-046]
    #[test]
    fn folder_status_startup_reopen_on_add() {
        check_startup_reopen(|indexer, worker, rx, folders| {
            indexer.set_folders(folders.to_vec());
            process_command(worker, rx);
        });
    }

    // [IDX-108][IDX-046]
    #[test]
    fn folder_status_startup_reopen_on_enable() {
        check_startup_reopen(|indexer, worker, rx, folders| {
            indexer.enable(folders[..2].to_vec());
            process_command(worker, rx);
        });
    }

    // [IDX-108][IDX-046]
    #[test]
    fn folder_status_startup_reopen_on_watcher_failure() {
        check_startup_reopen(|_, worker, _, folders| {
            worker.reset_watcher();
            worker.apply_changes(
                folders[..2]
                    .iter()
                    .map(|f| PathBuf::from(&f.path))
                    .collect(),
            );
        });
    }

    // [IDX-008][IDX-046]
    #[test]
    fn folder_status_restart_with_existing_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path()).to_vec();
        drop(queued_indexer(&path, &folders));
        let state = shared(true, 1);
        state.lock().unwrap().replace_folders(folders.clone());
        let mut worker = worker(path, state, Arc::default());
        let events = folder_notifications(&mut worker);
        worker.handle(1, Command::Enable(folders));
        let first = events.try_recv().unwrap();
        assert_eq!(first.state, IndexState::Building);
        assert!(first.folders.iter().all(|row| row.files == 1));
    }

    #[cfg(unix)]
    fn network_folders(dir: &Path) -> [SearchFolder; 3] {
        let mut folders = rebuild_folders(dir);
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        for folder in &mut folders[..2] {
            *folder = SearchFolder::register(Path::new(&format!("/{}", folder.path))).unwrap();
        }
        folders
    }

    #[cfg(unix)]
    fn check_network_confirmation(
        run: impl Fn(&Indexer, &mut Worker, &Receiver<Message>, &[SearchFolder]),
    ) {
        use super::super::walk::test_hooks::hide_real;
        for confirmed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let folders = network_folders(dir.path());
            let root = Path::new(&folders[1].path);
            std::fs::write(root.join("a.txt"), "共有資料").unwrap();
            let (indexer, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
            let hits = || indexer.search(&["共有資料".into()], None, 8).0.len();
            assert_eq!(hits(), 1);
            hide_real(root, true);
            worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
            assert!(indexer.status().folders[1].unconfirmed);
            assert_eq!(hits(), 0);
            hide_real(root, !confirmed);
            let events = folder_notifications(&mut worker);
            run(&indexer, &mut worker, &rx, &folders);
            let events: Vec<_> = events.try_iter().collect();
            assert_eq!(events.first().unwrap().state, IndexState::Building);
            assert_eq!(events.last().unwrap().state, IndexState::Ready);
            for status in events {
                let row = &status.folders[1];
                assert_eq!(row.unconfirmed, !confirmed, "{status:?}");
                assert!(!row.missing);
            }
            hide_real(root, false);
            assert_eq!(hits(), usize::from(confirmed));
        }
    }

    /// 見張れないネットワークのドライブのフォルダは、30 分ごとに見直して変更を反映する。
    // [IDX-090]
    #[cfg(unix)]
    #[test]
    fn a_network_folder_is_rescanned_every_thirty_minutes() {
        const MINUTE: Duration = Duration::from_secs(60);
        for (elapsed, files) in [(29 * MINUTE, 1), (30 * MINUTE, 2)] {
            let dir = tempfile::tempdir().unwrap();
            let folders = network_folders(dir.path());
            let root = PathBuf::from(&folders[0].path);
            let (indexer, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
            assert!(worker.polled.contains(&root) && !worker.watched.contains_key(&root));
            std::fs::write(root.join("b.txt"), "追加資料").unwrap();

            worker.last_poll -= elapsed;
            indexer.inner.tx.send(Message::Browser).unwrap();
            indexer.inner.tx.send(Message::Shutdown).unwrap();
            worker.run(rx);
            assert_eq!(indexer.status().files, files, "{elapsed:?}");
        }
    }

    /// 中を読めないフォルダのファイルは索引に残し、30 分たったら調べ直して変更を反映する。
    // [IDX-092]
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_is_rescanned_every_thirty_minutes() {
        use std::os::unix::fs::PermissionsExt;
        const MINUTE: Duration = Duration::from_secs(60);
        for (elapsed, files) in [(29 * MINUTE, 2), (30 * MINUTE, 3)] {
            let dir = tempfile::tempdir().unwrap();
            let folders = rebuild_folders(dir.path());
            let root = PathBuf::from(&folders[0].path);
            let locked = root.join("人事");
            std::fs::create_dir(&locked).unwrap();
            std::fs::write(locked.join("b.txt"), "経費").unwrap();
            let (indexer, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
            let allow = |mode| {
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o000);
            if std::fs::read_dir(&locked).is_ok() {
                allow(0o755);
                eprintln!("読み取りを禁じられない（管理者で動かしている）ため、確かめません");
                return;
            }
            worker.apply_changes(BTreeSet::from([root.clone()]));
            allow(0o755);
            assert!(worker.incomplete.contains_key(&root));
            assert_eq!(indexer.status().files, 2, "読めない間も索引に残す");
            std::fs::write(locked.join("c.txt"), "追加資料").unwrap();

            worker.last_poll -= elapsed;
            indexer.inner.tx.send(Message::Browser).unwrap();
            indexer.inner.tx.send(Message::Shutdown).unwrap();
            worker.run(rx);
            assert_eq!(indexer.status().files, files, "{elapsed:?}");
        }
    }

    /// クラウドにだけあるファイルは、中身を読まずに名前だけで探す。
    // [IDX-060]
    #[test]
    fn a_file_only_in_the_cloud_is_indexed_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "経費の資料").unwrap();
        let root = Root::open(dir.path()).unwrap();
        let mut file = root.walk(Limits::default()).files.remove(0);
        let read = |file: &FileEntry| read_content(&root, file, 1_024).unwrap();
        assert_eq!(read(&file).body, "経費の資料");
        file.online_only = true;
        assert_eq!(read(&file), Extracted::name_only());
    }

    // [IDX-053]
    #[cfg(unix)]
    #[test]
    fn folder_status_network_confirmation_on_add() {
        check_network_confirmation(|indexer, worker, rx, folders| {
            indexer.set_folders(folders.to_vec());
            process_command(worker, rx);
        });
    }

    // [IDX-053]
    #[cfg(unix)]
    #[test]
    fn folder_status_network_confirmation_on_rebuild() {
        check_network_confirmation(|indexer, worker, rx, _| {
            indexer.rebuild().unwrap();
            process_command(worker, rx);
        });
    }

    // [IDX-053]
    #[cfg(unix)]
    #[test]
    fn folder_status_network_confirmation_on_enable() {
        check_network_confirmation(|indexer, worker, rx, folders| {
            indexer.enable(folders[..2].to_vec());
            process_command(worker, rx);
        });
    }

    // [IDX-053]
    #[cfg(unix)]
    #[test]
    fn folder_status_network_confirmation_on_rescan() {
        check_network_confirmation(|_, worker, _, folders| {
            worker.apply_changes(
                folders[..2]
                    .iter()
                    .map(|f| PathBuf::from(&f.path))
                    .collect(),
            );
        });
    }

    // [IDX-095][IDX-053]
    #[cfg(unix)]
    #[test]
    fn folder_status_unconfirmed_network_disconnects() {
        use super::super::walk::test_hooks::hide_real;
        for add in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let folders = network_folders(dir.path());
            let root = Path::new(&folders[1].path);
            let (indexer, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
            hide_real(root, true);
            worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
            hide_real(root, false);
            assert!(indexer.status().folders[1].unconfirmed);
            std::fs::rename(root, root.with_extension("old")).unwrap();
            let events = folder_notifications(&mut worker);
            if add {
                indexer.set_folders(folders.to_vec());
                process_command(&mut worker, &rx);
            } else {
                worker.apply_changes(worker.polled.iter().cloned().collect());
            }
            let events: Vec<_> = events.try_iter().collect();
            assert_eq!(events.last().unwrap().state, IndexState::Ready);
            for status in events {
                let row = &status.folders[1];
                assert!(row.missing && !row.unconfirmed, "{row:?}");
            }
        }
    }

    // [IDX-095]
    #[cfg(unix)]
    #[test]
    fn folder_status_missing_network_checked_once_per_build() {
        let dir = tempfile::tempdir().unwrap();
        let folders = network_folders(dir.path());
        let root = PathBuf::from(&folders[1].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let old = root.with_extension("old");
        std::fs::rename(&root, &old).unwrap();
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert!(indexer.status().folders[1].missing);
        // 初回通知の直後に接続が戻っても、同じ走査で再接続しない。
        worker.on_status = Arc::new(move |_| {
            if old.exists() {
                std::fs::rename(&old, &root).unwrap();
            }
        });
        indexer.set_folders(folders.to_vec());
        process_command(&mut worker, &rx);
        assert!(indexer.status().folders[1].missing);
        worker.apply_changes(worker.polled.iter().cloned().collect());
        assert!(!indexer.status().folders[1].missing);
    }

    // [IDX-095][IDX-053]
    #[cfg(unix)]
    #[test]
    fn folder_status_return_without_confirmed_location() {
        use super::super::walk::test_hooks::hide_real;
        for (network, add) in [(true, true), (true, false), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let folders = if network {
                network_folders(dir.path())
            } else {
                rebuild_folders(dir.path())
            };
            let root = Path::new(&folders[1].path);
            std::fs::write(root.join("a.txt"), "移動前の資料").unwrap();
            let (indexer, mut worker, rx) =
                queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
            let old = root.with_extension("old");
            std::fs::rename(root, &old).unwrap();
            worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
            assert!(indexer.status().folders[1].missing);
            assert_eq!(indexer.search(&["移動前".into()], None, 8).0.len(), 1);
            std::fs::rename(old, root).unwrap();
            hide_real(root, true);
            if add {
                indexer.set_folders(folders.to_vec());
                process_command(&mut worker, &rx);
            } else if network {
                worker.apply_changes(worker.polled.iter().cloned().collect());
            } else {
                let file = Path::new(&folders[0].path).join("a.txt");
                std::fs::write(&file, "更新した資料").unwrap();
                worker.apply_changes(BTreeSet::from([file]));
            }
            hide_real(root, false);
            let status = indexer.status();
            assert!(
                status.folders[1].unconfirmed && !status.folders[1].missing,
                "{status:?}"
            );
            assert!(indexer.search(&["移動前".into()], None, 8).0.is_empty());
        }
    }

    // [IDX-096]
    #[test]
    fn folder_status_return_without_watcher_on_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let first = Path::new(&folders[0].path);
        let root = Path::new(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let old = root.with_extension("old");
        std::fs::rename(root, &old).unwrap();
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        assert!(indexer.status().folders[1].missing);
        worker.watcher = None;
        std::fs::write(old.join("b.txt"), "追加資料").unwrap();
        std::fs::rename(old, root).unwrap();
        let paths = [first.join("a.txt"), first.join("b.txt")];
        for file in &paths {
            std::fs::write(file, "更新した資料").unwrap();
        }
        let events = folder_notifications(&mut worker);
        worker.apply_changes(BTreeSet::from(paths));
        let first = events.try_recv().unwrap();
        assert!(!first.folders[1].missing);
        assert_eq!(first.folders[1].files, 0);
        assert_eq!(first.files, first.folders[0].files);
        assert_eq!(indexer.status().folders[1].files, 2);
        assert_eq!(indexer.search(&["追加資料".into()], None, 8).0.len(), 1);
    }

    // [IDX-096]
    #[test]
    fn folder_status_return_during_build_progress() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[1].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let old = root.with_extension("old");
        std::fs::rename(root, &old).unwrap();
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        assert!(indexer.status().folders[1].missing);
        std::fs::rename(old, root).unwrap();
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |status| {
            tx.send(status.clone()).unwrap();
            // 最初のフォルダの進捗が間引かれないようにする。
            if status.state == IndexState::Building && status.done == 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        indexer.set_folders(folders.to_vec());
        process_command(&mut worker, &rx);
        let progress = events.try_iter().find(|status| status.done == 1).unwrap();
        assert_eq!(progress.folders[1].files, 0);
        assert_eq!(progress.files, progress.folders[0].files);
        assert_eq!(indexer.status().folders[1].files, 1);
    }

    // [IDX-003][IDX-108]
    #[test]
    fn folder_status_unchanged_limit_on_reopen() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let root = Path::new(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        worker.limits.max_files = 1;
        std::fs::write(root.join("b.txt"), "追加資料").unwrap();
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        assert!(indexer.status().folders[1].truncated);
        worker.index = None;
        let lock = exclusive_lock(&worker.index_path);
        OPEN_WAITS.set(Some(0));
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        OPEN_WAITS.take();
        assert_eq!(indexer.status().folders[1].files, 0);
        drop(lock);

        let events = folder_notifications(&mut worker);
        let before = indexer.status();
        worker.reopen();
        worker.apply_changes(
            folders[..2]
                .iter()
                .map(|f| PathBuf::from(&f.path))
                .collect(),
        );
        let start = events.try_recv().unwrap();
        check_initial_counts(&before, &start, 0, 2);
        assert!(start.folders[1].truncated);
        assert_eq!(start.folders[1].files, 1);
        let first = events.try_recv().unwrap();
        assert_eq!((first.state, first.done), (IndexState::Building, 1));
        assert!(first.folders[1].truncated);
        assert_eq!(first.folders[1].files, 1);
    }

    // [IDX-096][IDX-108]
    #[test]
    fn folder_status_startup_reopen_with_returning_folder() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[1].path);
        drop(queued_indexer(&path, &folders));
        std::fs::rename(root, root.with_extension("old")).unwrap();
        let lock = exclusive_lock(&path);
        OPEN_WAITS.set(Some(0));
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        OPEN_WAITS.take();
        assert!(worker.reopen_pending && indexer.status().folders[1].missing);
        drop(lock);
        std::fs::create_dir(root).unwrap();

        let (tx, events) = channel();
        worker.on_status = Arc::new(move |status| {
            tx.send(status.clone()).unwrap();
            // 初回通知と最初の資料の進捗を別々に受け取る。
            if status.state == IndexState::Building && status.done == 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        indexer.enable(folders.to_vec());
        process_command(&mut worker, &rx);
        let events: Vec<_> = events.try_iter().collect();
        assert!(events.iter().any(|status| status.done == 1));
        for status in events {
            assert!(!status.folders[1].missing);
            assert_eq!(status.folders[1].files, 0, "{status:?}");
            assert_eq!(status.folders[2].files, 1, "{status:?}");
        }
    }

    // [IDX-095]
    #[test]
    fn folder_status_unconfirmed_then_missing() {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        test_hooks::hide_real(root, true);
        worker.check_roots();
        test_hooks::hide_real(root, false);
        assert!(indexer.status().folders[0].unconfirmed);
        std::fs::rename(root, root.with_extension("old")).unwrap();
        worker.check_roots();
        let status = indexer.status();
        assert!(status.folders[0].missing && !status.folders[0].unconfirmed);
    }

    // [IDX-039][IDX-055]
    #[test]
    fn folder_status_reselected_unconfirmed_notifications() {
        check_reselected_notifications(false);
    }

    // [IDX-039][IDX-055]
    #[test]
    fn folder_status_reselected_missing_notifications() {
        check_reselected_notifications(true);
    }

    fn check_reselected_notifications(missing: bool) {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        if cfg!(unix) {
            folders[1] =
                SearchFolder::register(Path::new(&format!("/{}", folders[1].path))).unwrap();
        }
        folders[1].no_content = true;
        let root = PathBuf::from(&folders[1].path);
        let other = Path::new(&folders[2].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        std::fs::rename(other, other.with_extension("old")).unwrap();
        if missing {
            std::fs::rename(&root, root.with_extension("old")).unwrap();
        } else {
            test_hooks::hide_real(&root, true);
        }
        worker.apply_changes(BTreeSet::from([root.clone(), other.to_path_buf()]));
        let before = indexer.status();
        assert!(before.folders[2].missing);
        if missing {
            assert!(before.folders[1].missing);
            let moved = root.with_extension("old");
            std::fs::write(moved.join("b.txt"), "追加資料").unwrap();
            std::fs::rename(moved, &root).unwrap();
        } else {
            assert!(before.folders[1].unconfirmed);
            test_hooks::hide_real(&root, false);
        }
        std::fs::write(Path::new(&folders[0].path).join("b.txt"), "改訂版").unwrap();
        let existing = folders[1].clone();
        folders[1] = existing
            .reselected(&SearchFolder::register(&root).unwrap())
            .unwrap();
        let initial = indexer.reselect_folder(&existing, folders.to_vec());
        assert_eq!(initial.folders[1].files, 0);
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| tx.send(s.clone()).unwrap());
        process_command(&mut worker, &rx);
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(events.first().unwrap().state, IndexState::Building);
        assert_eq!(events.last().unwrap().state, IndexState::Ready);
        for status in std::iter::once(&initial).chain(&events) {
            let row = &status.folders[1];
            assert!(
                !row.missing && !row.unconfirmed && row.no_content,
                "{row:?}"
            );
            assert!(status.folders[2].missing);
            assert_eq!(status.folders[2].files, before.folders[2].files);
        }
        assert_eq!(indexer.status().folders[0].files, 2);
        assert_eq!(
            indexer.status().folders[1].files,
            if missing { 2 } else { 1 }
        );
        if missing {
            assert_eq!(indexer.search(&["追加資料".into()], None, 8).0.len(), 1);
        }
    }

    // [IDX-095]
    #[test]
    fn folder_status_reselected_still_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        if cfg!(unix) {
            folders[0] =
                SearchFolder::register(Path::new(&format!("/{}", folders[0].path))).unwrap();
        }
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        std::fs::rename(&root, root.with_extension("old")).unwrap();
        worker.apply_changes(BTreeSet::from([root.clone()]));
        assert!(SearchFolder::register(&root).is_err());
        assert!(indexer.status().folders[0].missing);
        assert!(rx.try_recv().is_err());
    }

    // [IDX-003]
    #[test]
    fn folder_status_limit_until_scan_on_add() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        let root = Path::new(&folders[1].path);
        recreate_over_limit(&mut worker, root);
        std::fs::write(Path::new(&folders[0].path).join("a.txt"), "変更後の資料").unwrap();
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| {
            tx.send(s.clone()).unwrap();
            // 最初の資料の処理中にも進捗を通知する。
            if s.state == IndexState::Building && s.done == 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        indexer.set_folders(folders.to_vec());
        process_command(&mut worker, &rx);
        let events: Vec<_> = events.try_iter().collect();
        assert!(events.iter().any(|s| s.done == 1));
        for status in events {
            assert!(status.folders[1].truncated, "{status:?}");
        }
    }

    fn recreate_over_limit(worker: &mut Worker, root: &Path) {
        worker.limits.max_files = 1;
        std::fs::write(root.join("extra.txt"), "追加資料").unwrap();
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        assert!(worker.truncated.contains_key(root));
        replace_watched_folder(root);
        std::fs::write(root.join("extra.txt"), "追加資料").unwrap();
    }

    // [IDX-003]
    #[cfg(unix)]
    #[test]
    fn folder_status_limit_until_scan_on_file_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders[1] = SearchFolder::register(Path::new(&format!("/{}", folders[1].path))).unwrap();
        let root = Path::new(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        recreate_over_limit(&mut worker, root);
        let file = root.join("a.txt");
        assert!(worker.defer_file_writes(root, std::slice::from_ref(&file)));
        assert!(worker.retry_file(root, &file, worker.handled_generation));
        worker.emit(
            worker.handled_generation,
            IndexState::Ready,
            (0, 0),
            true,
            None,
        );
        assert!(worker.truncated.contains_key(root));
        assert!(indexer.status().folders[1].truncated);
    }

    // [IDX-003]
    #[test]
    fn folder_status_limit_until_scan_without_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        recreate_over_limit(&mut worker, root);
        worker.unwatch(root);
        worker.watcher = None;
        worker.polled.push(root.to_path_buf());
        worker.check_roots();
        worker.apply_changes(BTreeSet::from([PathBuf::from(&folders[0].path)]));
        assert!(indexer.status().folders[1].truncated);
    }

    // [IDX-003]
    #[test]
    fn folder_status_limit_on_reopen_after_recreation() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        folders.sort_by(|a, b| a.path.cmp(&b.path));
        let first = Path::new(&folders[0].path);
        let root = Path::new(&folders[1].path);
        assert!(first < root);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        recreate_over_limit(&mut worker, root);
        worker.index = None;
        let lock = exclusive_lock(&worker.index_path);
        OPEN_WAITS.set(Some(0));
        worker.apply_changes(BTreeSet::from([root.to_path_buf()]));
        OPEN_WAITS.take();
        assert!(worker.reopen_pending);
        assert_eq!(indexer.status().folders[1].files, 0);
        drop(lock);

        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| tx.send(s.clone()).unwrap());
        worker.last_emit -= Duration::from_millis(300);
        let before = indexer.status();
        worker.reopen();
        worker.apply_changes(BTreeSet::from([first.to_path_buf(), root.to_path_buf()]));
        let events: Vec<_> = events.try_iter().collect();
        check_initial_counts(&before, &events[0], 0, 1);
        assert_eq!((events[1].state, events[1].done), (IndexState::Building, 1));
        for event in &events[..2] {
            assert_eq!(event.folders[1].files, 0);
            assert!(!event.folders[1].truncated);
        }
        assert_eq!(events.last().unwrap().folders[1].files, 1);
        for status in events {
            let row = &status.folders[1];
            assert!(row.files == 0 || row.truncated, "{row:?}");
        }
        assert!(indexer.status().folders[1].truncated);
    }

    // [IDX-096]
    #[test]
    fn folder_status_return_on_add_keeps_old_count_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[1].path);
        std::fs::write(root.join("extra.txt"), "旧版").unwrap();
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        assert_eq!(indexer.status().folders[1].files, 2);
        std::fs::rename(root, root.with_extension("old")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[1].missing);
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join("b.txt"), "改訂版").unwrap();
        let (tx, events) = channel();
        worker.on_status = Arc::new(move |s| tx.send(s.clone()).unwrap());
        indexer.set_folders(folders.to_vec());
        process_command(&mut worker, &rx);
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(events.first().unwrap().folders[1].files, 0);
        assert_eq!(events.last().unwrap().folders[1].files, 1);
        assert!(events
            .iter()
            .all(|s| !s.folders[1].missing && s.folders[1].files != 2));
    }

    // [IDX-038]
    #[test]
    fn folder_status_same_folder_reselected() {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path());
        if cfg!(unix) {
            folders[1] =
                SearchFolder::register(Path::new(&format!("/{}", folders[1].path))).unwrap();
        }
        let root = PathBuf::from(&folders[1].path);
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        test_hooks::hide_real(&root, true);
        worker.apply_changes(BTreeSet::from([root.clone()]));
        test_hooks::hide_real(&root, false);
        assert!(indexer.status().folders[1].unconfirmed);
        let selected = SearchFolder::register(&root).unwrap();
        let same = folders[1].reselected(&selected).unwrap();
        assert_eq!(same, folders[1]);
        indexer.reselect_folder(&folders[0], folders[..2].to_vec());
        assert!(rx.try_recv().is_err());
        indexer.reselect_folder(&same, folders[..2].to_vec());
        process_command(&mut worker, &rx);
        assert_eq!(indexer.status().folders[1].files, 1);
        assert!(!indexer.status().folders[1].unconfirmed);
        indexer.reselect_folder(&same, folders[..2].to_vec());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn folder_status_removed_and_added_before_processing() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        let root = PathBuf::from(&folders[0].path);
        let other = PathBuf::from(&folders[1].path);
        worker.mark_missing(&root);
        worker.unplaced.insert(other.clone());
        worker
            .incomplete
            .insert(other.clone(), Root::open(&other).unwrap().id());
        indexer.set_folders(folders[1..].to_vec());
        indexer.set_folders(folders[2..].to_vec());
        indexer.set_folders(folders.to_vec());
        worker.on_status =
            Arc::new(|s| assert!(s.folders.iter().all(|row| !row.missing && !row.unconfirmed)));
        process_command(&mut worker, &rx);
        process_command(&mut worker, &rx);
        assert!(!worker.incomplete.contains_key(&other));
        process_command(&mut worker, &rx);
        assert_eq!(indexer.status().files, 3);

        indexer.set_folders(folders[1..].to_vec());
        indexer.disable();
        indexer.set_folders(folders[2..].to_vec());
        assert!(worker.shared.lock().unwrap().discarded_folders.is_empty());
        indexer.enable(folders.to_vec());
        for _ in 0..4 {
            process_command(&mut worker, &rx);
        }
        assert_eq!(indexer.status().files, 3);
    }

    #[test]
    fn folder_status_watcher_reset_checks_scan_identity() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let (_indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        let [limit, unreadable, unchanged] = folders.map(|folder| PathBuf::from(folder.path));
        worker
            .truncated
            .insert(limit.clone(), worker.watched[&limit]);
        for root in [&unreadable, &unchanged] {
            worker.incomplete.insert(root.clone(), worker.watched[root]);
        }
        replace_watched_folder(&limit);
        replace_watched_folder(&unreadable);
        worker.reset_watcher();
        assert!(worker.truncated.contains_key(&limit));
        assert!(worker.incomplete.contains_key(&unreadable));
        assert!(worker.incomplete.contains_key(&unchanged));
        worker.apply_changes(BTreeSet::from([limit.clone(), unreadable.clone()]));
        assert!(!worker.truncated.contains_key(&limit));
        assert!(!worker.incomplete.contains_key(&unreadable));
        assert!(worker.incomplete.contains_key(&unchanged));
    }

    // [IDX-038]
    #[cfg(windows)]
    #[test]
    fn folder_status_case_rename_reselected() {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Docs");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "資料").unwrap();
        let original = SearchFolder::register(&root).unwrap();
        let (indexer, mut worker, rx) = queued_indexer(
            &dir.path().join(INDEX_FILE_FOR_TEST),
            std::slice::from_ref(&original),
        );
        test_hooks::hide_real(&root, true);
        worker.check_roots();
        test_hooks::hide_real(&root, false);
        assert!(indexer.status().folders[0].unconfirmed);
        let renamed = dir.path().join("docs");
        std::fs::rename(&root, &renamed).unwrap();
        let selected = original
            .reselected(&SearchFolder::register(&renamed).unwrap())
            .unwrap();
        assert_ne!(selected, original);
        indexer.reselect_folder(&original, vec![selected.clone()]);
        process_command(&mut worker, &rx);
        assert_eq!(indexer.status().folders[0].files, 1);
        assert!(!indexer.status().folders[0].unconfirmed);

        std::fs::rename(&renamed, &root).unwrap();
        let confirmed = selected
            .reselected(&SearchFolder::register(&root).unwrap())
            .unwrap();
        indexer.reselect_folder(&selected, vec![confirmed.clone()]);
        assert!(rx.try_recv().is_err());
        assert_eq!(worker.folders(), [confirmed]);
    }

    fn check_reselection_during_scan(rebuild: bool, missing: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path())[..2].to_vec();
        let root = PathBuf::from(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        if missing {
            std::fs::rename(&root, root.with_extension("old")).unwrap();
            worker.check_roots();
            assert!(indexer.status().folders[1].missing);
        } else {
            worker.limits.max_files = 1;
            std::fs::write(root.join("extra.txt"), "追加資料").unwrap();
            worker.apply_changes(BTreeSet::from([root.clone()]));
            assert!(indexer.status().folders[1].truncated);
        }
        if rebuild {
            // 索引を空にし、最初のフォルダまで読み直した時点で選び直す。
            indexer.rebuild().unwrap();
            worker.handled_generation = 2;
            let (all, _) = worker.prepare(2, Command::Rebuild).unwrap();
            worker.unblock_reader();
            assert!(all);
            assert!(worker.scan_folder(Path::new(&folders[0].path), all, 2, &mut 0, &mut 0));
        }
        if missing {
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("b.txt"), "改訂版").unwrap();
        } else {
            replace_watched_folder(&root);
        }
        folders[1] = SearchFolder::register(&root).unwrap();
        check_reselection_notifications(&indexer, &mut worker, folders);
        assert_eq!(worker.watched[&root], Root::open(&root).unwrap().id());
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 1);
    }

    fn check_reselection_notifications(
        indexer: &Indexer,
        worker: &mut Worker,
        folders: Vec<SearchFolder>,
    ) {
        let initial = indexer.set_folders(folders.clone());
        let (tx, rx) = channel();
        worker.on_status = Arc::new(move |status| tx.send(status.clone()).unwrap());
        worker.handle_queued(worker.generation(), Command::SetFolders(folders));
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.first().unwrap().state, IndexState::Building);
        assert_eq!(events.first().unwrap().folders[1].files, 0);
        assert_eq!(events.last().unwrap().state, IndexState::Ready);
        assert_eq!(events.last().unwrap().folders[1].files, 1);
        assert_eq!(initial.folders[1].files, 0);
        for status in std::iter::once(&initial).chain(&events) {
            let row = &status.folders[1];
            assert!(
                !row.truncated && !row.missing && !row.unconfirmed,
                "{row:?}"
            );
        }
    }

    // [IDX-038][IDX-039][IDX-055]
    #[test]
    fn folder_status_after_reselecting_unconfirmed() {
        use super::super::walk::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let mut folders = rebuild_folders(dir.path())[..2].to_vec();
        let root = PathBuf::from(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders);
        test_hooks::hide_real(&root, true);
        worker.check_roots();
        let unchanged = indexer.enable(folders.clone());
        worker.handle_queued(2, Command::Enable(folders.clone()));
        test_hooks::hide_real(&root, false);
        assert!(unchanged.folders[1].unconfirmed);
        assert!(indexer.status().folders[1].unconfirmed);
        replace_watched_folder(&root);
        folders[1] = SearchFolder::register(&root).unwrap();
        check_reselection_notifications(&indexer, &mut worker, folders);
    }

    // [IDX-039][IDX-095]
    #[test]
    fn folder_status_after_reselected_folder_disappears_again() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..1]);
        std::fs::rename(root, root.with_extension("old")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[0].missing);
        std::fs::create_dir(root).unwrap();
        let selected = vec![SearchFolder::register(root).unwrap()];
        assert!(!indexer.set_folders(selected.clone()).folders[0].missing);
        let moved = root.with_extension("new");
        std::fs::rename(root, &moved).unwrap();
        worker.handle_queued(2, Command::SetFolders(selected));
        assert!(indexer.status().folders[0].missing);
        std::fs::write(moved.join("b.txt"), "改訂版").unwrap();
        std::fs::rename(moved, root).unwrap();
        worker.check_roots();
        assert!(!indexer.status().folders[0].missing);
        assert_eq!(worker.watched[root], Root::open(root).unwrap().id());
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 1);
    }

    // [IDX-003][IDX-095]
    #[test]
    fn folder_status_kept_for_unchanged_folders() {
        let dir = tempfile::tempdir().unwrap();
        let folders = rebuild_folders(dir.path());
        let first = Path::new(&folders[0].path);
        let second = Path::new(&folders[1].path);
        let (indexer, mut worker, _rx) =
            queued_indexer(&dir.path().join(INDEX_FILE_FOR_TEST), &folders[..2]);
        worker.limits.max_files = 1;
        std::fs::write(first.join("extra.txt"), "追加資料").unwrap();
        worker.apply_changes(BTreeSet::from([first.to_path_buf()]));
        std::fs::rename(second, second.with_extension("old")).unwrap();
        worker.check_roots();
        let check = |status: &IndexStatus| {
            assert!(status.folders[0].truncated);
            assert!(status.folders[1].missing);
        };
        check(&indexer.status());
        worker.on_status = Arc::new(check);
        check(&indexer.set_folders(folders.to_vec()));
        worker.handle_queued(2, Command::SetFolders(folders.to_vec()));
        check(&indexer.set_folders(folders[..2].to_vec()));
        check(&indexer.enable(folders[..2].to_vec()));
        worker.handle_queued(3, Command::SetFolders(folders[..2].to_vec()));
        worker.handle_queued(4, Command::Enable(folders[..2].to_vec()));
        check(&indexer.rebuild().unwrap());
        check(&indexer.set_folders(folders.to_vec()));
        worker.handle_queued(5, Command::Rebuild);
        worker.handle_queued(6, Command::SetFolders(folders.to_vec()));
    }

    // [IDX-097]
    #[test]
    fn recreated_folder_waits_for_retry_after_disk_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..1]);
        replace_watched_folder(root);
        let conn = fill_index_on_delete(&worker);
        worker.check_roots();
        assert!(worker.unverified.contains(root));
        check_recreated_folder(&indexer, &worker, root);
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());

        // 空き容量が戻っても、5 秒ごとの確認では登録せず、1 分ごとの再試行で登録する。
        conn.execute_batch("DROP TRIGGER fill_on_delete").unwrap();
        worker.check_roots();
        assert!(worker
            .index
            .as_ref()
            .unwrap()
            .binding(root)
            .unwrap()
            .is_none());
        assert_eq!(indexer.status().files, 0);
        worker.last_retry -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        assert_eq!(indexer.status().files, 1);
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 1);
    }

    // [IDX-097]
    #[test]
    fn recreated_folder_waits_for_index_to_reopen() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..1]);
        worker.index = None;
        let lock = exclusive_lock(&path);
        replace_watched_folder(root);
        OPEN_WAITS.set(Some(0));
        worker.check_roots();
        assert!(worker.reopen_pending);
        check_recreated_folder(&indexer, &worker, root);
        worker.check_roots();
        assert_eq!(OPEN_WAITS.take(), Some(1));
        drop(lock);
        std::fs::write(root.join("c.txt"), "追記").unwrap();
        worker.last_reopen -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        assert_eq!(indexer.status().files, 2);
        assert_eq!(indexer.search(&["追記".into()], None, 8).0.len(), 1);
    }

    // [IDX-097]
    #[test]
    fn recreated_folder_tracks_disappearance_return_and_removal_before_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = Path::new(&folders[0].path);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders[..1]);
        replace_watched_folder(root);
        let conn = fill_index_on_delete(&worker);
        worker.check_roots();
        check_recreated_folder(&indexer, &worker, root);

        std::fs::rename(root, dir.path().join("退避")).unwrap();
        worker.check_roots();
        assert!(indexer.status().folders[0].missing);
        assert_eq!(indexer.status().files, 0);
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join("c.txt"), "最新版").unwrap();
        worker.check_roots();
        check_recreated_folder(&indexer, &worker, root);

        conn.execute_batch("DROP TRIGGER fill_on_delete").unwrap();
        indexer.set_folders(Vec::new());
        worker.handle_queued(2, Command::SetFolders(Vec::new()));
        assert!(indexer.status().folders.is_empty());
        assert_eq!(indexer.status().files, 0);
        assert!(!worker.watched.contains_key(root));
        assert!(!worker.unverified.contains(root));
        assert_eq!(worker.index.as_ref().unwrap().stored_rows(root).unwrap(), 0);
    }

    fn pause_file_writes_on_disk_full(worker: &mut Worker, folder: &SearchFolder) {
        let file = Path::new(&folder.path).join("large.txt");
        std::fs::write(&file, "追加資料".repeat(20000)).unwrap();
        worker.index.as_ref().unwrap().limit_free_pages();
        worker.apply_changes(BTreeSet::from([file.clone()]));
        assert_eq!(
            worker.file_writes_paused_at,
            Some((PathBuf::from(&folder.path), file, ErrorKind::DiskFull))
        );
    }

    // [IDX-010]
    #[test]
    fn disk_full_file_allows_immediate_folder_removal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let removed = Path::new(&folders[1].path);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders[..2]);
        assert_eq!(
            worker.index.as_ref().unwrap().stored_rows(removed).unwrap(),
            1
        );
        pause_file_writes_on_disk_full(&mut worker, &folders[0]);
        indexer.set_folders(folders[..1].to_vec());
        worker.handle_queued(2, Command::SetFolders(folders[..1].to_vec()));
        assert_eq!(
            worker.index.as_ref().unwrap().stored_rows(removed).unwrap(),
            0
        );
        assert!(worker.file_writes_paused_at.is_some());
    }

    // [IDX-010][IDX-056]
    #[test]
    fn disk_full_file_allows_folder_removal_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let removed = Path::new(&folders[1].path);
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders[..2]);
        let conn = fill_index_on_delete(&worker);
        indexer.set_folders(folders[..1].to_vec());
        worker.handle_queued(2, Command::SetFolders(folders[..1].to_vec()));
        assert!(matches!(rx.try_recv(), Ok(Message::Command(2, _))));
        assert!(worker.unverified.contains(removed));
        assert_eq!(
            worker.index.as_ref().unwrap().stored_rows(removed).unwrap(),
            1
        );

        // フォルダの削除に必要な空きはあるが、別の資料は書き込めない。
        conn.execute_batch("DROP TRIGGER fill_on_delete").unwrap();
        pause_file_writes_on_disk_full(&mut worker, &folders[0]);
        worker.last_retry -= PURGE_RETRY;
        run_retry(&indexer, worker, rx);
        assert_eq!(
            SearchIndex::open_existing(&path)
                .unwrap()
                .stored_rows(removed)
                .unwrap(),
            0
        );
        assert!(!indexer.inner.shared.lock().unwrap().file_retry.is_empty());
    }

    #[test]
    fn file_error_keeps_note_writes_and_folder_registration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders[..1]);
        indexer.set_note_source(MemoryNotes::with(vec![note_doc("a", "精算")]));
        worker.reset_notes(indexer.set_notes(true));
        let file = Path::new(&folders[0].path).join("b.txt");
        std::fs::write(&file, "追加資料").unwrap();
        worker.index.as_ref().unwrap().set_query_only(true);
        worker.apply_changes(BTreeSet::from([file]));
        worker.index.as_ref().unwrap().set_query_only(false);
        worker.load_next_note();
        indexer.set_folders(folders.to_vec());
        worker.handle_queued(2, Command::SetFolders(folders.to_vec()));
        assert_eq!(indexer.search(&["精算".into()], None, 8).1.len(), 1);
        assert!(worker
            .index
            .as_ref()
            .unwrap()
            .binding(Path::new(&folders[1].path))
            .unwrap()
            .is_some());
        assert!(worker.file_writes_paused_at.is_some());
        assert!(worker.deferred_folders.is_empty());
    }

    // [IDX-057]
    #[test]
    fn folder_lock_resumes_after_removal() {
        check_immediate_reset(true, false);
    }

    // [IDX-057]
    #[test]
    fn folder_lock_resumes_after_replacement_at_startup() {
        check_immediate_reset(false, true);
    }

    // [IDX-057]
    #[test]
    fn folder_lock_resumes_after_replacement_on_change() {
        check_immediate_reset(false, false);
    }

    fn check_immediate_reset(remove: bool, startup: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let root = PathBuf::from(&folders[0].path);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &folders);
        let lock = rusqlite::Connection::open(&path).unwrap();
        if !remove {
            lock.execute(
                "UPDATE bindings SET root = 'old' WHERE folder = ?1",
                [root.to_string_lossy()],
            )
            .unwrap();
            revise_files(&folders[..1]);
        }
        if startup {
            worker.index = None;
            worker.open_index().unwrap();
        }
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let waits = worker.index.as_mut().unwrap().unlock_during_clear(lock);
        if remove {
            indexer.set_folders(folders[1..].to_vec());
            worker.handle_queued(2, Command::SetFolders(folders[1..].to_vec()));
        } else if startup {
            worker.handle(1, Command::Enable(folders.to_vec()));
        } else {
            worker.apply_changes(BTreeSet::from([root]));
        }
        assert_eq!(waits.try_iter().count(), 3);
        assert!(!is_search_suspended(&path));
        assert!(!erase_marker(&path).exists());
        if std::mem::take(&mut worker.rescan) {
            worker.apply_changes(
                worker
                    .folders()
                    .iter()
                    .map(|f| PathBuf::from(&f.path))
                    .collect(),
            );
        }
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 2);
        assert_eq!(
            indexer.search(&["改訂版".into()], None, 8).0.len(),
            usize::from(!remove)
        );
    }

    fn exclusive_lock(path: &Path) -> rusqlite::Connection {
        let lock = rusqlite::Connection::open(path).unwrap();
        lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .unwrap();
        lock
    }

    fn locked_start(path: &Path, folders: &[SearchFolder]) -> (Indexer, Worker) {
        use crate::search::store::test_hooks::OPEN_WAITS;
        drop(queued_indexer(path, folders));
        let _lock = exclusive_lock(path);
        OPEN_WAITS.set(Some(0));
        let (indexer, worker, _rx) = queued_indexer(path, folders);
        assert_eq!(OPEN_WAITS.take(), Some(1));
        assert!(worker.reopen_pending);
        (indexer, worker)
    }

    // [IDX-108]
    #[test]
    fn folder_lock_reopens_on_addition() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker) = locked_start(&path, &folders[..1]);
        indexer.set_folders(folders.to_vec());
        worker.handle_queued(2, Command::SetFolders(folders.to_vec()));
        assert_eq!(indexer.status().files, 3);
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 3);
    }

    // [IDX-108]
    #[test]
    fn folder_lock_reopens_on_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker) = locked_start(&path, &folders);
        let file = Path::new(&folders[0].path).join("a.txt");
        std::fs::remove_file(&file).unwrap();
        worker.apply_changes(BTreeSet::from([file]));
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 2);
        assert_eq!(indexer.status().files, 2);
    }

    // [IDX-108]
    #[test]
    fn folder_lock_reopens_on_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker) = locked_start(&path, &folders);
        let root = PathBuf::from(&folders[0].path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE bindings SET root = 'old' WHERE folder = ?1",
                [root.to_string_lossy()],
            )
            .unwrap();
        revise_files(&folders[..1]);
        worker.apply_changes(BTreeSet::from([root]));
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 1);
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 2);
        assert_eq!(indexer.status().files, 3);
    }

    // [IDX-108][IDX-125]
    #[test]
    fn note_lock_opens_once_for_five_saves() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        indexer.set_note_source(MemoryNotes::with(
            (0..5).map(|n| note_doc(&n.to_string(), "精算")).collect(),
        ));
        worker.reset_notes(indexer.set_notes(true));
        worker.index = None;
        let lock = exclusive_lock(&path);
        OPEN_WAITS.set(Some(0));
        for n in 0..5 {
            worker.load_note(&n.to_string(), None);
        }
        assert_eq!(OPEN_WAITS.take(), Some(1));
        drop(lock);
        worker.retry_notes();
        assert_eq!(indexer.search(&["精算".into()], None, 8).1.len(), 5);
    }

    #[test]
    fn folder_lock_cancels_reopen_on_disable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker) = locked_start(&path, &folders);
        indexer.disable();
        worker.handle_queued(2, Command::Disable);
        assert!(!worker.reopen_pending);
        indexer.enable(folders.to_vec());
        worker.handle_queued(3, Command::Enable(folders.to_vec()));
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 3);
    }

    // [IDX-108][IDX-125]
    #[test]
    fn note_lock_retries_open_once_per_interval() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, rx) = queued_indexer(&path, &[]);
        worker.index = None;
        let _lock = exclusive_lock(&path);
        worker.last_reopen -= worker.intervals.purge_retry;
        OPEN_WAITS.set(Some(0));
        // ノートの再試行で開けなかった直後は、同じ回の定期処理で開き直さない。
        worker.pending_removals.insert("a".into());
        worker.last_note_retry -= worker.intervals.purge_retry;
        indexer.inner.tx.send(Message::Rescan).unwrap();
        indexer.inner.tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert_eq!(OPEN_WAITS.take(), Some(1));
    }

    // [IDX-125]
    #[test]
    fn missing_index_restores_all_notes() {
        check_missing_index(true);
    }

    // [IDX-017]
    #[test]
    fn missing_index_keeps_notes_off() {
        check_missing_index(false);
    }

    fn check_missing_index(enabled: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        std::fs::create_dir(&path).unwrap();
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        indexer.set_note_source(MemoryNotes::with(vec![
            note_doc("a", "精算"),
            note_doc("b", "精算"),
        ]));
        worker.reset_notes(indexer.set_notes(enabled));
        assert!(worker.notes_clear_pending);
        std::fs::remove_dir(&path).unwrap();
        worker.retry_notes();
        worker.load_next_note();
        worker.load_next_note();
        worker.reopen();
        assert_eq!(
            indexer.search(&["精算".into()], None, 8).1.len(),
            if enabled { 2 } else { 0 }
        );
        assert!(!worker.notes_clear_pending);
    }

    // [IDX-108]
    #[test]
    fn folder_lock_opens_once_per_command_and_change_batch() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        worker.index = None;
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .unwrap();
        OPEN_WAITS.set(Some(0));
        indexer.set_folders(folders.to_vec());
        worker.handle_queued(2, Command::SetFolders(folders.to_vec()));
        worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
        assert_eq!(
            OPEN_WAITS.take(),
            Some(2),
            "フォルダ数にかかわらず命令と変更通知で各 1 回待つ"
        );
        drop(lock);
        worker.reopen();
        assert!(worker.rescan);
        worker.apply_changes(folders.iter().map(|f| PathBuf::from(&f.path)).collect());
        assert_eq!(indexer.search(&["初回版".into()], None, 8).0.len(), 3);
    }

    // [IDX-108][IDX-125]
    #[test]
    fn note_lock_opens_once_for_pending_deletions() {
        use crate::search::store::test_hooks::OPEN_WAITS;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (_indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        worker.index = None;
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .unwrap();
        worker
            .pending_removals
            .extend((0..8).map(|n| n.to_string()));
        OPEN_WAITS.set(Some(0));
        worker.retry_notes();
        assert_eq!(OPEN_WAITS.take(), Some(1));
        assert_eq!(worker.pending_removals.len(), 8);
        drop(lock);
        worker.retry_notes();
        assert!(worker.pending_removals.is_empty());
    }

    // [IDX-125]
    #[test]
    fn note_lock_waits_once_per_retry() {
        for rebuild in [true, false] {
            for count in [5, 1] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(INDEX_FILE_FOR_TEST);
                let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
                let notes = (0..count)
                    .map(|n| note_doc(&n.to_string(), "精算"))
                    .collect();
                indexer.set_note_source(MemoryNotes::with(notes));
                if rebuild {
                    indexer.rebuild().unwrap();
                    worker.handle_queued(2, Command::Rebuild);
                }
                worker.reset_notes(indexer.set_notes(true));
                assert_eq!(indexer.status().state, IndexState::Ready);
                assert!(worker.shared.lock().unwrap().rebuild_generation.is_none());
                // 入れ直しの列が空になり、追加と削除が再試行を待っている。
                worker.note_retry.extend(worker.note_queue.drain(..));
                assert_eq!(worker.note_retry.len(), count);
                for n in 0..count {
                    let id = format!("old{n}");
                    worker
                        .index
                        .as_ref()
                        .unwrap()
                        .upsert_note(&note_doc(&id, "旧版"))
                        .unwrap();
                    indexer.note_removed(&id);
                    worker.pending_removals.insert(id);
                }
                let waits = worker.index.as_mut().unwrap().count_lock_waits();
                let lock = rusqlite::Connection::open(&path).unwrap();
                lock.execute_batch("BEGIN IMMEDIATE").unwrap();
                worker.retry_notes();
                assert_eq!(
                    waits.try_iter().count(),
                    1,
                    "作り直し={rebuild}, 件数={count}"
                );
                assert_eq!(worker.note_retry.len(), count);
                assert_eq!(worker.pending_removals.len(), count);
                assert!(indexer.search(&["旧版".into()], None, 16).1.is_empty());
                drop(lock);
                worker.retry_notes();
                assert!(!worker.notes_need_retry());
                assert_eq!(indexer.search(&["精算".into()], None, 16).1.len(), count);
                assert_eq!(worker.index.as_ref().unwrap().count_notes().unwrap(), count);
            }
        }
    }

    // [IDX-125]
    #[test]
    fn note_lock_defers_saves_and_deletions_until_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        let source = MemoryNotes::with((0..8).map(|n| note_doc(&n.to_string(), "旧版")).collect());
        indexer.set_note_source(source.clone());
        worker.reset_notes(indexer.set_notes(true));
        for _ in 0..8 {
            worker.load_next_note();
        }
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        for n in 0..4 {
            indexer.note_removed(&n.to_string());
            worker.remove_note(n.to_string());
        }
        assert_eq!(waits.try_iter().count(), 1);
        worker.retry_notes();
        assert_eq!(waits.try_iter().count(), 1);
        assert_eq!(worker.pending_removals.len(), 4);
        for n in 4..8 {
            source.notes.lock().unwrap()[n].memo = "新版".into();
            worker.load_note(&n.to_string(), None);
        }
        assert_eq!(waits.try_iter().count(), 0);
        assert!(indexer.search(&["旧版".into()], None, 8).1.is_empty());
        drop(lock);
        indexer.set_recording_note(Some("7"));
        worker.retry_notes();
        assert_eq!(indexer.search(&["新版".into()], None, 8).1.len(), 3);
        assert_eq!(worker.index.as_ref().unwrap().count_notes().unwrap(), 4);
        indexer.set_recording_note(None);
        worker.load_note("7", None);
        assert_eq!(indexer.search(&["新版".into()], None, 8).1.len(), 4);
        assert!(indexer.search(&["旧版".into()], None, 8).1.is_empty());
    }

    // [IDX-125]
    #[test]
    fn note_lock_handles_commands_after_one_wait() {
        for disable in [false, true] {
            for count in [1, 8] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(INDEX_FILE_FOR_TEST);
                let folders = rebuild_folders(dir.path());
                let (indexer, mut worker, rx) = queued_indexer(&path, &[]);
                let source = MemoryNotes::with(
                    (0..count)
                        .map(|n| note_doc(&n.to_string(), "精算"))
                        .collect(),
                );
                indexer.set_note_source(source.clone());
                worker.reset_notes(indexer.set_notes(true));
                worker.note_retry.extend(worker.note_queue.drain(..));
                worker.last_note_retry -= worker.intervals.purge_retry;
                let lock = rusqlite::Connection::open(&path).unwrap();
                lock.execute_batch("BEGIN IMMEDIATE").unwrap();
                let request = indexer.clone();
                let waits = worker.index.as_mut().unwrap().on_lock_wait(move || {
                    if disable {
                        request.disable();
                    } else {
                        request.set_folders(folders.to_vec());
                    }
                    request.inner.tx.send(Message::Shutdown).unwrap();
                    drop(lock);
                });
                // 最初の設定通知を受け取った直後の再試行で命令が届く。
                worker.run(rx);
                assert_eq!(waits.try_iter().count(), 1);
                assert_eq!(source.reads.load(std::sync::atomic::Ordering::Relaxed), 1);
                if disable {
                    assert_eq!(indexer.status().state, IndexState::Off);
                } else {
                    assert_eq!(indexer.status().files, 3);
                }
            }
        }
    }

    // [IDX-126]
    #[test]
    fn note_lock_keeps_retrying_after_local_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let (indexer, mut worker, _rx) = queued_indexer(&path, &[]);
        indexer.set_note_source(MemoryNotes::with(vec![
            note_doc("a", "精算"),
            note_doc("b", "精算"),
        ]));
        worker.reset_notes(indexer.set_notes(true));
        worker.note_retry.extend(worker.note_queue.drain(..));
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_note BEFORE INSERT ON notes
            WHEN NEW.note_id = 'a' BEGIN SELECT RAISE(ABORT, '登録不可'); END;",
        )
        .unwrap();
        worker.retry_notes();
        assert_eq!(worker.index.as_ref().unwrap().note_ids().unwrap(), ["b"]);
        assert!(!worker.note_queue_paused);
        conn.execute_batch("DROP TRIGGER reject_note").unwrap();
        worker.retry_notes();
        assert_eq!(indexer.search(&["精算".into()], None, 8).1.len(), 2);
    }

    // [IDX-111]
    #[test]
    fn rebuild_lock_excludes_previous_folder_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        revise_files(&folders);
        // 同じ場所に作り直したフォルダを再現し、前の実体の資料を残す。
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("UPDATE bindings SET root = 'old'; BEGIN IMMEDIATE")
            .unwrap();
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        // Linux でも Windows と同じく、別の接続が使用中の索引を削除できない状態にする。
        #[cfg(unix)]
        crate::search::store::test_hooks::DENY_REMOVAL_ONCE.set(true);
        worker.build(1, false, worker.changes);
        assert_eq!(
            waits.try_iter().count(),
            3,
            "登録、登録の解除、索引の消去で各 1 回待つ"
        );
        assert_eq!(indexer.status().files, 0);
        assert!(erase_marker(&path).exists());
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        lock.execute_batch("ROLLBACK").unwrap();
        worker.intervals = file_retry_intervals();
        let thread = std::thread::spawn(move || worker.run(rx));
        wait_for(
            &indexer,
            "前の実体の資料を入れ替える",
            |status| status.files == 3,
        );
        assert!(!erase_marker(&path).exists());
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 3);
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        indexer.shutdown();
        thread.join().unwrap();
    }

    // [IDX-111]
    #[test]
    fn rebuild_lock_defers_writes_to_registered_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        let first = Path::new(&folders[0].path);
        worker.index.as_ref().unwrap().remove_folder(first).unwrap();
        for folder in &folders {
            std::fs::write(Path::new(&folder.path).join("a.txt"), "資料の改訂版").unwrap();
        }
        indexer.inner.shared.lock().unwrap().rebuild_generation = Some(1);
        let waits = worker.index.as_mut().unwrap().count_lock_waits();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        worker.build(1, false, worker.changes);
        assert_eq!(waits.try_iter().count(), 1);
        assert_eq!(indexer.status().files, 0);
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        lock.execute_batch("ROLLBACK").unwrap();

        worker.intervals = file_retry_intervals();
        let thread = std::thread::spawn(move || worker.run(rx));
        wait_for(&indexer, "登録済みのフォルダの更新", |status| {
            status.files == 3
        });
        assert_eq!(indexer.search(&["改訂版".into()], None, 8).0.len(), 3);
        indexer.shutdown();
        thread.join().unwrap();
    }

    // [IDX-011][IDX-104]
    #[test]
    fn rebuild_search_at_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        revise_files(&folders);
        let search = indexer.clone();
        let (tx, ready) = channel();
        worker.on_status = Arc::new(move |status| {
            if status.state == IndexState::Ready {
                tx.send(search.search(&["改訂版".into()], None, 8).0.len())
                    .unwrap();
            }
        });
        indexer.rebuild().unwrap();
        indexer.inner.tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert_eq!(ready.try_recv().unwrap(), folders.len());
    }

    // [IDX-104]
    #[test]
    fn rebuild_search_releases_only_the_accepted_blocks() {
        for disable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let (indexer, worker, rx) = queued_indexer(&path, &[]);
            // 別の消去処理が止めた接続は、後続の命令で解除しない。
            worker.block_reader();
            indexer.rebuild().unwrap();
            if disable {
                indexer.disable();
            } else {
                indexer.rebuild().unwrap();
            }
            assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 3);
            indexer.inner.tx.send(Message::Shutdown).unwrap();
            worker.run(rx);
            assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 1);
            assert!(!erase_marker(&path).exists());
            assert!(!is_search_suspended(&path));
        }
    }

    // [IDX-104][IDX-058]
    #[test]
    fn rebuild_search_stays_suspended_if_clear_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        std::fs::create_dir_all(path.join("中")).unwrap();
        let (indexer, mut worker, rx) = queued_indexer(&path, &[]);
        indexer.rebuild().unwrap();
        let Message::Command(generation, command) = rx.try_recv().unwrap() else {
            unreachable!()
        };
        worker.handle_queued(generation, command);
        assert!(indexer
            .inner
            .shared
            .lock()
            .unwrap()
            .rebuild_generation
            .is_none());
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
        assert!(erase_marker(&path).exists());
        assert!(worker.suspended && is_search_suspended(&path));
    }

    // [IDX-104]
    #[test]
    fn rebuild_search_stops_again_until_the_next_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        let held = SearchIndex::open_existing(&path).unwrap();
        let hits = || held.search(&["初回版".into()], 8).unwrap().len();
        assert_eq!(hits(), 3);
        indexer.rebuild().unwrap();
        assert_eq!(hits(), 0);
        let Message::Command(generation, command) = rx.try_recv().unwrap() else {
            unreachable!()
        };
        worker.handled_generation = generation;
        assert!(worker.prepare(generation, command).is_some());
        worker.unblock_reader();
        let root = Path::new(&folders[0].path);
        assert!(worker.scan_folder(root, true, generation, &mut 0, &mut 0));
        assert_eq!(hits(), 1);

        worker.suspend();
        assert_eq!(hits(), 0);
        worker.invalidate_all();
        assert!(!is_search_suspended(&path));
        assert!(worker.scan_folder(root, true, generation, &mut 0, &mut 0));
        assert_eq!(hits(), 1);
        indexer.rebuild().unwrap();
        assert_eq!(hits(), 0);
        worker.invalidate_all();
        assert!(
            is_search_suspended(&path),
            "先の消去では次の作り直しの停止を解除しない"
        );
        indexer.inner.tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert_eq!(hits(), 3);
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
        assert!(!erase_marker(&path).exists());
    }

    // [IDX-107]
    #[test]
    fn rebuild_exit_before_start_rereads_all_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let folders = &folders[..2];
        let (indexer, worker, rx) = queued_indexer(&path, folders);
        revise_files(folders);
        assert_eq!(indexer.rebuild().unwrap().state, IndexState::Building);
        assert!(erase_marker(&path).exists());
        assert!(indexer.search(&["初回版".into()], None, 8).0.is_empty());
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 1);
        indexer.shutdown();
        worker.run(rx);
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
        drop(indexer);
        assert!(erase_marker(&path).exists());
        restart_and_check(&path, folders, 2);
    }

    // [IDX-107]
    #[test]
    fn rebuild_exit_after_folder_change_or_second_request() {
        for count in [1, 3, 2] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let folders = rebuild_folders(dir.path());
            let (indexer, worker, rx) = queued_indexer(&path, &folders[..2]);
            revise_files(&folders);
            indexer.rebuild().unwrap();
            let current = &folders[..count];
            let status = if count == 2 {
                indexer.rebuild().unwrap()
            } else {
                indexer.set_folders(current.to_vec())
            };
            assert_eq!(status.state, IndexState::Building);
            indexer.shutdown();
            worker.run(rx);
            assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
            drop(indexer);
            assert!(erase_marker(&path).exists());
            restart_and_check(&path, current, count);
        }
    }

    // [IDX-107]
    #[test]
    fn rebuild_exit_after_disable_uses_saved_setting() {
        for stopped_early in [false, true] {
            for enabled in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(INDEX_FILE_FOR_TEST);
                let folders = rebuild_folders(dir.path());
                let (indexer, worker, rx) = queued_indexer(&path, &folders);
                revise_files(&folders);
                indexer.rebuild().unwrap();
                assert_eq!(indexer.disable().state, IndexState::Erasing);
                assert!(indexer.rebuild().is_none());
                if enabled {
                    assert_eq!(indexer.enable(folders.to_vec()).state, IndexState::Building);
                }
                indexer.shutdown();
                if stopped_early {
                    drop(worker);
                    assert!(erase_marker(&path).exists());
                } else {
                    worker.run(rx);
                    assert!(!erase_marker(&path).exists());
                    if enabled {
                        // 取り消されたオンの処理でも、フォルダの照合で空の索引を開く。
                        assert!(SearchIndex::open_existing(&path)
                            .unwrap()
                            .folders()
                            .unwrap()
                            .is_empty());
                    } else {
                        assert!(!path.exists());
                    }
                    assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
                }
                drop(indexer);
                if enabled {
                    restart_and_check(&path, &folders, folders.len());
                } else {
                    let indexer = Indexer::spawn(path.clone(), |_| {});
                    indexer.set_folders(folders.to_vec());
                    indexer.disable();
                    wait_for(&indexer, "オフで起動後の消去", |s| {
                        s.state == IndexState::Off
                    });
                    assert!(indexer.shutdown_and_wait(INDEX_WAIT));
                    assert!(
                        !path.exists()
                            && !erase_marker(&path).exists()
                            && !is_search_suspended(&path)
                    );
                }
            }
        }
    }

    // [IDX-107]
    #[test]
    fn rebuild_exit_during_scan_outlasts_shutdown_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        let (paused, checkpoint) = channel();
        let (resume, wait) = channel();
        let wait = Mutex::new(wait);
        worker.on_status = Arc::new(move |status| {
            if status.state == IndexState::Building {
                if status.done == 0 {
                    // 1 件目の進捗が通知の間引きにかからないようにする。
                    std::thread::sleep(Duration::from_millis(300));
                } else if status.done == 1 && paused.send(()).is_ok() {
                    let _ = wait.lock().unwrap().recv();
                }
            }
        });
        indexer.rebuild().unwrap();
        *indexer.inner.thread.lock().unwrap() = Some(std::thread::spawn(move || worker.run(rx)));
        checkpoint.recv_timeout(INDEX_WAIT).unwrap();
        assert_eq!(indexer.status().files, 1);
        revise_files(&folders);
        assert!(!indexer.shutdown_and_wait(Duration::from_secs(2)));
        assert!(erase_marker(&path).exists());
        assert_eq!(indexer.status().state, IndexState::Building);
        resume.send(()).unwrap();
        assert!(indexer.shutdown_and_wait(INDEX_WAIT));
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
        drop(indexer);
        assert!(erase_marker(&path).exists());
        restart_and_check(&path, &folders, folders.len());
    }

    // [IDX-093]
    #[test]
    fn rebuild_exit_after_completion_or_normal_start_skips_unchanged_files() {
        for (rebuild, invalidate) in [(false, false), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let folders = rebuild_folders(dir.path());
            revise_files(&folders);
            let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
            if rebuild {
                indexer.rebuild().unwrap();
            }
            if invalidate {
                // 先に始まっていた消去が成功しても、作り直しの記録は残す。
                worker.invalidate_all();
                assert!(!worker.suspended && erase_marker(&path).exists());
                worker.intervals.purge_retry = Duration::ZERO;
                indexer.set_folders(folders.to_vec());
            }
            indexer.inner.tx.send(Message::Shutdown).unwrap();
            CONTENT_READS.set(Some(Vec::new()));
            worker.run(rx);
            assert_eq!(
                CONTENT_READS.take().unwrap().len(),
                if rebuild { folders.len() } else { 0 }
            );
            assert_eq!(indexer.status().state, IndexState::Ready);
            assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
            assert!(!erase_marker(&path).exists() && !is_search_suspended(&path));
            assert_eq!(
                indexer.search(&["改訂版".into()], None, 8).0.len(),
                folders.len()
            );
            drop(indexer);
            restart_and_check(&path, &folders, 0);
        }
    }

    // [IDX-107]
    #[test]
    fn rebuild_exit_due_retry_waits_for_queued_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, mut worker, rx) = queued_indexer(&path, &folders);
        revise_files(&folders);
        worker.suspend();
        worker.intervals.purge_retry = Duration::ZERO;
        indexer.rebuild().unwrap();
        indexer.shutdown();
        worker.run(rx);
        assert!(erase_marker(&path).exists());
        // 作り直しを待っている間は、消し直しの時刻になっても先に索引を空にしない。
        assert_eq!(
            SearchIndex::open_existing(&path)
                .unwrap()
                .folders()
                .unwrap()
                .len(),
            folders.len()
        );
        drop(indexer);
        restart_and_check(&path, &folders, folders.len());
    }

    // [IDX-107]
    #[test]
    fn rebuild_exit_older_disable_keeps_new_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, worker, rx) = queued_indexer(&path, &folders);
        revise_files(&folders);
        indexer.disable();
        indexer.enable(folders.to_vec());
        indexer.rebuild().unwrap();
        indexer.shutdown();
        worker.run(rx);
        assert!(erase_marker(&path).exists());
        assert_eq!(indexer.inner.reader.lock().unwrap().blocks, 0);
        drop(indexer);
        restart_and_check(&path, &folders, folders.len());
    }

    // [IDX-011]
    #[test]
    fn rebuild_exit_marker_write_failure_still_rebuilds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let folders = rebuild_folders(dir.path());
        let (indexer, worker, rx) = queued_indexer(&path, &folders);
        revise_files(&folders);
        std::fs::create_dir(erase_marker(&path)).unwrap();
        assert_eq!(indexer.rebuild().unwrap().state, IndexState::Building);
        std::fs::remove_dir(erase_marker(&path)).unwrap();
        assert!(is_search_suspended(&path));
        indexer.inner.tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert_eq!(indexer.status().state, IndexState::Ready);
        assert!(!is_search_suspended(&path));
        assert_eq!(
            indexer.search(&["改訂版".into()], None, 8).0.len(),
            folders.len()
        );
    }

    // [IDX-011][IDX-106]
    #[test]
    fn queued_rebuild_rereads_remaining_files_after_folder_changes() {
        for counts in [&[2, 3][..], &[3, 2], &[2, 3, 2]] {
            let dir = tempfile::tempdir().unwrap();
            let folders = ["資料", "配布物", "議事録"].map(|name| {
                let root = dir.path().join(name);
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("a.txt"), "予算はＡ案").unwrap();
                SearchFolder::register(&root).unwrap()
            });
            let path = dir.path().join(INDEX_FILE_FOR_TEST);
            let state = shared(true, 1);
            let initial = folders[..counts[0]].to_vec();
            state.lock().unwrap().folders = initial.clone();
            let mut worker = worker(path.clone(), state.clone(), Arc::default());
            worker.handle(1, Command::Enable(initial.clone()));
            for folder in &initial {
                replace_text(&Path::new(&folder.path).join("a.txt"), "予算はＢ案");
            }

            let (tx, rx) = channel();
            worker.block_reader();
            tx.send(Message::Command(2, Command::Rebuild)).unwrap();
            for (generation, &count) in (3..).zip(&counts[1..]) {
                let current = folders[..count].to_vec();
                set(&state, true, generation);
                state.lock().unwrap().folders = current.clone();
                tx.send(Message::Command(generation, Command::SetFolders(current)))
                    .unwrap();
            }
            tx.send(Message::Shutdown).unwrap();
            let reader = worker.reader.clone();
            let events = Arc::new(Mutex::new(Vec::new()));
            let seen = events.clone();
            worker.on_status =
                Arc::new(move |status| seen.lock().unwrap().push((status.state, status.files)));
            worker.run(rx);

            let remaining = *counts.last().unwrap();
            let events = events.lock().unwrap();
            assert_eq!(
                events.first(),
                Some(&(IndexState::Building, 0)),
                "読み直す前に索引を空にする"
            );
            assert_eq!(events.last(), Some(&(IndexState::Ready, remaining)));
            assert_eq!(reader.lock().unwrap().blocks, 0);
            let index = SearchIndex::open_existing(&path).unwrap();
            assert_eq!(
                index.search(&["b案".into()], 8).unwrap().len(),
                remaining.min(counts[0])
            );
            assert_eq!(
                index.search(&["a案".into()], 8).unwrap().len(),
                remaining.saturating_sub(counts[0])
            );
        }
    }

    // [IDX-093]
    #[test]
    fn queued_rebuild_is_cleared_by_disable_before_enabling_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        let other = dir.path().join("配布物");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other).unwrap();
        let file = root.join("a.txt");
        std::fs::write(&file, "予算はＡ案").unwrap();
        let mut folders = vec![SearchFolder::register(&root).unwrap()];
        let state = shared(true, 1);
        state.lock().unwrap().folders = folders.clone();
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        worker.handle(1, Command::Enable(folders.clone()));
        replace_text(&file, "予算はＢ案");

        // 通常のフォルダ追加では、更新日時と大きさが同じ資料は読み直さない。
        folders.push(SearchFolder::register(&other).unwrap());
        set(&state, true, 2);
        state.lock().unwrap().folders = folders.clone();
        worker.handle(2, Command::SetFolders(folders.clone()));
        assert_eq!(
            worker
                .index
                .as_ref()
                .unwrap()
                .search(&["a案".into()], 8)
                .unwrap()
                .len(),
            1
        );

        set(&state, true, 5);
        worker.handle(3, Command::Rebuild);
        worker.handle(4, Command::Disable);
        assert!(
            !worker.rebuild_pending,
            "オフで消去した後は、作り直しを引き継がない"
        );
        assert_eq!(worker.reader.lock().unwrap().blocks, 0);
        worker.handle(5, Command::Enable(folders));
        assert_eq!(
            worker
                .index
                .as_ref()
                .unwrap()
                .search(&["b案".into()], 8)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(state.lock().unwrap().status.state, IndexState::Ready);
    }

    // [IDX-102][IDX-106]
    #[test]
    fn queued_rebuild_keeps_notes_and_finishes_after_another_folder_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("a.txt");
        std::fs::write(&file, "予算はＡ案").unwrap();
        let folders = vec![SearchFolder::register(&root).unwrap()];
        let state = shared(true, 1);
        state.lock().unwrap().folders = folders.clone();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let mut worker = worker(path.clone(), state.clone(), Arc::default());
        worker.handle(1, Command::Enable(folders.clone()));
        replace_text(&file, "予算はＢ案");
        *worker.note_source.lock().unwrap() =
            Some(MemoryNotes::with(vec![note_doc("a", "出張費")]));
        state.lock().unwrap().notes = true;
        state.lock().unwrap().notes_generation = 1;

        let (tx, rx) = channel();
        worker.block_reader();
        set(&state, true, 3);
        tx.send(Message::Command(2, Command::Rebuild)).unwrap();
        tx.send(Message::ResetNotes(1)).unwrap();
        tx.send(Message::Command(3, Command::SetFolders(folders.clone())))
            .unwrap();
        tx.send(Message::Command(4, Command::SetFolders(folders)))
            .unwrap();
        tx.send(Message::Shutdown).unwrap();
        // 索引を空にした直後に、次の命令を受け付けた状態にする。
        let next = state.clone();
        let reader = worker.reader.clone();
        worker.on_status = Arc::new(move |status| {
            if next.lock().unwrap().generation == 3 {
                assert_eq!((status.state, status.files), (IndexState::Building, 0));
                assert_eq!(reader.lock().unwrap().blocks, 1);
                set(&next, true, 4);
            }
        });
        worker.run(rx);
        assert_eq!(state.lock().unwrap().generation, 4);
        assert_eq!(state.lock().unwrap().status.state, IndexState::Ready);
        let index = SearchIndex::open_existing(&path).unwrap();
        assert_eq!(index.search(&["b案".into()], 8).unwrap().len(), 1);
        assert_eq!(index.note_ids().unwrap(), ["a"]);
    }

    // [IDX-058]
    #[test]
    fn queued_rebuild_suspends_search_when_the_index_cannot_be_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        std::fs::create_dir_all(path.join("中")).unwrap();
        let state = shared(true, 3);
        let mut worker = worker(path.clone(), state, Arc::default());
        worker.handle(1, Command::Rebuild);
        worker.handle(2, Command::Rebuild);
        assert_eq!(worker.reader.lock().unwrap().blocks, 1);
        worker.handle(3, Command::SetFolders(Vec::new()));
        assert!(worker.suspended && is_search_suspended(&path));
        assert_eq!(worker.reader.lock().unwrap().blocks, 0);
        assert!(!worker.rebuild_pending);
    }

    #[test]
    fn queued_rebuild_releases_its_reader_block_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            shared(true, 2),
            Arc::default(),
        );
        let reader = worker.reader.clone();
        worker.block_reader();
        worker.block_reader();
        let (tx, rx) = channel();
        tx.send(Message::Command(1, Command::Rebuild)).unwrap();
        tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert_eq!(reader.lock().unwrap().blocks, 1, "作り直しの分だけ解除する");
    }

    // [IDX-035]
    #[test]
    fn file_retry_waits_for_the_interval() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let mut worker = worker(path.clone(), state.clone(), Arc::default());
        worker.intervals.purge_retry = Duration::from_secs(3600);
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let file = root.join("a.txt");
        std::fs::write(&file, "再試行の間隔").unwrap();
        worker.index.as_ref().unwrap().set_query_only(true);
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        worker.index.as_ref().unwrap().set_query_only(false);
        // 書き込みが可能になっても、次の命令を受けただけでは再試行しない。
        let (tx, rx) = channel();
        tx.send(Message::SetDebugLog(
            DebugLog::open(dir.path().join("logs")).unwrap(),
        ))
        .unwrap();
        tx.send(Message::Shutdown).unwrap();
        worker.run(rx);
        assert!(!SearchIndex::open_existing(&path)
            .unwrap()
            .contains(&file)
            .unwrap());
        assert!(state.lock().unwrap().file_retry[&root].contains(&file));
    }

    // [IDX-035][IDX-110]
    #[test]
    fn blocked_deletion_defers_changes_until_the_index_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let removed = root.join("a.txt");
        let updated = root.join("b.txt");
        let added = root.join("c.txt");
        let removed_later = root.join("d.txt");
        for path in [&removed, &updated, &removed_later] {
            std::fs::write(path, "前の内容").unwrap();
        }
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        worker.index.as_ref().unwrap().set_query_only(true);
        std::fs::remove_file(&removed).unwrap();
        std::fs::write(&updated, "更新した内容").unwrap();
        std::fs::write(&added, "追加した内容").unwrap();
        let changed = BTreeSet::from([removed.clone(), updated.clone(), added.clone()]);
        let (counts, notifications) = channel();
        worker.on_status = Arc::new(move |status| counts.send(status.files).unwrap());
        worker.last_emit -= Duration::from_millis(300);
        CONTENT_READS.set(Some(Vec::new()));
        worker.apply_changes(changed.clone());
        assert_eq!(
            notifications.try_recv().unwrap(),
            2,
            "削除に失敗した資料を件数から外す"
        );
        assert!(CONTENT_READS.take().unwrap().is_empty());
        assert_eq!(state.lock().unwrap().file_retry[&root], changed);
        assert_eq!(state.lock().unwrap().status.files, 1);
        assert!(worker.file_writes_paused_at.is_some());

        std::fs::remove_file(&removed_later).unwrap();
        worker.apply_changes(BTreeSet::from([removed_later.clone()]));
        assert!(state.lock().unwrap().file_retry[&root].contains(&removed_later));
        assert_eq!(state.lock().unwrap().status.files, 0);

        std::fs::write(&updated, "待機中に変更した内容").unwrap();
        worker.index.as_ref().unwrap().set_query_only(false);
        CONTENT_READS.set(Some(Vec::new()));
        for (folder, path) in worker.files_to_retry(1) {
            worker.retry_file(&folder, &path, 1);
        }
        assert_eq!(CONTENT_READS.take().unwrap(), [updated, added]);
        assert!(state.lock().unwrap().file_retry.is_empty());
        let index = worker.index.as_ref().unwrap();
        assert!(!index.contains(&removed).unwrap());
        assert!(!index.contains(&removed_later).unwrap());
        assert_eq!(index.search(&["待機中".into()], 8).unwrap().len(), 1);
        assert_eq!(index.count_folder(&root).unwrap(), 2);
    }

    // [IDX-035][IDX-109][IDX-112][IDX-115]
    #[test]
    fn persistent_file_write_failure_allows_other_updates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let failing = root.join("a.txt");
        let other = root.join("b.txt");
        let folder = SearchFolder::register(&root).unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        std::fs::write(&failing, "共通 以前の内容").unwrap();
        {
            let state = shared(true, 1);
            state.lock().unwrap().folders = vec![folder.clone()];
            let mut seed = worker(path.clone(), state, Arc::default());
            assert!(seed.scan_folder(&root, false, 1, &mut 0, &mut 0));
        }
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.busy_timeout(Duration::from_secs(2)).unwrap();
        conn.execute_batch(
            "CREATE TABLE attempts (id INTEGER);
             CREATE TRIGGER reject_file BEFORE INSERT ON docs WHEN NEW.file_name = 'a.txt' BEGIN
                 INSERT INTO attempts VALUES (NULL);
                 SELECT RAISE(FAIL, '試験用の書き込み失敗');
             END;",
        )
        .unwrap();
        std::fs::write(&failing, "共通 書き込めない資料の新しい内容").unwrap();
        std::fs::write(&other, "共通 別の資料").unwrap();

        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        let indexer =
            Indexer::spawn_with_intervals(path, Limits::default(), file_retry_intervals(), |_| {});
        indexer.set_debug_log(log.clone());
        indexer.enable(vec![folder]);
        wait_for(&indexer, "索引の作成が完了", |s| {
            s.state == IndexState::Ready
        });
        assert_eq!(indexer.status().files, 1);
        let hits = indexer.search(&["共通".into(), "a.txt".into()], None, 1).0;
        assert_eq!(
            hits[0].path, other,
            "古い行を除いてから検索結果の件数を絞る"
        );
        assert!(indexer.file_to_open(&failing).is_none());
        wait_for(&indexer, "書き込みを再試行", |_| {
            conn.query_row("SELECT COUNT(*) FROM attempts", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
                >= 2
        });

        std::fs::write(&other, "別の資料を更新しました").unwrap();
        wait_for(&indexer, "別の資料の変更を反映", |_| {
            indexer
                .search(&["資料を更新しました".into()], None, 8)
                .0
                .len()
                == 1
        });
        assert_eq!(indexer.status().state, IndexState::Ready);
        assert!(indexer
            .search(&["書き込めない資料".into()], None, 8)
            .0
            .is_empty());
        stop(indexer);
        assert_eq!(
            std::fs::read_to_string(&log.files()[0])
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    // [IDX-115][LOG-060][LOG-077]
    #[test]
    fn file_write_failure_log_omits_path_and_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sample-folder");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("sample-name.txt"), "sample document text").unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        SearchIndex::open(&path).unwrap().close().unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_file BEFORE INSERT ON docs BEGIN
                 SELECT RAISE(ABORT, 'sample-folder/sample-name.txt: sample document text');
             END;",
            )
            .unwrap();

        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        let indexer = Indexer::spawn(path, |_| {});
        indexer.set_debug_log(log.clone());
        indexer.enable(vec![SearchFolder::register(&root).unwrap()]);
        wait_for(&indexer, "索引の作成が完了", |s| {
            s.state == IndexState::Ready
        });
        let raw = std::fs::read_to_string(&log.files()[0]).unwrap();
        let line: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(line["event"], "companion.index.write_failed");
        assert_eq!(
            line["fields"],
            serde_json::json!({ "op": "upsert", "kind": "constraint", "sqliteCode": 1811 })
        );
        for private in ["sample-folder", "sample-name.txt", "sample document text"] {
            assert!(!raw.contains(private));
        }
        stop(indexer);
    }

    // [IDX-115][LOG-077]
    #[test]
    fn file_removal_failure_is_logged_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let removed = root.join("a.txt");
        std::fs::write(&removed, "資料の内容").unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let conn = rusqlite::Connection::open(&worker.index_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE attempts (id INTEGER);
             CREATE TRIGGER reject_deletion BEFORE DELETE ON docs BEGIN
                 INSERT INTO attempts VALUES (NULL);
                 SELECT RAISE(FAIL, '試験用の削除失敗');
             END;",
        )
        .unwrap();
        let attempts = || {
            conn.query_row("SELECT COUNT(*) FROM attempts", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        let log = DebugLog::open(dir.path().join("logs")).unwrap();
        worker.debug_log = Some(log.clone());

        std::fs::remove_file(&removed).unwrap();
        worker.apply_changes(BTreeSet::from([removed.clone()]));
        assert_eq!(attempts(), 1);
        for (folder, path) in worker.files_to_retry(1) {
            worker.retry_file(&folder, &path, 1);
        }

        assert_eq!(attempts(), 2, "再試行でも削除に失敗する");
        assert!(state.lock().unwrap().file_retry[&root].contains(&removed));
        let raw = std::fs::read_to_string(&log.files()[0]).unwrap();
        assert_eq!(raw.lines().count(), 1);
        let line: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(line["event"], "companion.index.write_failed");
        assert_eq!(
            line["fields"],
            serde_json::json!({ "op": "remove", "kind": "constraint", "sqliteCode": 1811 })
        );
    }

    // [IDX-035]
    #[test]
    fn file_retries_handle_changes_deletions_and_recreated_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let updated = root.join("a.txt");
        let removed = root.join("b.txt");
        let recreated = root.join("c.txt");
        let other_removal = root.join("d.txt");
        for path in [&updated, &removed, &recreated, &other_removal] {
            std::fs::write(path, "以前の内容").unwrap();
        }
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            Arc::default(),
        );
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let conn = rusqlite::Connection::open(&worker.index_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_update BEFORE INSERT ON docs BEGIN SELECT RAISE(ABORT, '試験'); END;
             CREATE TRIGGER reject_deletion BEFORE DELETE ON docs BEGIN SELECT RAISE(ABORT, '試験'); END;",
        ).unwrap();
        std::fs::write(&updated, "最初の更新の内容").unwrap();
        std::fs::remove_file(&removed).unwrap();
        std::fs::remove_file(&recreated).unwrap();
        std::fs::remove_file(&other_removal).unwrap();
        let changed = BTreeSet::from([
            updated.clone(),
            removed.clone(),
            recreated.clone(),
            other_removal.clone(),
        ]);
        worker.apply_changes(changed.clone());
        assert_eq!(state.lock().unwrap().file_retry[&root], changed);
        assert_eq!(state.lock().unwrap().status.files, 0);

        std::fs::write(&updated, "もう一度更新した資料の内容").unwrap();
        std::fs::write(&recreated, "新しく作成した資料の内容").unwrap();
        conn.execute_batch(
            "DROP TRIGGER reject_update;
             DROP TRIGGER reject_deletion;
             CREATE TRIGGER reject_one_deletion BEFORE DELETE ON docs WHEN OLD.file_name = 'b.txt'
             BEGIN SELECT RAISE(ABORT, '試験'); END;",
        )
        .unwrap();
        for (folder, path) in worker.files_to_retry(1) {
            worker.retry_file(&folder, &path, 1);
        }
        let index = worker.index.as_ref().unwrap();
        assert!(index.contains(&removed).unwrap());
        assert!(!index.contains(&other_removal).unwrap());
        assert_eq!(
            state.lock().unwrap().file_retry[&root],
            BTreeSet::from([removed.clone()])
        );

        conn.execute_batch("DROP TRIGGER reject_one_deletion;")
            .unwrap();
        worker.retry_file(&root, &removed, 1);

        let index = worker.index.as_ref().unwrap();
        assert!(!index.contains(&removed).unwrap());
        assert!(index
            .search(&["以前の内容".into(), "最初の更新".into()], 8)
            .unwrap()
            .is_empty());
        assert_eq!(
            index.search(&["もう一度更新".into()], 8).unwrap()[0].path,
            updated
        );
        assert_eq!(
            index.search(&["新しく作成".into()], 8).unwrap()[0].path,
            recreated
        );
        assert!(state.lock().unwrap().file_retry.is_empty());
        assert_eq!(index.count_folder(&root).unwrap(), 2);
    }

    // [IDX-062][IDX-113]
    #[test]
    fn a_retried_file_removal_frees_space_for_an_addition() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir(&root).unwrap();
        let removed = root.join("a.txt");
        let added = root.join("b.txt");
        std::fs::write(&removed, "以前の資料").unwrap();
        let state = shared(true, 1);
        state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
        let mut worker = worker(dir.path().join(INDEX_FILE_FOR_TEST), state, Arc::default());
        worker.limits.max_files = 1;
        assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
        let conn = rusqlite::Connection::open(&worker.index_path).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_deletion BEFORE DELETE ON docs BEGIN SELECT RAISE(ABORT, '試験'); END;").unwrap();
        std::fs::remove_file(&removed).unwrap();
        std::fs::write(&added, "新しい資料").unwrap();
        worker.apply_changes(BTreeSet::from([removed.clone(), added.clone()]));
        assert!(!worker.index.as_ref().unwrap().contains(&added).unwrap());

        conn.execute_batch("DROP TRIGGER reject_deletion;").unwrap();
        worker.retry_file(&root, &removed, 1);
        let index = worker.index.as_ref().unwrap();
        assert!(!index.contains(&removed).unwrap());
        let hits = index.search(&["新しい資料".into()], 8).unwrap();
        assert_eq!(hits.len(), 1, "削除で空いた枠に新しい資料を登録する");
        assert_eq!(hits[0].path, added);
        assert_eq!(index.count_folder(&root).unwrap(), 1);
    }

    // [IDX-114]
    #[test]
    fn file_retries_end_when_folders_are_removed_or_the_index_is_reset() {
        for command in [
            Command::SetFolders(Vec::new()),
            Command::Disable,
            Command::Rebuild,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("資料");
            std::fs::create_dir(&root).unwrap();
            let failing = root.join("a.txt");
            std::fs::write(&failing, "再試行予定の資料").unwrap();
            let state = shared(true, 1);
            state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
            let mut worker = worker(
                dir.path().join(INDEX_FILE_FOR_TEST),
                state.clone(),
                Arc::default(),
            );
            worker.open_index().unwrap();
            let conn = rusqlite::Connection::open(&worker.index_path).unwrap();
            conn.execute_batch("CREATE TRIGGER reject_file BEFORE INSERT ON docs BEGIN SELECT RAISE(ABORT, '試験'); END;").unwrap();
            assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
            assert!(state.lock().unwrap().file_retry[&root].contains(&failing));
            conn.execute_batch("DROP TRIGGER reject_file;").unwrap();
            drop(conn);

            {
                let mut shared = state.lock().unwrap();
                shared.generation += 1;
                match command {
                    Command::SetFolders(_) => shared.folders.clear(),
                    Command::Disable => shared.enabled = false,
                    _ => (),
                }
            }
            worker.retry_file(&root, &failing, 1);
            assert!(!worker.index.as_ref().unwrap().contains(&failing).unwrap());
            let rebuilding = matches!(command, Command::Rebuild);
            worker.handle(2, command);
            assert!(state.lock().unwrap().file_retry.is_empty());
            if let Some(index) = worker.index.as_ref() {
                assert_eq!(index.contains(&failing).unwrap(), rebuilding);
            }
        }

        for command in [Some(Command::Rebuild), Some(Command::Disable), None] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("資料");
            std::fs::create_dir(&root).unwrap();
            let state = shared(true, 1);
            state.lock().unwrap().folders = vec![SearchFolder::register(&root).unwrap()];
            let mut worker = worker(
                dir.path().join(INDEX_FILE_FOR_TEST),
                state.clone(),
                Arc::default(),
            );
            assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
            let file = root.join("a.txt");
            std::fs::write(&file, "再試行予定の資料").unwrap();
            worker.index.as_ref().unwrap().set_query_only(true);
            assert!(worker.scan_folder(&root, false, 1, &mut 0, &mut 0));
            assert!(worker.file_writes_paused_at.is_some());
            assert!(state.lock().unwrap().file_retry[&root].contains(&file));
            worker.index.as_ref().unwrap().set_query_only(false);

            if let Some(command) = command {
                let rebuilding = matches!(command, Command::Rebuild);
                state.lock().unwrap().enabled = rebuilding;
                worker.handle(1, command);
                if rebuilding {
                    assert!(worker.index.as_ref().unwrap().contains(&file).unwrap());
                }
            } else {
                // フォルダの再登録でも中断が解除されるので、再登録の前にも確かめる。
                assert!(worker.reset_index());
            }
            assert!(worker.file_writes_paused_at.is_none());
            assert!(state.lock().unwrap().file_retry.is_empty());
        }
    }

    /// オンかと世代を別々に読むと、あいだにオフにされたとき、新しい世代で消す前の「オフ」を知らせてしまう。
    /// 知らせる状態は、鍵の中で、いまのオンとオフに合うものだけにする。
    // [IDX-119]
    #[test]
    fn statuses_that_do_not_match_on_or_off_are_not_reported() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let dir = tempfile::tempdir().unwrap();
        // オフにした命令（世代 5）のあと。索引は消し終えている
        let state = shared(false, 5);
        let mut worker = worker(
            dir.path().join(INDEX_FILE_FOR_TEST),
            state.clone(),
            seen.clone(),
        );
        worker.erasure = Erasure::Erased;
        worker.emit(5, IndexState::Ready, (0, 0), true, None);
        worker.emit(5, IndexState::Building, (0, 0), true, None);
        assert!(
            seen.lock().unwrap().is_empty(),
            "オフのあいだに、作っている・できているを知らせない"
        );
        assert_eq!(
            state.lock().unwrap().status.state,
            IndexState::Erasing,
            "命令の戻り値・状態の読み取りも「消している」のまま"
        );
        // 差分の反映は、オフなら何も知らせない（オンかと世代を同じ鍵で読む）
        worker.apply_changes(BTreeSet::from([PathBuf::from("/なし/a.txt")]));
        assert!(seen.lock().unwrap().is_empty());
        worker.emit(5, IndexState::Erasing, (0, 0), true, None);
        worker.emit(5, IndexState::Off, (0, 0), true, None);
        assert_eq!(
            *seen.lock().unwrap(),
            [IndexState::Erasing, IndexState::Off]
        );

        // オンにした命令（世代 6）のあとに、消し直しが終わっても「オフ」を知らせない
        {
            let mut shared = state.lock().unwrap();
            shared.enabled = true;
            shared.generation = 6;
        }
        worker.emit(6, IndexState::Off, (0, 0), true, None);
        worker.emit(6, IndexState::Erasing, (0, 0), true, None);
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "オンのあいだに、オフ・消しているを知らせない"
        );
        assert!(
            !worker.index_path.exists(),
            "オフのあいだは、索引のファイルを作らない"
        );
    }

    fn set(state: &Arc<Mutex<Shared>>, enabled: bool, generation: u64) {
        let mut shared = state.lock().unwrap();
        shared.enabled = enabled;
        shared.generation = generation;
    }

    /// 消し終えたあとに作り直した索引の中身は、消し終えたことにしない。オンにする命令が古くなって飛ばされ、
    /// 作り直しだけをしたあとで、オフにして消せなかったときも、一覧を変えたときに「オフ」を知らせない。
    // [IDX-119]
    #[test]
    fn a_past_erase_does_not_report_off_after_the_index_was_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("資料");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "経費").unwrap();
        let folders = vec![SearchFolder::register(&root).unwrap()];
        let index_path = dir.path().join("data").join(INDEX_FILE_FOR_TEST);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let state = shared(false, 1);
        state.lock().unwrap().folders = folders.clone();
        let mut worker = worker(index_path.clone(), state.clone(), seen.clone());
        let last = |seen: &Arc<Mutex<Vec<IndexState>>>| *seen.lock().unwrap().last().unwrap();

        // オフで起動して、索引を消し終える
        worker.handle(1, Command::Disable);
        assert_eq!(last(&seen), IndexState::Off);

        // オンにする命令（世代 2）のすぐあとに、作り直す命令（世代 3）が出た。オンにする命令は古いので飛ばす
        set(&state, true, 3);
        worker.handle(2, Command::Enable(folders.clone()));
        worker.handle(3, Command::Rebuild);
        assert_eq!(last(&seen), IndexState::Ready);
        assert_eq!(
            state.lock().unwrap().status.files,
            1,
            "作り直した索引に中身がある"
        );

        // オフにしたが、索引を消すことも空にすることもできない（索引のファイルの場所に、中身のあるフォルダがある）
        set(&state, false, 4);
        worker.index = None;
        let blocked = dir.path().join("消せない");
        std::fs::create_dir_all(blocked.join("中")).unwrap();
        worker.index_path = blocked;
        worker.handle(4, Command::Disable);
        assert_eq!(last(&seen), IndexState::Erasing);
        assert_eq!(worker.erasure, Erasure::Pending);

        // 消せないあいだに一覧を変えても、「オフ」にしない
        set(&state, false, 5);
        worker.handle(5, Command::SetFolders(folders.clone()));
        assert_eq!(last(&seen), IndexState::Erasing);
        assert_eq!(state.lock().unwrap().status.state, IndexState::Erasing);
        worker.emit(5, IndexState::Off, (0, 0), true, None);
        assert_eq!(
            last(&seen),
            IndexState::Erasing,
            "消し終えていなければ、「オフ」を知らせない"
        );

        // 消せるようになったら、消してから「オフ」
        worker.index_path = index_path.clone();
        set(&state, false, 6);
        worker.handle(6, Command::SetFolders(folders));
        assert_eq!(last(&seen), IndexState::Off);
        assert!(!index_path.exists());
    }

    /// 索引を検索から外せず、空にして作り直したときは、過去のノートも入れ直す（フォルダだけを読み直さない）。
    /// 入れ直すときは設定を書き換えず、いまの世代のまま原本から読む（オフにされていたら、入れ直さない）。
    #[test]
    fn notes_are_refilled_after_the_index_is_reset_by_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let state = shared(true, 1);
        {
            let mut shared = state.lock().unwrap();
            shared.notes = true;
            shared.notes_generation = 3;
        }
        let mut worker = worker(
            path.clone(),
            state.clone(),
            Arc::new(Mutex::new(Vec::new())),
        );
        *worker.note_source.lock().unwrap() = Some(MemoryNotes::with(vec![note_doc("a", "予算")]));
        worker.load_note("a", None);
        assert_eq!(worker.open_index().unwrap().count_notes().unwrap(), 1);
        worker.invalidate_all();
        assert_eq!(worker.open_index().unwrap().count_notes().unwrap(), 0);
        assert_eq!(worker.note_queue, ["a"], "入れ直す");
        assert_eq!(worker.queue_generation, 3, "いまの世代のまま");
        {
            let shared = state.lock().unwrap();
            assert_eq!(
                shared.notes_generation, 3,
                "世代を進めない（設定を書き換えない）"
            );
            assert_eq!(shared.notes_cleared, 3, "空にし終えた");
        }

        // 復旧の途中でオフにされていたら、オンに戻さず、入れ直さない
        worker.note_queue.clear();
        {
            let mut shared = state.lock().unwrap();
            shared.notes = false;
            shared.notes_generation = 4;
        }
        worker.invalidate_all();
        assert!(worker.note_queue.is_empty());
        assert!(!state.lock().unwrap().notes, "オフのまま");
    }

    /// ノートの索引をオンにしたら、その世代の索引を空にし終えるまで、ノートを探さない
    /// （前回の起動で消せなかった削除済みのノートの行を、起動直後の全フォルダの走査のあいだに出さない）。
    // [NOTE-015][IDX-124]
    #[test]
    fn notes_from_before_the_reset_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        {
            let index = SearchIndex::open(&path).unwrap();
            index.upsert_note(&note_doc("gone", "予算")).unwrap();
            index.close().unwrap();
        }
        let folder = dir.path().join("資料");
        std::fs::create_dir(&folder).unwrap();
        for i in 0..3 {
            std::fs::write(folder.join(format!("{i}.txt")), "本文").unwrap();
        }
        let checkpoints = [
            (IndexState::Building, 0),
            (IndexState::Building, 1),
            (IndexState::Ready, 3),
        ];
        let pending = checkpoints.map(|(state, _)| state).into_iter().peekable();
        let (paused_tx, paused_rx) = channel();
        let (resume_tx, resume_rx) = channel();
        let pause = Mutex::new((pending, resume_rx));
        let intervals = Intervals {
            purge_retry: Duration::from_millis(100),
            ..Default::default()
        };
        let indexer = Indexer::spawn_with_intervals(
            path.clone(),
            Limits::default(),
            intervals,
            move |status| {
                let (pending, resume_rx) = &mut *pause.lock().unwrap();
                if pending.next_if_eq(&status.state).is_some()
                    && paused_tx.send(status.clone()).is_ok()
                {
                    let _ = resume_rx.recv();
                }
            },
        );
        // 失敗時も先に送信側を破棄し、作業スレッドの待機を解除する。
        let resume = resume_tx;
        indexer.set_note_source(MemoryNotes::with(vec![note_doc("a", "予算")]));
        indexer.enable(vec![SearchFolder::register(&folder).unwrap()]);
        indexer.set_notes(true);
        let found = || {
            indexer
                .search(&["予算".to_string()], None, 8)
                .1
                .into_iter()
                .map(|h| h.note_id)
                .collect::<Vec<_>>()
        };

        // Ready の通知処理が終わるまで、作業スレッドはノートの消去を始めない。
        for (state, files) in checkpoints {
            let status = paused_rx.recv_timeout(INDEX_WAIT).unwrap_or_else(|err| {
                panic!(
                    "索引が {state:?} になりませんでした（{err}、最後の索引の状態 {:?}）",
                    indexer.status()
                )
            });
            assert_eq!(status.state, state);
            assert_eq!(status.files, files, "{state:?} の資料の件数");
            assert_eq!(
                SearchIndex::open_existing(&path)
                    .unwrap()
                    .note_ids()
                    .unwrap(),
                ["gone"],
                "{state:?} で消去前の行が残る"
            );
            assert!(
                found().is_empty(),
                "{state:?} で消去前のノートを検索結果に出さない"
            );
            if state == IndexState::Ready {
                // 別の接続で書き込みを止め、走査完了後も消去が済むまでは検索できないことを確かめる。
                let mut conn = rusqlite::Connection::open(&path).unwrap();
                let lock = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                resume.send(()).unwrap();
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(5));
                    assert!(
                        found().is_empty(),
                        "消去を待つ間も前のノートを検索結果に出さない"
                    );
                }
                lock.rollback().unwrap();
            } else {
                if files == 0 {
                    // 進捗通知の間引き期間が過ぎてから走査を始め、1 件目の処理直後の通知を受け取る。
                    std::thread::sleep(Duration::from_millis(300));
                }
                resume.send(()).unwrap();
            }
        }

        let start = Instant::now();
        loop {
            let ids = found();
            assert!(!ids.iter().any(|id| id == "gone"), "前の行を出さない");
            if ids == ["a"] {
                break;
            }
            assert!(
                start.elapsed() < INDEX_WAIT,
                "ノートが索引に入りませんでした（最後の検索結果 {ids:?}、索引の状態 {:?}）",
                indexer.status()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        stop(indexer);
    }

    /// 一覧やノートを原本から読めないときは、読み直す。読めない・書けないノートは、読み直せるまで検索に出さない。
    // [IDX-125]
    #[test]
    fn notes_that_cannot_be_read_are_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let intervals = Intervals {
            purge_retry: Duration::from_millis(100),
            ..Default::default()
        };
        let indexer =
            Indexer::spawn_with_intervals(path.clone(), Limits::default(), intervals, |_| {});
        let source = MemoryNotes::with(vec![note_doc("a", "予算")]);
        source.fail(true);
        indexer.set_note_source(source.clone());
        indexer.enable(Vec::new());
        indexer.set_notes(true);
        let found = |term: &str| {
            indexer
                .search(&[term.to_string()], None, 8)
                .1
                .into_iter()
                .map(|h| h.note_id)
                .collect::<Vec<_>>()
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(found("予算").is_empty(), "一覧を読めない");
        source.fail(false);
        wait_for(&indexer, "一覧を読み直す", |_| {
            found("予算") == ["a"]
        });

        // 読めなかったノートは、古い行を検索に出さず、読めるようになったら原本の最新の中身を入れる
        source.fail(true);
        source.notes.lock().unwrap()[0].memo = "経費".into();
        indexer.note_saved("a");
        wait_for(&indexer, "古い行を出さない", |_| {
            found("予算").is_empty()
        });
        assert!(found("経費").is_empty());
        source.fail(false);
        wait_for(&indexer, "読み直す", |_| found("経費") == ["a"]);
        assert!(found("予算").is_empty());

        // 原本で削除されていたら、索引からも消す
        source.notes.lock().unwrap().clear();
        indexer.note_saved("a");
        wait_for(&indexer, "消す", |_| {
            SearchIndex::open_existing(&path)
                .unwrap()
                .note_ids()
                .unwrap()
                .is_empty()
        });
        assert!(found("経費").is_empty());
        stop(indexer);
    }

    /// 同じパスに別の実体を登録し直したら、索引の行を外す前でも、前の実体の行は探さない。
    // [IDX-056]
    #[test]
    fn rows_of_a_previous_place_at_the_same_path_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("資料");
        let other = dir.path().join("別");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(folder.join("a.txt"), "予算の資料").unwrap();
        let indexer = Indexer::spawn(dir.path().join(INDEX_FILE_FOR_TEST), |_| {});
        indexer.enable(vec![SearchFolder::register(&folder).unwrap()]);
        let hits = || indexer.search(&["予算".to_string()], None, 8).0.len();
        wait_for(&indexer, "索引ができる", |_| hits() == 1);
        // 作業用のスレッドが行を外す前に、同じパスの登録が別の実体に替わった
        indexer.inner.shared.lock().unwrap().folders[0].place =
            SearchFolder::register(&other).unwrap().place;
        assert_eq!(hits(), 0);
        indexer.inner.shared.lock().unwrap().folders.clear();
        assert_eq!(hits(), 0, "外したフォルダの行も探さない");
        stop(indexer);
    }

    /// 索引を空にする・消すあいだは、検索用の接続を開かない（作り直す命令を出してから、作業用のスレッドが空にし終えるまで）。
    // [IDX-104]
    #[test]
    fn search_does_not_reopen_the_index_while_it_is_being_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE_FOR_TEST);
        let indexer = Indexer::spawn(path.clone(), |_| {});
        indexer.set_note_source(MemoryNotes::with(vec![note_doc("a", "予算")]));
        indexer.enable(Vec::new());
        indexer.set_notes(true);
        let found = || indexer.search(&["予算".to_string()], None, 8).1.len();
        wait_for(&indexer, "ノートの索引に 1 件", |_| found() == 1);
        // 命令を出した時点で、接続を閉じて開かせない（オフにする・作り直す命令と同じ）
        {
            let mut reader = indexer.inner.reader.lock().unwrap();
            reader.index = None;
            reader.blocks += 1;
        }
        assert_eq!(found(), 0, "空にし終えるまで探さない");
        assert!(
            indexer.inner.reader.lock().unwrap().index.is_none(),
            "接続を開かない"
        );
        indexer.inner.reader.lock().unwrap().blocks -= 1;
        assert_eq!(found(), 1);

        indexer.rebuild().unwrap();
        wait_for(
            &indexer,
            "作り直しを終えたあとの検索の再開",
            |_| indexer.inner.reader.lock().unwrap().blocks == 0,
        );
        assert_eq!(found(), 0, "作り直した索引には、入れ直すまでノートがない");
        indexer.disable();
        assert_eq!(found(), 0);
        // オフにする命令の処理（索引を空にして消す）を、終了を待つ時間に含めない
        wait_for(&indexer, "オフ", |s| s.state == IndexState::Off);
        assert!(indexer.shutdown_and_wait(Duration::from_secs(5)));
    }
}
