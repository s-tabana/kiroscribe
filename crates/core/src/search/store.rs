//! 資料の索引の保存先（アプリのデータフォルダの `search-index.db`。ノートのデータベースとは別のファイル）と検索。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, params_from_iter, Connection, Transaction, TransactionBehavior};

use super::extract::Extracted;
use super::normalize::{normalize, normalize_with_map};
use super::substring;
use super::url;
use super::walk::FileEntry;
use crate::error::Result;

mod pages;
pub use pages::{PageHit, PageKind, PageScope};

/// 索引のファイルの名前。
pub const INDEX_FILE: &str = "search-index.db";
/// 書き込みのロック（ほかの接続の書き込み・チェックポイント・`VACUUM`）が外れるのを待つ時間。過ぎたら SQLITE_BUSY のエラーにする
/// （壊れているとはみなさず、ファイルを残す。[`SearchIndex::open`]）。
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// 抜粋の長さの上限（文字）。
pub const EXCERPT_CHARS: usize = 600;

const SCHEMA_VERSION: i64 = 6;
/// ブラウザの履歴とブックマークの表がない版。
const SCHEMA_VERSION_WITHOUT_PAGES: i64 = 5;
const SCHEMA_VERSION_WITHOUT_FTS: i64 = 4;
/// 過去のノートの表がない版（指定したフォルダの資料と、どの実体から読んだかの記録だけを持つ）。
const SCHEMA_VERSION_WITHOUT_NOTES: i64 = 3;
const DOCS_FTS_COLUMNS: &[&str] = &["norm_title", "norm_name", "norm_body"];
const NOTES_FTS_COLUMNS: &[&str] = &["norm_title", "norm_memo", "norm_minutes", "norm_transcript"];
const PAGES_FTS_COLUMNS: &[&str] = &["norm_title", "norm_url", "norm_folder"];
const SCHEMA: &str = r#"
CREATE TABLE docs (
    id          INTEGER PRIMARY KEY,
    source      TEXT NOT NULL,
    folder      TEXT NOT NULL,
    path        TEXT NOT NULL UNIQUE,
    title       TEXT NOT NULL,
    file_name   TEXT NOT NULL,
    body        TEXT NOT NULL,
    norm_title  TEXT NOT NULL,
    norm_name   TEXT NOT NULL,
    norm_body   TEXT NOT NULL,
    name_only   INTEGER NOT NULL,
    modified    INTEGER NOT NULL,
    size        INTEGER NOT NULL,
    online_only INTEGER NOT NULL
);
CREATE INDEX docs_folder ON docs(folder);
CREATE TABLE bindings (
    folder TEXT PRIMARY KEY,
    place  TEXT NOT NULL,
    root   TEXT NOT NULL
);
"#;
const SCHEMA_NOTES: &str = r#"
CREATE TABLE notes (
    note_id          TEXT PRIMARY KEY,
    title            TEXT NOT NULL,
    created_at       INTEGER NOT NULL,
    memo             TEXT NOT NULL,
    minutes          TEXT NOT NULL,
    transcript       TEXT NOT NULL,
    norm_title       TEXT NOT NULL,
    norm_memo        TEXT NOT NULL,
    norm_minutes     TEXT NOT NULL,
    norm_transcript  TEXT NOT NULL
);
"#;

/// 探し先の種類（索引の行の source）。
pub const SOURCE_FOLDER: &str = "folder";

/// 検索で見つかった資料。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: PathBuf,
    /// 資料が入っている、追加したフォルダ
    pub folder: PathBuf,
    pub title: String,
    pub file_name: String,
    /// 一致した部分の前後（名前だけで探した資料には付けない）
    pub excerpt: Option<String>,
    /// AI に送る抜粋（本文の中で URL のクエリとフラグメントを見つけてから切り出し、それを除いたもの）
    pub send_excerpt: Option<String>,
    pub modified: i64,
    /// 一致した検索語の数
    pub matched_terms: usize,
    /// 題名かファイル名に一致したか
    pub named: bool,
}

pub struct SearchIndex {
    conn: Connection,
    #[cfg(test)]
    lock_waits: Option<std::sync::mpsc::Sender<()>>,
    /// 索引のファイルのパス（メモリの中の索引は None）。消去待ちのあいだは検索しない（[`is_search_suspended`]）
    path: Option<PathBuf>,
    /// 開いたときの、索引のファイルの世代（[`remove_index_files`] で進む）。世代が古い接続からは検索しない
    epoch: u64,
}

/// 探すフォルダの行を、どの実体から読んだか: 足したときの実体（設定に保存したもの）と、読んだときに開いたフォルダの識別子。
/// 索引は、フォルダごとにこれを記録する。記録のないフォルダの行は、出どころを確かめられないので、検索に出さない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub place: String,
    pub root: String,
}

/// 読み直すかを決める、ファイルの目印（更新日時・大きさ・クラウドにだけあるか）。
/// クラウドにだけあるかが変わったら、日時と大きさが同じでも読み直す（名前だけで入れたファイルを、手元に来たら中身ごと入れる）。
pub type Stamp = (i64, u64, bool);

/// ファイルの目印（索引の行と比べる）。
pub fn stamp_of_file(file: &FileEntry) -> Stamp {
    (file.modified, file.size, file.online_only)
}

/// SQLite の引数の上限に収まるよう、パス一覧を JSON の引数 1 つにまとめる。
fn paths_json<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Result<String> {
    let paths: Vec<_> = paths.into_iter().map(Path::to_string_lossy).collect();
    Ok(serde_json::to_string(&paths)?)
}

fn stamp_of(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Stamp> {
    Ok((
        row.get::<_, i64>(at)?,
        row.get::<_, i64>(at + 1)? as u64,
        row.get::<_, bool>(at + 2)?,
    ))
}

/// 索引のファイル（本体と、書き込みの途中の内容を持つ `-wal`・`-shm`）のパス。
pub fn index_files(path: &Path) -> [PathBuf; 3] {
    ["", "-wal", "-shm"].map(|suffix| {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    })
}

/// 消去待ちと未完了の作り直しに共通の記録。作り直す場合は資料を読み終えるまで残す。
pub fn erase_marker(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-erase");
    PathBuf::from(name)
}

/// 記録がある索引の検索可否。起動時は消去待ちとして扱う。
#[derive(PartialEq)]
enum SearchState {
    Suspended,
    Rebuilding,
}

static SEARCH_STATES: std::sync::Mutex<BTreeMap<PathBuf, SearchState>> =
    std::sync::Mutex::new(BTreeMap::new());

pub(super) fn stop_search(path: &Path) {
    SEARCH_STATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_owned(), SearchState::Suspended);
}

/// 空にした索引を検索できるようにする。作り直しの記録は残す。
pub(super) fn search_during_rebuild(path: &Path) {
    SEARCH_STATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_owned(), SearchState::Rebuilding);
}

/// 起動し直したときは前回の検索許可を引き継がず、記録を確認する。
pub(super) fn inherit_suspension(path: &Path) -> bool {
    let mut states = SEARCH_STATES.lock().unwrap_or_else(|e| e.into_inner());
    if states.get(path) == Some(&SearchState::Suspended) {
        return true;
    }
    states.remove(path);
    has_erase_marker(path)
}

/// 索引を消去待ちにして、検索を止める。記録のファイルに残せたら Ok（アプリを起動し直しても、消し終えるまで検索しない）。
/// 残せなくても、このプロセスのあいだは検索しない。
pub fn suspend_search(path: &Path) -> std::io::Result<()> {
    stop_search(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let marker = erase_marker(path);
    let mut file = std::fs::File::create(&marker)?;
    std::io::Write::write_all(&mut file, b"erase\n")?;
    file.sync_all()
}

/// 消し終えた索引の消去待ちを解き、検索を再開する。記録のファイルを消せなければエラー（検索は止めたまま）。
pub fn resume_search(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(erase_marker(path)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            stop_search(path);
            return Err(err);
        }
        _ => {}
    }
    SEARCH_STATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
    Ok(())
}

/// 記録を作れなかった場合も消去待ちを優先する。空にした後の読み直し中は検索できる。
pub fn is_search_suspended(path: &Path) -> bool {
    match SEARCH_STATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
    {
        Some(state) => *state == SearchState::Suspended,
        None => has_erase_marker(path),
    }
}

fn has_erase_marker(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(erase_marker(path)), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// 索引のファイルの世代。ファイルを消すたびに進める（消す前に開いた接続は、消したファイルを読み続けるため、検索に使わない）。
/// 同じ鍵で、接続を開くこと・検索すること（読む側）と、ファイルを消すこと（書く側）を排他する。
static EPOCHS: std::sync::RwLock<Vec<(PathBuf, u64)>> = std::sync::RwLock::new(Vec::new());

/// 世代を数える鍵（絶対パスにする）。
fn epoch_key(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn epoch_in(epochs: &[(PathBuf, u64)], key: &Path) -> u64 {
    epochs
        .iter()
        .find(|(p, _)| p == key)
        .map_or(0, |(_, epoch)| *epoch)
}

/// 索引のファイルをすべて消す（もともとないファイルは、消せたものとみなす）。
/// 消す前に開いていた接続は、消せたかどうかにかかわらず、検索に使えなくする（進行中の検索は、終わるのを待ってから消す）。
pub fn remove_index_files(path: &Path) -> std::io::Result<()> {
    let key = epoch_key(path);
    let mut epochs = EPOCHS.write().unwrap_or_else(|e| e.into_inner());
    match epochs.iter_mut().find(|(p, _)| *p == key) {
        Some((_, epoch)) => *epoch += 1,
        None => epochs.push((key, 1)),
    }
    #[cfg(all(test, unix))]
    if test_hooks::DENY_REMOVAL_ONCE.take() || test_hooks::DENY_REMOVAL.get() {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let mut result = Ok(());
    for file in index_files(path) {
        match std::fs::remove_file(&file) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound && result.is_ok() => {
                result = Err(err)
            }
            _ => {}
        }
    }
    #[cfg(test)]
    if result.is_err() {
        test_hooks::SUSPENDED_WHEN_REMOVAL_FAILED.set(Some(is_search_suspended(path)));
    }
    result
}

/// テストで索引を開くときの待ちと、ファイルを消せなかった時点の検索の停止を記録する。
#[cfg(test)]
pub(crate) mod test_hooks {
    thread_local! {
        #[cfg(unix)]
        pub(crate) static DENY_REMOVAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        #[cfg(unix)]
        pub(crate) static DENY_REMOVAL_ONCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(crate) static OPEN_WAITS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
        pub(crate) static SUSPENDED_WHEN_REMOVAL_FAILED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }
}

/// 索引が壊れていることを表すエラーの文。
const CORRUPT: &str = "索引が壊れています";

/// 索引が壊れていると確かめられたエラーか（SQLite のファイルでない・壊れている・中身の検査に通らない）。
fn is_corrupt(err: &crate::CoreError) -> bool {
    match err {
        crate::CoreError::Database(rusqlite::Error::SqliteFailure(failure, _)) => {
            matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
        }
        crate::CoreError::Other(message) => message == CORRUPT,
        _ => false,
    }
}

impl SearchIndex {
    /// 資料の走査中にノートを再試行するときだけ、ロックの解除を待たない。
    pub(super) fn set_lock_wait(&mut self, wait: bool) -> Result<()> {
        #[cfg(test)]
        if wait {
            if let Some(tx) = self.lock_waits.clone() {
                self.conn.busy_handler(Some(move |_| {
                    tx.send(()).unwrap();
                    false
                }))?;
                return Ok(());
            }
        }
        self.conn.busy_timeout(if wait {
            BUSY_TIMEOUT
        } else {
            std::time::Duration::ZERO
        })?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn count_lock_waits(&mut self) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.lock_waits = Some(tx);
        self.set_lock_wait(true).unwrap();
        rx
    }

    #[cfg(test)]
    pub(super) fn lock_wait_ms(&self) -> i64 {
        self.conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap()
    }

    #[cfg(test)]
    pub(super) fn on_lock_wait(
        &mut self,
        action: impl FnOnce() + Send + 'static,
    ) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut action = Some(action);
        self.conn
            .busy_handler(Some(move |_| {
                tx.send(()).unwrap();
                if let Some(action) = action.take() {
                    action();
                }
                false
            }))
            .unwrap();
        rx
    }

    #[cfg(test)]
    pub(super) fn limit_free_pages(&self) {
        let pages: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        self.conn
            .pragma_update(None, "max_page_count", pages + 8)
            .unwrap();
    }

    /// 登録の変更と解除ではロックを維持し、索引を空にするときに解除する。
    #[cfg(test)]
    pub(super) fn unlock_during_clear(
        &mut self,
        lock: Connection,
    ) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut waits = 0;
        self.conn
            .busy_handler(Some(move |_| {
                tx.send(()).unwrap();
                waits += 1;
                if waits == 3 {
                    lock.execute_batch("ROLLBACK").unwrap();
                    return true;
                }
                false
            }))
            .unwrap();
        rx
    }

    #[cfg(test)]
    pub(super) fn set_query_only(&self, enabled: bool) {
        self.conn
            .pragma_update(None, "query_only", enabled)
            .unwrap();
    }

    /// 索引を開く（なければ作る）。壊れている（SQLite のファイルでない・中身の検査に通らない）ときだけ、ファイルを消して作り直す。
    /// 書き込みのロック・容量不足・版の移行の失敗など、壊れていると確かめられない失敗では、ファイルを残してエラーにする
    /// （接続していないドライブの資料など、読み直せない行を消さないように。呼び出し側が、あとで開き直す）。
    pub fn open(path: &Path) -> Result<Self> {
        #[cfg(test)]
        super::fault::read("open")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match Self::try_open(path) {
            Err(err) if is_corrupt(&err) => {
                let _ = remove_index_files(path);
                Self::try_open(path)
            }
            other => other,
        }
    }

    /// 作業用のスレッドが作った索引を、検索のために開く（壊れていても作り直さない）。
    /// 開いたときのファイルの世代を記録する（ファイルを消されたら、[`SearchIndex::is_current`] が false になる）。
    pub fn open_existing(path: &Path) -> Result<Self> {
        // 開くあいだにファイルを消されないようにする
        let epochs = EPOCHS.read().unwrap_or_else(|e| e.into_inner());
        let epoch = epoch_in(&epochs, &epoch_key(path));
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        substring::register(&conn)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            return Err(crate::CoreError::Other("索引の形が違います".into()));
        }
        Ok(Self {
            conn,
            path: Some(path.to_path_buf()),
            epoch,
            #[cfg(test)]
            lock_waits: None,
        })
    }

    /// この接続を開いたあとに、索引のファイルが消されていないか（消されていたら、開き直して検索する）。
    pub fn is_current(&self) -> bool {
        let epochs = EPOCHS.read().unwrap_or_else(|e| e.into_inner());
        self.path
            .as_deref()
            .is_none_or(|path| epoch_in(&epochs, &epoch_key(path)) == self.epoch)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None, 0)
    }

    fn try_open(path: &Path) -> Result<Self> {
        // 開くあいだにファイルを消されないようにし、開いたファイルの世代を記録する
        let epochs = EPOCHS.read().unwrap_or_else(|e| e.into_inner());
        let epoch = epoch_in(&epochs, &epoch_key(path));
        let conn = Connection::open(path)?;
        // 検索用の接続と重なっても、ロックが外れるのを待つ（待っても外れなければ、壊れていないエラーとして返す）
        conn.busy_timeout(BUSY_TIMEOUT)?;
        #[cfg(test)]
        let conn = {
            let mut conn = conn;
            if test_hooks::OPEN_WAITS.get().is_some() {
                conn.busy_handler(Some(|_| {
                    test_hooks::OPEN_WAITS.set(test_hooks::OPEN_WAITS.get().map(|n| n + 1));
                    false
                }))?;
            }
            conn
        };
        let ok: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if ok != "ok" {
            return Err(crate::CoreError::Other(CORRUPT.into()));
        }
        // 障害注入テストの一時索引だけ、コミットごとのディスクへの同期を省く。
        #[cfg(test)]
        if super::fault::active() {
            conn.pragma_update(None, "synchronous", "OFF")?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn, Some(path.to_path_buf()), epoch)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>, epoch: u64) -> Result<Self> {
        // 消した行の中身を、ファイルの空き領域に残さない
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        substring::register(&conn)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if version != SCHEMA_VERSION {
                match version {
                    SCHEMA_VERSION_WITHOUT_PAGES | SCHEMA_VERSION_WITHOUT_FTS => {}
                    SCHEMA_VERSION_WITHOUT_NOTES => tx.execute_batch(SCHEMA_NOTES)?,
                    _ => {
                        tx.execute_batch("DROP TABLE IF EXISTS docs; DROP TABLE IF EXISTS bindings; DROP TABLE IF EXISTS notes; DROP TABLE IF EXISTS pages;")?;
                        tx.execute_batch(SCHEMA)?;
                        tx.execute_batch(SCHEMA_NOTES)?;
                    }
                }
                // 前の版に戻して開いた索引には、ページの表と部分一致の索引が残っている。
                substring::drop_index(&tx, "pages")?;
                tx.execute_batch("DROP TABLE IF EXISTS pages;")?;
                tx.execute_batch(pages::SCHEMA)?;
                // 取り外したドライブの資料も検索できるように、保存済みの行から部分一致の索引を作る。
                substring::drop_index(&tx, "docs")?;
                substring::create(&tx, "docs", DOCS_FTS_COLUMNS)?;
                substring::drop_index(&tx, "notes")?;
                substring::create(&tx, "notes", NOTES_FTS_COLUMNS)?;
                substring::create(&tx, "pages", PAGES_FTS_COLUMNS)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        Ok(Self {
            conn,
            path,
            epoch,
            #[cfg(test)]
            lock_waits: None,
        })
    }

    /// ファイルを索引に入れる（あれば置き換える）。
    pub fn upsert(&self, folder: &Path, file: &FileEntry, content: &Extracted) -> Result<()> {
        #[cfg(test)]
        super::fault::write("upsert")?;
        let file_name = file
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let stem = file
            .path
            .file_stem()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let title = content.title.clone().unwrap_or(stem);
        self.conn.execute(
            "INSERT INTO docs (source, folder, path, title, file_name, body, norm_title, norm_name, norm_body, name_only, modified, size, online_only)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(path) DO UPDATE SET folder = excluded.folder, title = excluded.title, file_name = excluded.file_name,
               body = excluded.body, norm_title = excluded.norm_title, norm_name = excluded.norm_name, norm_body = excluded.norm_body,
               name_only = excluded.name_only, modified = excluded.modified, size = excluded.size,
               online_only = excluded.online_only",
            params![
                SOURCE_FOLDER,
                folder.to_string_lossy(),
                file.path.to_string_lossy(),
                title,
                file_name,
                content.body,
                normalize(&title),
                normalize(&file_name),
                normalize(&content.body),
                content.name_only,
                file.modified,
                file.size as i64,
                file.online_only,
            ],
        )?;
        Ok(())
    }

    /// フォルダの、いま索引にあるファイルと、その目印（更新日時・大きさ・クラウドにだけあるか）。
    pub fn known_files(&self, folder: &Path) -> Result<HashMap<PathBuf, Stamp>> {
        #[cfg(test)]
        super::fault::read("known_files")?;
        let mut stmt = self
            .conn
            .prepare("SELECT path, modified, size, online_only FROM docs WHERE folder = ?1")?;
        let rows = stmt.query_map([folder.to_string_lossy()], |row| {
            Ok((PathBuf::from(row.get::<_, String>(0)?), stamp_of(row, 1)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn remove_path(&self, path: &Path) -> Result<()> {
        self.remove_paths(&[path]).map(|_| ())
    }

    /// 複数のファイルの行を、1 つの書き込みで消す。
    pub(super) fn remove_paths(&self, paths: &[impl AsRef<Path>]) -> Result<usize> {
        #[cfg(test)]
        super::fault::write("remove_paths")?;
        match paths {
            [] => return Ok(0),
            [path] => {
                return Ok(self.conn.execute(
                    "DELETE FROM docs WHERE path = ?1",
                    [path.as_ref().to_string_lossy()],
                )?)
            }
            _ => {}
        }
        let paths = paths_json(paths.iter().map(AsRef::as_ref))?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let removed = Self::delete_docs(&tx, "path IN (SELECT value FROM json_each(?1))", &paths)?;
        tx.commit()?;
        Ok(removed)
    }

    /// フォルダのファイルを、すべて索引から消し、どの実体から読んだかの記録も消す（1 つの書き込みで行う）。
    /// 削除した資料と登録の合計行数を返す。
    pub fn remove_folder(&self, folder: &Path) -> Result<usize> {
        #[cfg(test)]
        super::fault::write("remove_folder")?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let folder = folder.to_string_lossy();
        let bindings = tx.execute("DELETE FROM bindings WHERE folder = ?1", [folder.as_ref()])?;
        let docs = Self::delete_docs(&tx, "folder = ?1", &folder)?;
        tx.commit()?;
        Ok(bindings + docs)
    }

    /// フォルダの行を、どの実体から読んだかの記録（なければ None）。
    pub fn binding(&self, folder: &Path) -> Result<Option<Binding>> {
        #[cfg(test)]
        super::fault::read("binding")?;
        let mut stmt = self
            .conn
            .prepare("SELECT place, root FROM bindings WHERE folder = ?1")?;
        let mut rows = stmt.query([folder.to_string_lossy()])?;
        Ok(match rows.next()? {
            Some(row) => Some(Binding {
                place: row.get(0)?,
                root: row.get(1)?,
            }),
            None => None,
        })
    }

    /// フォルダのそれまでの行をすべて消し、これから `binding` の実体から読むと記録する（1 つの書き込みで行う）。
    pub fn rebind(&self, folder: &Path, binding: &Binding) -> Result<()> {
        #[cfg(test)]
        super::fault::write("rebind")?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let folder = folder.to_string_lossy();
        Self::delete_docs(&tx, "folder = ?1", &folder)?;
        tx.execute(
            "INSERT INTO bindings (folder, place, root) VALUES (?1, ?2, ?3)
             ON CONFLICT(folder) DO UPDATE SET place = excluded.place, root = excluded.root",
            params![folder, binding.place, binding.root],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn delete_docs(tx: &Transaction<'_>, filter: &str, value: &str) -> Result<usize> {
        const BYTES: &str =
            "octet_length(norm_title) + octet_length(norm_name) + octet_length(norm_body)";
        Self::delete_rows(tx, "docs", BYTES, 256 * 1024, filter, value)
    }

    /// `table` の `filter` に当てはまる行を消し、その語を `{table}_fts` から取り除く。`bytes` は、行の正規化済みテキストの大きさの式で、
    /// 消す行の合計が `merge_bytes` 以上かつ全体の 1% 以上のときは、FTS5 のセグメントを統合する。
    /// 呼び出し側が書き込みを確定しなければ（失敗や終了）、行と `secure-delete` の設定は元のまま残る。
    fn delete_rows(
        tx: &Transaction<'_>,
        table: &str,
        bytes: &str,
        merge_bytes: usize,
        filter: &str,
        value: &str,
    ) -> Result<usize> {
        let merge: bool = tx.query_row(
            &format!(
                "WITH sizes AS NOT MATERIALIZED (
                 SELECT *, {bytes} AS bytes FROM {table}
             ), removed AS (
                 SELECT coalesce(sum(bytes), 0) AS bytes FROM sizes WHERE {filter}
             )
             SELECT CASE WHEN bytes >= ?2 THEN bytes * 100 >= (SELECT sum(bytes) FROM sizes)
                         ELSE 0 END FROM removed"
            ),
            params![value, merge_bytes as i64],
            |row| row.get(0),
        )?;
        if merge {
            // 削除する語を記録し、行ごとの葉ページの書き換えを省く。
            tx.execute(
                &format!("INSERT INTO {table}_fts({table}_fts, rank) VALUES ('secure-delete', 0)"),
                [],
            )?;
        }
        let removed = tx.execute(&format!("DELETE FROM {table} WHERE {filter}"), [value])?;
        if merge {
            // 全セグメントを統合して削除した語を取り除き、設定を戻してからコミットする。
            tx.execute_batch(&format!(
                "INSERT INTO {table}_fts({table}_fts) VALUES ('optimize');
                 INSERT INTO {table}_fts({table}_fts, rank) VALUES ('secure-delete', 1);"
            ))?;
        }
        Ok(removed)
    }

    /// フォルダの行を、出どころを確かめられないものにする（検索に出さない。行は、あとで消す）。
    pub fn unbind(&self, folder: &Path) -> Result<()> {
        #[cfg(test)]
        super::fault::write("unbind")?;
        self.conn.execute(
            "DELETE FROM bindings WHERE folder = ?1",
            [folder.to_string_lossy()],
        )?;
        Ok(())
    }

    /// フォルダの、索引に残っている行の数（出どころを確かめられない行も数える）。
    pub fn stored_rows(&self, folder: &Path) -> Result<usize> {
        #[cfg(test)]
        super::fault::read("stored_rows")?;
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM docs WHERE folder = ?1",
            [folder.to_string_lossy()],
            |row| row.get::<_, i64>(0),
        )? as usize)
    }

    /// 索引を空にする。消した内容が、本体と `-wal` のファイルに残らないところまで済ませる。
    pub fn clear(&self) -> Result<()> {
        #[cfg(test)]
        super::fault::write("clear")?;
        let tx = self.conn.unchecked_transaction()?;
        substring::drop_index(&tx, "docs")?;
        substring::drop_index(&tx, "notes")?;
        substring::drop_index(&tx, "pages")?;
        tx.execute_batch(
            "DELETE FROM docs; DELETE FROM bindings; DELETE FROM notes; DELETE FROM pages;",
        )?;
        substring::create(&tx, "docs", DOCS_FTS_COLUMNS)?;
        substring::create(&tx, "notes", NOTES_FTS_COLUMNS)?;
        substring::create(&tx, "pages", PAGES_FTS_COLUMNS)?;
        tx.commit()?;
        // 空き領域を詰めてから、書き込みの途中の内容（-wal）を本体に反映して空にする
        self.conn.execute_batch("VACUUM;")?;
        self.truncate_wal()
    }

    /// 書き込みの途中の内容（-wal）を本体に反映して空にし、消した内容を残さない。
    /// ほかの接続が読み書きしていて済ませられなければ、エラーにする。
    fn truncate_wal(&self) -> Result<()> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        if busy != 0 {
            return Err(crate::CoreError::Other(
                "索引の書き込みを、ファイルに反映できません".into(),
            ));
        }
        Ok(())
    }

    /// 接続を閉じる（閉じられないときはエラー）。
    pub fn close(self) -> Result<()> {
        self.conn.close().map_err(|(_, err)| err)?;
        Ok(())
    }

    /// そのパスのファイルの、索引にある目印（なければ None）。
    pub fn stamp(&self, path: &Path) -> Result<Option<Stamp>> {
        #[cfg(test)]
        super::fault::read("stamp")?;
        let mut stmt = self
            .conn
            .prepare("SELECT modified, size, online_only FROM docs WHERE path = ?1")?;
        let mut rows = stmt.query([path.to_string_lossy()])?;
        Ok(match rows.next()? {
            Some(row) => Some(stamp_of(row, 0)?),
            None => None,
        })
    }

    /// フォルダの、検索に出す行の数（出どころを確かめられない行は数えない）。
    pub fn count_folder(&self, folder: &Path) -> Result<usize> {
        self.count_folder_excluding(folder, std::iter::empty(), None)
    }

    pub(super) fn count_folder_excluding<'a>(
        &self,
        folder: &Path,
        excluded: impl IntoIterator<Item = &'a Path>,
        verified: Option<&HashSet<PathBuf>>,
    ) -> Result<usize> {
        #[cfg(test)]
        super::fault::count(folder)?;
        if let Some(verified) = verified {
            return Ok(self.conn.query_row(
                "SELECT COUNT(*) FROM docs WHERE folder = ?1 AND folder IN (SELECT folder FROM bindings)
                 AND path IN (SELECT value FROM json_each(?2))
                 AND path NOT IN (SELECT value FROM json_each(?3))",
                params![folder.to_string_lossy(), paths_json(verified.iter().map(PathBuf::as_path))?, paths_json(excluded)?],
                |row| row.get::<_, i64>(0),
            )? as usize);
        }
        // 除外がなければ path を参照せず、docs_folder の索引だけで行を数える。
        let mut excluded = excluded.into_iter().peekable();
        if excluded.peek().is_none() {
            return Ok(self.conn.query_row(
                "SELECT COUNT(*) FROM docs WHERE folder = ?1 AND folder IN (SELECT folder FROM bindings)",
                [folder.to_string_lossy()],
                |row| row.get::<_, i64>(0),
            )? as usize);
        }
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM docs WHERE folder = ?1 AND folder IN (SELECT folder FROM bindings)
             AND path NOT IN (SELECT value FROM json_each(?2))",
            params![folder.to_string_lossy(), paths_json(excluded)?],
            |row| row.get::<_, i64>(0),
        )? as usize)
    }

    pub fn count(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get::<_, i64>(0))?
            as usize)
    }

    /// 索引に行か記録があるフォルダ。
    pub fn folders(&self) -> Result<Vec<PathBuf>> {
        #[cfg(test)]
        super::fault::read("folders")?;
        let mut stmt = self.conn.prepare(
            "SELECT folder FROM docs WHERE source = ?1 UNION SELECT folder FROM bindings",
        )?;
        let rows = stmt.query_map([SOURCE_FOLDER], |row| {
            Ok(PathBuf::from(row.get::<_, String>(0)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// そのパスのファイルが索引にあるか。
    pub fn contains(&self, path: &Path) -> Result<bool> {
        #[cfg(test)]
        super::fault::read("contains")?;
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM docs WHERE path = ?1",
            [path.to_string_lossy()],
            |row| row.get::<_, i64>(0),
        )? > 0)
    }

    pub(super) fn contains_bound_file(
        &self,
        path: &Path,
        folder: &Path,
        binding: &Binding,
    ) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM docs JOIN bindings USING (folder)
                WHERE docs.path = ?1 AND docs.folder = ?2 AND docs.source = ?3
                  AND bindings.place = ?4 AND bindings.root = ?5
            )",
            params![
                path.to_string_lossy(),
                folder.to_string_lossy(),
                SOURCE_FOLDER,
                binding.place,
                binding.root
            ],
            |row| row.get(0),
        )?)
    }

    /// 検索語のどれかを、題名・ファイル名・中身に含む資料を、よく一致する順に `limit` 件まで返す。
    /// 並びは、一致した検索語の数、題名かファイル名に一致したか、更新日時の新しさの順。
    /// どの実体から読んだかの記録がないフォルダの行（出どころを確かめられない行）は返さない。
    /// 消去待ちの索引（[`suspend_search`]）と、索引のファイルを消す前に開いた接続からは、何も返さない
    /// （開き直した接続で検索する）。
    pub fn search(&self, terms: &[String], limit: usize) -> Result<Vec<Hit>> {
        self.search_scoped(terms, None, &[], &HashMap::new(), limit)
    }

    /// [`SearchIndex::search`] と同じく探し、`scope` のフォルダの行だけを返す。`scope` は、いま登録しているフォルダと、
    /// その足したときの実体（索引の記録 `bindings.place` と同じ形）の組。記録の実体が一致するフォルダの行だけを、
    /// 件数を絞る前に選ぶ（外したフォルダ・別の実体を同じパスに登録し直したフォルダの古い行で、上限を埋めないように）。
    pub fn search_in(
        &self,
        terms: &[String],
        scope: &[(String, String)],
        limit: usize,
    ) -> Result<Vec<Hit>> {
        self.search_in_excluding(terms, scope, &[], &HashMap::new(), limit)
    }

    pub(super) fn search_in_excluding(
        &self,
        terms: &[String],
        scope: &[(String, String)],
        excluded: &[PathBuf],
        verified: &HashMap<PathBuf, HashSet<PathBuf>>,
        limit: usize,
    ) -> Result<Vec<Hit>> {
        self.search_scoped(terms, Some(scope), excluded, verified, limit)
    }

    fn search_scoped(
        &self,
        terms: &[String],
        scope: Option<&[(String, String)]>,
        excluded: &[PathBuf],
        verified: &HashMap<PathBuf, HashSet<PathBuf>>,
        limit: usize,
    ) -> Result<Vec<Hit>> {
        // 検索を終えるまで、索引のファイルを消させない
        let epochs = EPOCHS.read().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = self.path.as_deref() {
            if epoch_in(&epochs, &epoch_key(path)) != self.epoch || is_search_suspended(path) {
                return Ok(Vec::new());
            }
        }
        let mut terms: Vec<String> = terms
            .iter()
            .map(|t| normalize(t.trim()))
            .filter(|t| !t.is_empty())
            .collect();
        terms.sort();
        terms.dedup();
        if terms.is_empty() || limit == 0 || scope.is_some_and(<[_]>::is_empty) {
            return Ok(Vec::new());
        }
        let n = terms.len();
        let any = |i: usize| {
            format!("(instr(docs.norm_title, ?{i}) > 0 OR instr(docs.norm_name, ?{i}) > 0 OR instr(docs.norm_body, ?{i}) > 0)")
        };
        let in_name = |i: usize| {
            format!("(instr(docs.norm_title, ?{i}) > 0 OR instr(docs.norm_name, ?{i}) > 0)")
        };
        let matched = (1..=n).map(any).collect::<Vec<_>>().join(" + ");
        let named = (1..=n).map(in_name).collect::<Vec<_>>().join(" OR ");
        let bound = match scope {
            None => "SELECT folder FROM bindings".to_string(),
            Some(scope) => {
                let pairs = (0..scope.len())
                    .map(|j| {
                        format!(
                            "(folder = ?{} AND place = ?{})",
                            n + 2 * j + 1,
                            n + 2 * j + 2
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" OR ");
                format!("SELECT folder FROM bindings WHERE {pairs}")
            }
        };
        let scope = scope.unwrap_or_default();
        let query_parameter = n + 2 * scope.len() + 1;
        let excluded_parameter = query_parameter + 1;
        // FTS5 で絞ってから、元の列で一致と順位を確かめる。同順位の行はフォルダ索引の順を保つ。
        let sql = format!(
            "SELECT path, folder, title, file_name, body, name_only, modified, matched, named FROM (
               SELECT id, path, folder, title, file_name, body, name_only, modified, ({matched}) AS matched, ({named}) AS named
               FROM docs_fts CROSS JOIN docs ON docs.id = docs_fts.rowid
               WHERE docs_fts MATCH ?{query_parameter} AND folder IN ({bound})
                 AND docs.path NOT IN (SELECT value FROM json_each(?{excluded_parameter}))
                 AND (docs.folder NOT IN (SELECT value FROM json_each(?)) OR docs.path IN (SELECT value FROM json_each(?)))
             ) WHERE matched > 0 ORDER BY matched DESC, named DESC, modified DESC, folder, id LIMIT {limit}"
        );
        let query = substring::query(&terms);
        let excluded = paths_json(excluded.iter().map(PathBuf::as_path))?;
        let pending = paths_json(verified.keys().map(PathBuf::as_path))?;
        let confirmed = paths_json(verified.values().flatten().map(PathBuf::as_path))?;
        let values: Vec<&str> = terms
            .iter()
            .map(String::as_str)
            .chain(
                scope
                    .iter()
                    .flat_map(|(folder, place)| [folder.as_str(), place.as_str()]),
            )
            .chain(std::iter::once(query.as_str()))
            .chain([excluded.as_str(), pending.as_str(), confirmed.as_str()])
            .collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
            let name_only: bool = row.get(5)?;
            let body: String = row.get(4)?;
            let cut = if name_only {
                None
            } else {
                cut_excerpt(&body, &terms, EXCERPT_CHARS)
            };
            Ok(Hit {
                path: PathBuf::from(row.get::<_, String>(0)?),
                folder: PathBuf::from(row.get::<_, String>(1)?),
                title: row.get(2)?,
                file_name: row.get(3)?,
                send_excerpt: cut.as_ref().map(|c| c.send.clone()),
                excerpt: cut.map(|c| c.text),
                modified: row.get(6)?,
                matched_terms: row.get::<_, i64>(7)? as usize,
                named: row.get(8)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

/// 索引に入れる、Kiroscribe の過去のノート 1 件（題名・自分のメモ・議事録・文字起こし）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteDoc {
    pub note_id: String,
    pub title: String,
    pub created_at: i64,
    pub memo: String,
    pub minutes: String,
    pub transcript: String,
}

/// 過去のノートの、一致した部分の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotePart {
    Memo,
    Minutes,
    Transcript,
}

impl NotePart {
    pub fn label(self) -> &'static str {
        match self {
            NotePart::Memo => "メモ",
            NotePart::Minutes => "議事録",
            NotePart::Transcript => "文字起こし",
        }
    }
}

/// 検索で見つかった過去のノート。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteHit {
    pub note_id: String,
    pub title: String,
    pub created_at: i64,
    /// 一致した部分の前後と、その部分の種類（題名だけに一致したときは None）
    pub excerpt: Option<(NotePart, String)>,
    /// AI に送る抜粋（[`Hit::send_excerpt`] と同じ作り方）
    pub send_excerpt: Option<String>,
    pub matched_terms: usize,
    /// 題名に一致したか
    pub in_title: bool,
}

impl SearchIndex {
    /// ノートを索引に入れる（あれば置き換える）。
    pub fn upsert_note(&self, note: &NoteDoc) -> Result<()> {
        #[cfg(test)]
        super::fault::write("upsert_note")?;
        self.conn.execute(
            "INSERT INTO notes (note_id, title, created_at, memo, minutes, transcript, norm_title, norm_memo, norm_minutes, norm_transcript)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(note_id) DO UPDATE SET title = excluded.title, created_at = excluded.created_at, memo = excluded.memo,
               minutes = excluded.minutes, transcript = excluded.transcript, norm_title = excluded.norm_title,
               norm_memo = excluded.norm_memo, norm_minutes = excluded.norm_minutes, norm_transcript = excluded.norm_transcript",
            params![
                note.note_id,
                note.title,
                note.created_at,
                note.memo,
                note.minutes,
                note.transcript,
                normalize(&note.title),
                normalize(&note.memo),
                normalize(&note.minutes),
                normalize(&note.transcript),
            ],
        )?;
        Ok(())
    }

    pub fn remove_note(&self, note_id: &str) -> Result<()> {
        #[cfg(test)]
        super::fault::write("remove_note")?;
        self.conn
            .execute("DELETE FROM notes WHERE note_id = ?1", [note_id])?;
        Ok(())
    }

    /// ノートの索引を空にする。
    pub fn clear_notes(&self) -> Result<()> {
        #[cfg(test)]
        super::fault::write("clear_notes")?;
        let tx = self.conn.unchecked_transaction()?;
        substring::drop_index(&tx, "notes")?;
        tx.execute("DELETE FROM notes", [])?;
        substring::create(&tx, "notes", NOTES_FTS_COLUMNS)?;
        tx.commit()?;
        Ok(())
    }

    pub fn count_notes(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get::<_, i64>(0))?
            as usize)
    }

    /// 索引に入っているノートの ID。
    pub fn note_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT note_id FROM notes")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// 検索語のどれかを、題名・自分のメモ・議事録・文字起こしに含むノート（`exclude` のノートは除く）。
    /// 並びは、一致した検索語の数、題名に一致したか、作成日時の新しさの順。
    /// 資料の検索（[`SearchIndex::search`]）と同じく、消去待ちの索引と、古い世代の接続からは何も返さない。
    pub fn search_notes(
        &self,
        terms: &[String],
        exclude: &[String],
        limit: usize,
    ) -> Result<Vec<NoteHit>> {
        self.search_notes_by(terms, exclude, limit, |_| ())
    }

    /// [`SearchIndex::search_notes`] と同じく探し、一致したすべてのノートを `key` の大きい順に並べてから `limit` 件にする
    /// （`key` が同じものは、[`SearchIndex::search_notes`] の並び）。抜粋は、残したノートにだけ作る。
    pub fn search_notes_by<K: Ord>(
        &self,
        terms: &[String],
        exclude: &[String],
        limit: usize,
        key: impl Fn(&NoteHit) -> K,
    ) -> Result<Vec<NoteHit>> {
        // 検索を終えるまで、索引のファイルを消させない
        let epochs = EPOCHS.read().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = self.path.as_deref() {
            if epoch_in(&epochs, &epoch_key(path)) != self.epoch || is_search_suspended(path) {
                return Ok(Vec::new());
            }
        }
        let mut terms: Vec<String> = terms
            .iter()
            .map(|t| normalize(t.trim()))
            .filter(|t| !t.is_empty())
            .collect();
        terms.sort();
        terms.dedup();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let n = terms.len();
        let any = |i: usize| {
            format!("(instr(notes.norm_title, ?{i}) > 0 OR instr(notes.norm_memo, ?{i}) > 0 OR instr(notes.norm_minutes, ?{i}) > 0 OR instr(notes.norm_transcript, ?{i}) > 0)")
        };
        let matched = (1..=n).map(any).collect::<Vec<_>>().join(" + ");
        let titled = (1..=n)
            .map(|i| format!("instr(notes.norm_title, ?{i}) > 0"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let excluded = if exclude.is_empty() {
            String::new()
        } else {
            format!(
                "AND note_id NOT IN ({})",
                (n + 1..=n + exclude.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let query_parameter = n + exclude.len() + 1;
        // 一致したノートは、本文を読まずにすべて並べる（時期の手がかりで上げるノートを、件数の上限で落とさないように）
        let sql = format!(
            "SELECT note_id, title, created_at, matched, titled FROM (
               SELECT notes.rowid AS id, note_id, title, created_at, ({matched}) AS matched, ({titled}) AS titled
               FROM notes_fts CROSS JOIN notes ON notes.rowid = notes_fts.rowid
               WHERE notes_fts MATCH ?{query_parameter} {excluded}
             ) WHERE matched > 0 ORDER BY matched DESC, titled DESC, created_at DESC, id"
        );
        let query = substring::query(&terms);
        let values: Vec<&str> = terms
            .iter()
            .chain(exclude)
            .map(String::as_str)
            .chain(std::iter::once(query.as_str()))
            .collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
            Ok(NoteHit {
                note_id: row.get(0)?,
                title: row.get(1)?,
                created_at: row.get(2)?,
                excerpt: None,
                send_excerpt: None,
                matched_terms: row.get::<_, i64>(3)? as usize,
                in_title: row.get(4)?,
            })
        })?;
        let mut hits: Vec<NoteHit> = rows.collect::<std::result::Result<_, _>>()?;
        // 並べ替えは安定なので、鍵が同じものは、一致した検索語の数などの並びのまま
        hits.sort_by_cached_key(|hit| std::cmp::Reverse(key(hit)));
        hits.truncate(limit);
        let mut body = self
            .conn
            .prepare("SELECT memo, minutes, transcript FROM notes WHERE note_id = ?1")?;
        for hit in &mut hits {
            let parts = body.query_row([&hit.note_id], |row| {
                Ok([
                    (NotePart::Memo, row.get::<_, String>(0)?),
                    (NotePart::Minutes, row.get::<_, String>(1)?),
                    (NotePart::Transcript, row.get::<_, String>(2)?),
                ])
            })?;
            if let Some((part, cut)) = note_excerpt(&parts, &terms) {
                hit.excerpt = Some((part, cut.text));
                hit.send_excerpt = Some(cut.send);
            }
        }
        Ok(hits)
    }
}

/// 一致した語が最も集まっている部分（600 文字の中の一致の多さで比べる。同じならメモ・議事録・文字起こしの順に優先）の抜粋。
fn note_excerpt(parts: &[(NotePart, String)], terms: &[String]) -> Option<(NotePart, Excerpt)> {
    parts
        .iter()
        .filter_map(|(part, text)| {
            let (score, cut) = scored_excerpt(text, terms, EXCERPT_CHARS)?;
            (score.0 > 0).then_some((score, *part, cut))
        })
        .max_by_key(|(score, part, _)| (*score, std::cmp::Reverse(*part as u8)))
        .map(|(_, part, cut)| (part, cut))
}

/// 切り出した抜粋: 画面に出すもの（`text`）と、AI に送るもの（`send`。URL のクエリとフラグメントを除いたもの）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub text: String,
    pub send: String,
}

/// 抜粋の範囲の一致の多さ（異なる検索語の数、一致の数）。大きいほど、よく一致している。
type Score = (usize, usize);

/// 中身のうち、検索語（正規化したもの）が最も集まっている部分の前後を、`max_chars` 文字までで返す。
/// 中身に検索語がなければ（題名やファイル名だけに一致したとき）、先頭から返す。
pub fn excerpt(body: &str, terms: &[String], max_chars: usize) -> Option<String> {
    cut_excerpt(body, terms, max_chars).map(|cut| cut.text)
}

/// [`excerpt`] と同じ範囲を、画面に出す形と AI に送る形の両方で返す。
pub fn cut_excerpt(body: &str, terms: &[String], max_chars: usize) -> Option<Excerpt> {
    scored_excerpt(body, terms, max_chars).map(|(_, cut)| cut)
}

/// 抜粋と、その範囲の一致の多さ。
fn scored_excerpt(body: &str, terms: &[String], max_chars: usize) -> Option<(Score, Excerpt)> {
    // 空白をまとめてから切り出す（空白が続く部分で、文字数の上限を使い切らないように）
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let original: Vec<char> = body.chars().collect();
    if original.is_empty() {
        return None;
    }
    let (normalized, map) = normalize_with_map(&body);
    let normalized: Vec<char> = normalized.chars().collect();
    let needles: Vec<Vec<char>> = terms.iter().map(|term| term.chars().collect()).collect();
    // 一致した位置（元の文字の位置。始まりと終わり）と、どの検索語かを、始まりの順に作り、幅 `max_chars` の窓で数える
    // （一致の数に上限を付けず、本文の終わりまで、最も集まっている部分を探す。窓から出た一致は捨てる）
    let mut window = Densest::new(terms.len(), max_chars);
    // 語ごとに、次に一致を探してよい位置（同じ語の一致は重ねない）
    let mut next_at = vec![0usize; needles.len()];
    let mut at_once: Vec<(usize, usize, usize)> = Vec::new();
    for i in 0..normalized.len() {
        at_once.clear();
        for (index, needle) in needles.iter().enumerate() {
            if needle.is_empty() || i < next_at[index] || i + needle.len() > normalized.len() {
                continue;
            }
            if normalized[i..i + needle.len()] == needle[..] {
                let end = map.get(i + needle.len()).copied().unwrap_or(original.len());
                at_once.push((map[i], end, index));
                next_at[index] = i + needle.len();
            }
        }
        at_once.sort();
        for &hit in &at_once {
            window.push(hit);
        }
    }
    let (score, start, end) = match window.finish() {
        None => ((0, 0), 0, original.len().min(max_chars)),
        Some((score, from, to)) => {
            let center = (from + to) / 2;
            let start = center.saturating_sub(max_chars / 2);
            let end = (start + max_chars).min(original.len());
            (score, end.saturating_sub(max_chars), end)
        }
    };
    // 前後の空白を除く
    let mut start = start;
    let mut end = end;
    while start < end && original[start].is_whitespace() {
        start += 1;
    }
    while end > start && original[end - 1].is_whitespace() {
        end -= 1;
    }
    if start == end {
        return None;
    }
    // URL は本文の中で見つける（抜粋の端で URL が切れても、クエリとフラグメントを送らないように）
    let spans = url::query_spans(&original);
    let text: String = original[start..end].iter().collect();
    let send = url::without_spans(&original, start, end, &spans)
        .trim()
        .to_string();
    Some((score, Excerpt { text, send }))
}

/// 幅 `max_chars` の中に入る一致の並びのうち、異なる検索語の数、一致の数の順に最も多いもの（同じなら最初のもの）を、
/// 始まりの順に届く一致から求める。窓は、先頭の一致から、終わりが先頭の始まりから `max_chars` 以内の一致まで。
/// 窓に入らなくなった先頭の一致は、その窓の多さを比べてから捨てる（持つのは、窓の中の一致だけ）。
struct Densest {
    max_chars: usize,
    window: std::collections::VecDeque<(usize, usize, usize)>,
    counts: Vec<usize>,
    distinct: usize,
    /// これまでで最も多い窓（多さ、最初の一致の始まり、最後の一致の終わり）
    best: Option<(Score, usize, usize)>,
}

impl Densest {
    fn new(terms: usize, max_chars: usize) -> Self {
        Self {
            max_chars,
            window: std::collections::VecDeque::new(),
            counts: vec![0; terms],
            distinct: 0,
            best: None,
        }
    }

    fn push(&mut self, hit: (usize, usize, usize)) {
        while let Some(&first) = self.window.front() {
            if hit.1.saturating_sub(first.0) <= self.max_chars {
                break;
            }
            self.close_first();
        }
        self.counts[hit.2] += 1;
        if self.counts[hit.2] == 1 {
            self.distinct += 1;
        }
        self.window.push_back(hit);
    }

    /// 先頭の一致から始まる窓の多さを比べ、先頭の一致を捨てる。
    fn close_first(&mut self) {
        let (Some(&first), Some(&last)) = (self.window.front(), self.window.back()) else {
            return;
        };
        let score = (self.distinct, self.window.len());
        if self.best.is_none_or(|(b, _, _)| score > b) {
            self.best = Some((score, first.0, last.1.max(first.1)));
        }
        self.window.pop_front();
        self.counts[first.2] -= 1;
        if self.counts[first.2] == 0 {
            self.distinct -= 1;
        }
    }

    fn finish(mut self) -> Option<(Score, usize, usize)> {
        while !self.window.is_empty() {
            self.close_first();
        }
        self.best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::extract::Kind;

    fn note(
        id: &str,
        title: &str,
        created_at: i64,
        memo: &str,
        minutes: &str,
        transcript: &str,
    ) -> NoteDoc {
        NoteDoc {
            note_id: id.into(),
            title: title.into(),
            created_at,
            memo: memo.into(),
            minutes: minutes.into(),
            transcript: transcript.into(),
        }
    }

    // [IDX-016][IDX-019]
    #[test]
    fn notes_are_searched_in_title_memo_minutes_and_transcript() {
        let index = SearchIndex::open_in_memory().unwrap();
        index
            .upsert_note(&note("a", "予算の定例", 100, "- 予算の確認", "", ""))
            .unwrap();
        index
            .upsert_note(&note("b", "週次", 200, "", "## 決定事項\n- 予算はＡ案", ""))
            .unwrap();
        index
            .upsert_note(&note("c", "採用", 300, "", "", "予算の話をしました"))
            .unwrap();
        index
            .upsert_note(&note("rec", "録音中", 400, "予算", "", ""))
            .unwrap();
        let hits = index
            .search_notes(&terms(&["予算"]), &["rec".to_string()], 8)
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.note_id.as_str()).collect();
        assert_eq!(
            ids,
            ["a", "c", "b"],
            "題名に一致したもの、作成日時の新しいものの順。録音中のノートは除く"
        );
        let kind = |id: &str| {
            hits.iter()
                .find(|h| h.note_id == id)
                .unwrap()
                .excerpt
                .as_ref()
                .map(|(p, _)| p.label())
        };
        assert_eq!(kind("a"), Some("メモ"));
        assert_eq!(kind("b"), Some("議事録"));
        assert_eq!(kind("c"), Some("文字起こし"));
        assert!(hits[2].excerpt.as_ref().unwrap().1.contains("予算はＡ案"));
        // 題名だけに一致したら、抜粋はない
        assert_eq!(
            index.search_notes(&terms(&["定例"]), &[], 8).unwrap()[0].excerpt,
            None
        );

        index.remove_note("a").unwrap();
        assert_eq!(index.count_notes().unwrap(), 3);
        index.clear_notes().unwrap();
        assert_eq!(index.count_notes().unwrap(), 0);
    }

    fn entry(path: &str, modified: i64) -> FileEntry {
        FileEntry {
            path: PathBuf::from(path),
            kind: Kind::Text,
            modified,
            size: 1,
            online_only: false,
        }
    }

    fn content(title: Option<&str>, body: &str) -> Extracted {
        Extracted {
            title: title.map(str::to_string),
            body: body.into(),
            name_only: false,
        }
    }

    fn terms(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn bound(index: &SearchIndex, folder: &str) {
        index
            .rebind(
                Path::new(folder),
                &Binding {
                    place: "p".into(),
                    root: "r".into(),
                },
            )
            .unwrap();
    }

    fn paths(hits: &[Hit]) -> Vec<String> {
        hits.iter()
            .map(|h| h.path.to_string_lossy().to_string())
            .collect()
    }

    /// クラウドにだけあるかが変わったら、更新日時と大きさが同じでも、目印が変わる（読み直す）。
    // [IDX-060]
    #[test]
    fn stamp_includes_whether_the_file_is_online_only() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        let mut file = entry("/r/a.txt", 5);
        file.online_only = true;
        index
            .upsert(folder, &file, &Extracted::name_only())
            .unwrap();
        assert_eq!(index.stamp(&file.path).unwrap(), Some((5, 1, true)));
        assert_eq!(index.known_files(folder).unwrap()[&file.path], (5, 1, true));
        file.online_only = false;
        assert_ne!(
            index.stamp(&file.path).unwrap(),
            Some(stamp_of_file(&file)),
            "手元に来たら読み直す"
        );
    }

    // [IDX-013]
    #[test]
    fn substring_search_ignores_case_and_width() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        index
            .upsert(
                folder,
                &entry("/r/規程.txt", 1),
                &content(None, "経費の精算は月末までに申請する"),
            )
            .unwrap();
        index
            .upsert(
                folder,
                &entry("/r/VPN.md", 2),
                &content(Some("ＶＰＮの設定"), "社内の Wiki を見る"),
            )
            .unwrap();
        index
            .upsert(
                folder,
                &entry("/r/無関係.txt", 3),
                &content(None, "昼食の予定"),
            )
            .unwrap();

        assert_eq!(
            paths(&index.search(&terms(&["精算"]), 8).unwrap()),
            ["/r/規程.txt"],
            "2 文字の語も部分一致で探せる"
        );
        assert_eq!(
            paths(&index.search(&terms(&["vpn"]), 8).unwrap()),
            ["/r/VPN.md"],
            "全角の題名に小文字の半角で一致"
        );
        assert_eq!(
            paths(&index.search(&terms(&["ＷＩＫＩ"]), 8).unwrap()),
            ["/r/VPN.md"],
            "中身に全角の大文字で一致"
        );
        assert_eq!(
            paths(&index.search(&terms(&["規程"]), 8).unwrap()),
            ["/r/規程.txt"],
            "ファイル名に一致"
        );
        assert!(index
            .search(&terms(&["どこにもない"]), 8)
            .unwrap()
            .is_empty());
        assert!(index.search(&terms(&["  "]), 8).unwrap().is_empty());
    }

    // [IDX-013][IDX-014][IDX-016]
    #[test]
    fn substring_index_limits_scoring_to_candidates() {
        use rusqlite::functions::FunctionFlags;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let index = SearchIndex::open_in_memory().unwrap();
        for folder in ["/a", "/b"] {
            bound(&index, folder);
        }
        for i in 0..256 {
            index
                .upsert(
                    Path::new("/a"),
                    &entry(&format!("/a/{i}.txt"), i),
                    &content(None, "週次定例"),
                )
                .unwrap();
            index
                .upsert_note(&note(&format!("other-{i}"), "定例", i, "週次定例", "", ""))
                .unwrap();
        }
        let matching_body = "ＡＢ 📄 項\"目";
        for path in ["/b/b.txt", "/a/z.txt", "/a/y.txt"] {
            index
                .upsert(
                    Path::new(path).parent().unwrap(),
                    &entry(path, 4),
                    &content(None, matching_body),
                )
                .unwrap();
        }
        index
            .upsert_note(&note("new", "定例", 4, "", "ab", "📄 項\"目"))
            .unwrap();
        index
            .upsert_note(&note("old", "定例", 1, matching_body, "", ""))
            .unwrap();
        let single = terms(&["📄"]);
        assert_eq!(index.search(&single, 8).unwrap().len(), 3);
        assert_eq!(index.search_notes(&single, &[], 8).unwrap().len(), 2);

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        index
            .conn
            .create_scalar_function("instr", 2, FunctionFlags::SQLITE_UTF8, move |ctx| {
                observed.fetch_add(1, Ordering::Relaxed);
                Ok(i64::from(
                    ctx.get_raw(0).as_str()?.contains(ctx.get_raw(1).as_str()?),
                ))
            })
            .unwrap();

        let query = terms(&["ＡＢ", "📄", "項\"目"]);
        let docs = index.search(&query, 2).unwrap();
        assert_eq!(paths(&docs), ["/a/z.txt", "/a/y.txt"]);
        assert!(docs.iter().all(|hit| hit.matched_terms == 3));
        let docs_calls = calls.swap(0, Ordering::Relaxed);
        assert!(
            (1..256).contains(&docs_calls),
            "資料の一致判定を {docs_calls} 回呼びました"
        );

        let notes = index.search_notes(&query, &["new".into()], 2).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            (notes[0].note_id.as_str(), notes[0].matched_terms),
            ("old", 3)
        );
        let notes_calls = calls.load(Ordering::Relaxed);
        assert!(
            (1..256).contains(&notes_calls),
            "ノートの一致判定を {notes_calls} 回呼びました"
        );
    }

    fn matches_substring(index: &SearchIndex, table: &str, term: &str) -> bool {
        index
            .conn
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {table} MATCH ?1)"),
                [substring::query(&terms(&[term]))],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    }

    // [IDX-101][IDX-123]
    #[test]
    fn substring_index_tracks_updates_and_removals_after_clearing() {
        for clear_all in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE);
            let index = SearchIndex::open(&path).unwrap();
            let folder = Path::new("/r");
            let file = entry("/r/a.txt", 1);
            bound(&index, "/r");
            index
                .upsert(folder, &file, &content(None, "消去前"))
                .unwrap();
            index
                .upsert_note(&note("n", "消去前", 1, "", "", ""))
                .unwrap();
            let reader = SearchIndex::open_existing(&path).unwrap();
            assert!(matches_substring(&reader, "docs_fts", "消去前"));
            assert!(matches_substring(&reader, "notes_fts", "消去前"));

            if clear_all {
                index.clear().unwrap();
                assert_eq!(index.binding(folder).unwrap(), None);
                bound(&index, "/r");
            } else {
                index.clear_notes().unwrap();
                assert_eq!(index.count_folder(folder).unwrap(), 1);
            }
            assert_eq!(matches_substring(&reader, "docs_fts", "消去前"), !clear_all);
            assert!(!matches_substring(&reader, "notes_fts", "消去前"));

            let new_file = entry("/r/b.txt", 1);
            index
                .upsert(folder, &new_file, &content(None, "旧予算"))
                .unwrap();
            index
                .upsert_note(&note("n", "旧予算", 1, "", "", ""))
                .unwrap();
            assert!(matches_substring(&reader, "docs_fts", "旧予算"));
            assert!(matches_substring(&reader, "notes_fts", "旧予算"));

            index
                .upsert(folder, &new_file, &content(None, "新予算"))
                .unwrap();
            index
                .upsert_note(&note("n", "新予算", 1, "", "", ""))
                .unwrap();
            assert!(!matches_substring(&reader, "docs_fts", "旧予算"));
            assert!(!matches_substring(&reader, "notes_fts", "旧予算"));
            assert!(matches_substring(&reader, "docs_fts", "新予算"));
            assert!(matches_substring(&reader, "notes_fts", "新予算"));

            index.remove_path(&new_file.path).unwrap();
            index.remove_note("n").unwrap();
            assert!(!matches_substring(&reader, "docs_fts", "新予算"));
            assert!(!matches_substring(&reader, "notes_fts", "新予算"));
        }
    }

    #[test]
    fn failed_clear_restores_the_rows_and_substring_indexes() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        index
            .upsert(folder, &entry("/r/a.txt", 1), &content(None, "予算"))
            .unwrap();
        index
            .upsert_note(&note("n", "経費", 1, "", "", ""))
            .unwrap();
        index
            .replace_pages(
                "chrome:Default",
                PageKind::History,
                &[crate::search::browser::PageEntry {
                    url: "https://a.example/".into(),
                    title: "手順".into(),
                    folder: String::new(),
                    last_visit: 1,
                    visits: 1,
                }],
            )
            .unwrap();
        index
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_delete BEFORE DELETE ON notes BEGIN
                 SELECT RAISE(ABORT, 'ノートの削除に失敗しました');
             END;",
            )
            .unwrap();
        for clear in [SearchIndex::clear_notes, SearchIndex::clear] {
            assert!(clear(&index).is_err());
            assert_eq!(index.count_folder(folder).unwrap(), 1);
            assert_eq!(index.count_notes().unwrap(), 1);
            assert!(matches_substring(&index, "docs_fts", "予算"));
            assert!(matches_substring(&index, "notes_fts", "経費"));
            assert!(matches_substring(&index, "pages_fts", "手順"));
            let triggers = index.conn.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name GLOB '*_fts_*'",
                [],
                |row| row.get::<_, i64>(0),
            ).unwrap();
            // 資料・ノート・ページの 3 つの表に、3 つずつ
            assert_eq!(triggers, 9);
        }
    }

    // [IDX-014]
    #[test]
    fn ranks_by_matched_terms_then_title_then_recency() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        index
            .upsert(
                folder,
                &entry("/r/a.txt", 100),
                &content(None, "経費 と 精算 の 手順"),
            )
            .unwrap();
        index
            .upsert(folder, &entry("/r/b.txt", 300), &content(None, "経費 だけ"))
            .unwrap();
        index
            .upsert(
                folder,
                &entry("/r/c.txt", 200),
                &content(Some("経費の規程"), "本文"),
            )
            .unwrap();
        index
            .upsert(
                folder,
                &entry("/r/d.txt", 400),
                &content(None, "経費 もう一つ"),
            )
            .unwrap();
        let hits = index.search(&terms(&["経費", "精算"]), 8).unwrap();
        assert_eq!(
            paths(&hits),
            ["/r/a.txt", "/r/c.txt", "/r/d.txt", "/r/b.txt"]
        );
        assert_eq!(hits[0].matched_terms, 2);
        assert_eq!(
            index.search(&terms(&["経費"]), 2).unwrap().len(),
            2,
            "件数の上限"
        );
    }

    // [IDX-015]
    #[test]
    fn excerpt_is_around_the_densest_matches_and_at_most_600_chars() {
        let body = format!(
            "{}経費の話。{}精算と経費と申請。{}",
            "前置き".repeat(300),
            "あ".repeat(800),
            "後書き".repeat(300)
        );
        let text = excerpt(&body, &terms(&["経費", "精算", "申請"]), EXCERPT_CHARS).unwrap();
        assert!(text.chars().count() <= EXCERPT_CHARS);
        assert!(
            text.contains("精算と経費と申請"),
            "一致が最も集まっている部分: {text}"
        );
        assert!(!text.contains("経費の話"), "離れた一致は入らない");

        let short = excerpt("短い本文で経費。", &terms(&["経費"]), EXCERPT_CHARS).unwrap();
        assert_eq!(short, "短い本文で経費。");

        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        let name_only = Extracted {
            title: None,
            body: String::new(),
            name_only: true,
        };
        index
            .upsert(folder, &entry("/r/経費.png", 1), &name_only)
            .unwrap();
        let hit = &index.search(&terms(&["経費"]), 8).unwrap()[0];
        assert_eq!(hit.excerpt, None, "名前だけで探した資料には抜粋を付けない");
        assert_eq!(
            hit.title, "経費",
            "文書の中の題名がなければ、拡張子を除いたファイル名"
        );
    }

    // [IDX-010]
    #[test]
    fn remove_folder_and_paths() {
        let index = SearchIndex::open_in_memory().unwrap();
        bound(&index, "/a");
        bound(&index, "/b");
        index
            .upsert(Path::new("/a"), &entry("/a/1.txt", 1), &content(None, "x"))
            .unwrap();
        index
            .upsert(Path::new("/a"), &entry("/a/2.txt", 1), &content(None, "x"))
            .unwrap();
        index
            .upsert(Path::new("/b"), &entry("/b/3.txt", 1), &content(None, "x"))
            .unwrap();
        assert_eq!(index.count_folder(Path::new("/a")).unwrap(), 2);
        index.remove_path(Path::new("/a/1.txt")).unwrap();
        assert_eq!(index.count_folder(Path::new("/a")).unwrap(), 1);
        assert_eq!(index.remove_folder(Path::new("/a")).unwrap(), 2);
        assert_eq!(index.remove_folder(Path::new("/a")).unwrap(), 0);
        bound(&index, "/a");
        assert_eq!(index.remove_folder(Path::new("/a")).unwrap(), 1);
        assert_eq!(index.count().unwrap(), 1);
        assert_eq!(index.binding(Path::new("/a")).unwrap(), None, "記録も消す");
        assert_eq!(index.folders().unwrap(), [PathBuf::from("/b")]);
        index.clear().unwrap();
        assert_eq!(index.count().unwrap(), 0);
    }

    /// どの実体から読んだかの記録がないフォルダの行は、検索に出さず、件数にも数えない。
    /// 記録し直すと、それまでの行を消す（出どころを確かめられない行を、新しい記録の行として使わない）。
    // [IDX-056]
    #[test]
    fn rows_without_a_binding_are_not_searched() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        index
            .upsert(folder, &entry("/r/a.txt", 1), &content(None, "経費"))
            .unwrap();
        assert!(
            index.search(&terms(&["経費"]), 8).unwrap().is_empty(),
            "記録がない"
        );
        assert_eq!(index.count_folder(folder).unwrap(), 0);
        assert_eq!(index.stored_rows(folder).unwrap(), 1);
        assert_eq!(
            index.folders().unwrap(),
            [PathBuf::from("/r")],
            "消すために、記録のないフォルダも返す"
        );

        let binding = Binding {
            place: "p".into(),
            root: "r".into(),
        };
        index.rebind(folder, &binding).unwrap();
        assert_eq!(
            index.stored_rows(folder).unwrap(),
            0,
            "記録し直すと、それまでの行を消す"
        );
        index
            .upsert(folder, &entry("/r/a.txt", 1), &content(None, "経費"))
            .unwrap();
        assert_eq!(
            paths(&index.search(&terms(&["経費"]), 8).unwrap()),
            ["/r/a.txt"]
        );
        assert_eq!(index.binding(folder).unwrap(), Some(binding));

        index.unbind(folder).unwrap();
        assert!(
            index.search(&terms(&["経費"]), 8).unwrap().is_empty(),
            "記録を外すと、検索に出さない"
        );
        assert_eq!(
            index.stored_rows(folder).unwrap(),
            1,
            "行は残る（あとで消す）"
        );
    }

    // [IDX-042]
    #[test]
    fn folder_update_counts_only_bound_and_included_files() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        for path in ["/r/a.txt", "/r/b.txt"] {
            index
                .upsert(folder, &entry(path, 1), &content(None, "資料"))
                .unwrap();
        }
        let excluded = [Path::new("/r/a.txt"), Path::new("/r/other.txt")];
        assert_eq!(index.count_folder(folder).unwrap(), 2);
        assert_eq!(
            index
                .count_folder_excluding(folder, excluded, None)
                .unwrap(),
            1
        );
        index.unbind(folder).unwrap();
        assert_eq!(index.count_folder(folder).unwrap(), 0);
        assert_eq!(
            index
                .count_folder_excluding(folder, excluded, None)
                .unwrap(),
            0
        );
    }

    /// 消去待ちの索引からは検索しない。記録のファイルが残っていれば、別のプロセス（起動し直したあと）でも検索しない。
    /// 消去待ちを解くと、検索を再開する。
    // [IDX-058]
    #[test]
    fn a_suspended_index_is_not_searched_until_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join(INDEX_FILE);
        let index = SearchIndex::open(&path).unwrap();
        bound(&index, "/r");
        index
            .upsert(
                Path::new("/r"),
                &entry("/r/a.txt", 1),
                &content(None, "経費"),
            )
            .unwrap();
        assert_eq!(index.search(&terms(&["経費"]), 8).unwrap().len(), 1);

        suspend_search(&path).unwrap();
        assert!(erase_marker(&path).exists(), "消去待ちを記録する");
        assert!(
            index.search(&terms(&["経費"]), 8).unwrap().is_empty(),
            "開いていた接続からも検索しない"
        );
        // 起動し直したあと（このプロセスの記憶がない）も、記録のファイルがあれば検索しない
        SEARCH_STATES.lock().unwrap().remove(&path);
        assert!(is_search_suspended(&path));
        assert!(SearchIndex::open(&path)
            .unwrap()
            .search(&terms(&["経費"]), 8)
            .unwrap()
            .is_empty());
        index.close().unwrap();
        remove_index_files(&path).unwrap();
        assert!(
            erase_marker(&path).exists(),
            "索引のファイルを消しても、記録は消さない"
        );

        resume_search(&path).unwrap();
        assert!(!is_search_suspended(&path));
        assert!(!erase_marker(&path).exists());
        let reopened = SearchIndex::open(&path).unwrap();
        bound(&reopened, "/r");
        reopened
            .upsert(
                Path::new("/r"),
                &entry("/r/a.txt", 1),
                &content(None, "経費"),
            )
            .unwrap();
        assert_eq!(
            reopened.search(&terms(&["経費"]), 8).unwrap().len(),
            1,
            "消去待ちを解いたら検索する"
        );
        assert_eq!(
            SearchIndex::open_in_memory().unwrap().path,
            None,
            "メモリの中の索引は、消去待ちにしない"
        );
    }

    /// 過去のノートも、資料と同じく、消去待ちの索引と、ファイルを消す前に開いた検索用の接続からは探さない。
    // [IDX-118]
    #[test]
    fn notes_are_not_searched_from_a_suspended_or_removed_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join(INDEX_FILE);
        let index = SearchIndex::open(&path).unwrap();
        index
            .upsert_note(&note("a", "予算の定例", 1, "予算", "", ""))
            .unwrap();
        let reader = SearchIndex::open_existing(&path).unwrap();
        assert!(reader.is_current());
        assert_eq!(
            reader
                .search_notes(&terms(&["予算"]), &[], 8)
                .unwrap()
                .len(),
            1
        );

        suspend_search(&path).unwrap();
        assert!(
            reader
                .search_notes(&terms(&["予算"]), &[], 8)
                .unwrap()
                .is_empty(),
            "消去待ちのあいだは探さない"
        );
        resume_search(&path).unwrap();
        assert_eq!(
            reader
                .search_notes(&terms(&["予算"]), &[], 8)
                .unwrap()
                .len(),
            1
        );

        index.close().unwrap();
        // Windows では、検索用の接続が開いているとファイルを消せないことがある。消せなくても、それまでの接続からは探さない
        let _removed = remove_index_files(&path);
        #[cfg(unix)]
        _removed.as_ref().unwrap();
        assert!(!reader.is_current(), "ファイルを消したら、開き直す");
        assert!(reader
            .search_notes(&terms(&["予算"]), &[], 8)
            .unwrap()
            .is_empty());
        // 接続を閉じれば消せる
        reader.close().unwrap();
        remove_index_files(&path).unwrap();
        assert!(index_files(&path).iter().all(|file| !file.exists()));
    }

    /// 索引のファイルを消す前に開いた接続は、消したファイルの中身を読み続けられても、検索に使わない
    /// （同じパスで作り直した索引の中身は、開き直した接続で検索する）。
    // [IDX-118]
    #[test]
    fn connections_opened_before_the_files_were_removed_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join(INDEX_FILE);
        let held = SearchIndex::open(&path).unwrap();
        bound(&held, "/r");
        held.upsert(
            Path::new("/r"),
            &entry("/r/a.txt", 1),
            &content(None, "経費"),
        )
        .unwrap();
        assert_eq!(held.search(&terms(&["経費"]), 8).unwrap().len(), 1);

        // Windows では、開いている接続があるとファイルを消せないことがある。消せなくても、それまでの接続は検索に使わない
        let removed = remove_index_files(&path);
        #[cfg(unix)]
        {
            removed.as_ref().unwrap();
            assert_eq!(
                held.stored_rows(Path::new("/r")).unwrap(),
                1,
                "消したファイルの行が、開いていた接続から見える"
            );
        }
        assert!(
            held.search(&terms(&["経費"]), 8).unwrap().is_empty(),
            "消す前に開いた接続からは検索しない"
        );

        let reopened = SearchIndex::open(&path).unwrap();
        bound(&reopened, "/r");
        reopened
            .upsert(
                Path::new("/r"),
                &entry("/r/b.txt", 1),
                &content(None, "予算"),
            )
            .unwrap();
        assert_eq!(
            paths(&reopened.search(&terms(&["予算"]), 8).unwrap()),
            ["/r/b.txt"],
            "開き直した接続で検索する"
        );
        if removed.is_ok() {
            assert!(
                reopened.search(&terms(&["経費"]), 8).unwrap().is_empty(),
                "作り直した索引に、前の中身はない"
            );
        }
        assert!(
            held.search(&terms(&["予算"]), 8).unwrap().is_empty(),
            "古い接続は、作り直した索引でも検索しない"
        );
    }

    // [IDX-108][DAT-001]
    #[test]
    fn broken_index_file_is_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join(INDEX_FILE);
        {
            let index = SearchIndex::open(&path).unwrap();
            index
                .upsert(Path::new("/a"), &entry("/a/1.txt", 1), &content(None, "x"))
                .unwrap();
            assert_eq!(index.count().unwrap(), 1);
        }
        assert_eq!(
            SearchIndex::open(&path).unwrap().count().unwrap(),
            1,
            "開き直しても残る"
        );
        remove_index_files(&path).unwrap();
        std::fs::write(
            &path,
            b"this is not a sqlite database at all, just garbage bytes......",
        )
        .unwrap();
        let index = SearchIndex::open(&path).unwrap();
        assert_eq!(index.count().unwrap(), 0, "壊れていたら作り直す");
    }

    const DOC_MARKER: &str = "鬱";
    const NOTE_MARKER: &str = "鸞";

    /// 索引のファイル（本体・-wal・-shm）のどこかに、`marker` の文字が残っているか。
    fn left_on_disk(path: &Path, marker: &str) -> bool {
        index_files(path)
            .iter()
            .any(|file| match std::fs::read(file) {
                Ok(bytes) => bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(err) => panic!("索引のファイルを読めません: {err}"),
            })
    }

    fn assert_marker_in_fts(index: &SearchIndex, table: &str, marker: &str) {
        let found = index.conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table}_data WHERE instr(block, CAST(?1 AS BLOB)) > 0)"),
            [marker],
            |row| row.get::<_, bool>(0),
        ).unwrap();
        assert!(found, "{table} に語の一部として {marker} がある");
    }

    // 一部の行を消すときは、チェックポイント後の索引で FTS5 の語が残るかを確かめる。
    fn checkpoint(index: &SearchIndex) {
        let busy = index
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(busy, 0);
    }

    // [IDX-101][IDX-116]
    #[test]
    fn clearing_leaves_no_contents_in_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        let index = SearchIndex::open(&path).unwrap();
        for i in 0..50 {
            let file = entry(&format!("/a/{i}.txt"), 1);
            index
                .upsert(
                    Path::new("/a"),
                    &file,
                    &content(
                        None,
                        &format!("ZEBRA-SECRET-{i} {DOC_MARKER} {}", "x".repeat(2_000)),
                    ),
                )
                .unwrap();
        }
        let note = note("n", "会議", 1, "", "", NOTE_MARKER);
        index.upsert_note(&note).unwrap();
        assert_marker_in_fts(&index, "docs_fts", DOC_MARKER);
        assert_marker_in_fts(&index, "notes_fts", NOTE_MARKER);
        assert!(
            left_on_disk(&path, "ZEBRA-SECRET-1"),
            "消す前は、ファイルにある"
        );
        assert!(left_on_disk(&path, NOTE_MARKER));

        index.clear_notes().unwrap();
        checkpoint(&index);
        assert!(!left_on_disk(&path, NOTE_MARKER), "ノートの語が残らない");
        assert!(left_on_disk(&path, DOC_MARKER), "資料の索引は残る");

        index.upsert_note(&note).unwrap();
        index.clear().unwrap();
        assert_eq!(index.count().unwrap(), 0);
        for marker in ["ZEBRA-SECRET", DOC_MARKER, NOTE_MARKER] {
            assert!(
                !left_on_disk(&path, marker),
                "空にしたら、本体にも -wal にも {marker} が残らない"
            );
        }
        index.close().unwrap();
        remove_index_files(&path).unwrap();
        assert!(index_files(&path).iter().all(|file| !file.exists()));
        remove_index_files(&path).unwrap();
    }

    // [IDX-099]
    #[test]
    fn removing_or_rebinding_a_folder_leaves_no_contents_from_that_folder() {
        for (rebind, files, merge) in [
            (false, 1, false),
            (true, 1, false),
            (false, 16, true),
            (true, 16, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE);
            let index = SearchIndex::open(&path).unwrap();
            let folder = Path::new("/removed");
            bound(&index, "/removed");
            bound(&index, "/kept");
            let body = content(None, &format!("{DOC_MARKER} {}", "x".repeat(20_000)));
            for i in 0..files {
                index
                    .upsert(folder, &entry(&format!("/removed/{i}.txt"), 1), &body)
                    .unwrap();
            }
            if merge {
                // 削除量が全体の約 9% になるよう、残す資料を加える。
                let kept = Path::new("/kept");
                let body = content(None, &"y".repeat(200_000));
                for i in 0..16 {
                    index
                        .upsert(kept, &entry(&format!("/kept/{i}.txt"), 1), &body)
                        .unwrap();
                }
            }
            index
                .upsert(
                    Path::new("/kept"),
                    &entry("/kept/b.txt", 1),
                    &content(None, "予算"),
                )
                .unwrap();
            assert_marker_in_fts(&index, "docs_fts", DOC_MARKER);
            assert!(left_on_disk(&path, DOC_MARKER));

            require_docs_delete_mode(&index, merge);

            if rebind {
                let binding = Binding {
                    place: "new-place".into(),
                    root: "new-root".into(),
                };
                index.rebind(folder, &binding).unwrap();
                assert_eq!(index.binding(folder).unwrap(), Some(binding));
            } else {
                index.remove_folder(folder).unwrap();
                assert_eq!(index.binding(folder).unwrap(), None);
            }
            checkpoint(&index);
            assert!(
                !left_on_disk(&path, DOC_MARKER),
                "削除した資料の語が残らない"
            );
            assert_eq!(index.stored_rows(folder).unwrap(), 0);
            assert_eq!(
                paths(&index.search(&terms(&["予算"]), 8).unwrap()),
                ["/kept/b.txt"]
            );
            assert_docs_secure_delete(&index);
        }
    }

    // [IDX-100]
    #[test]
    fn removing_multiple_paths_leaves_no_contents_from_those_files() {
        for (body_size, merge) in [(20_000, false), (150_000, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(INDEX_FILE);
            let index = SearchIndex::open(&path).unwrap();
            let folder = Path::new("/r");
            bound(&index, "/r");
            let removed = [folder.join("1.txt"), folder.join("2.txt")];
            let body = content(None, &format!("{DOC_MARKER} {}", "x".repeat(body_size)));
            for file in &removed {
                index
                    .upsert(folder, &entry(file.to_str().unwrap(), 1), &body)
                    .unwrap();
            }
            index
                .upsert(folder, &entry("/r/kept.txt", 1), &content(None, "予算"))
                .unwrap();
            assert_marker_in_fts(&index, "docs_fts", DOC_MARKER);
            checkpoint(&index);
            assert!(left_on_disk(&path, DOC_MARKER));

            require_docs_delete_mode(&index, merge);
            index.remove_paths(&removed).unwrap();

            checkpoint(&index);
            assert!(
                !left_on_disk(&path, DOC_MARKER),
                "削除した資料の語が残らない"
            );
            assert_eq!(index.stored_rows(folder).unwrap(), 1);
            assert_eq!(
                paths(&index.search(&terms(&["予算"]), 8).unwrap()),
                ["/r/kept.txt"]
            );
            assert_docs_secure_delete(&index);
        }
    }

    /// 削除する資料が 256 KiB 以上でも、索引の全体の 1% 未満ならセグメントを統合しない。
    /// 大きさは、正規化したあとのバイト数で数える。
    // [IDX-099][IDX-100]
    #[test]
    fn segments_are_merged_by_the_share_and_the_normalized_size_of_removed_documents() {
        for (body, kept, merge) in [
            ("x".repeat(140_000), 1, true),   // 280 KB は、1 MB の 1% 以上
            ("x".repeat(140_000), 30, false), // 280 KB は、30 MB の 1% 未満
            ("Ａ".repeat(50_000), 1, false),  // 全角の 300 KB は、正規化すると 100 KB
        ] {
            let index = SearchIndex::open_in_memory().unwrap();
            let [folder, watched] = ["/removed", "/r"].map(Path::new);
            for root in ["/removed", "/r"] {
                bound(&index, root);
            }
            let large = content(None, &"y".repeat(1_000_000));
            for i in 0..kept {
                index
                    .upsert(watched, &entry(&format!("/r/kept-{i}.txt"), 1), &large)
                    .unwrap();
            }
            let body = content(None, &body);
            let paths = [watched.join("1.txt"), watched.join("2.txt")];
            for name in ["1.txt", "2.txt"] {
                for root in [folder, watched] {
                    let path = root.join(name);
                    index
                        .upsert(root, &entry(path.to_str().unwrap(), 1), &body)
                        .unwrap();
                }
            }

            require_docs_delete_mode(&index, merge);
            index.remove_folder(folder).unwrap();
            index.remove_paths(&paths).unwrap();
            assert_eq!(index.stored_rows(folder).unwrap(), 0);
            assert_eq!(index.stored_rows(watched).unwrap(), kept);
            assert_docs_secure_delete(&index);
        }
    }

    fn require_docs_delete_mode(index: &SearchIndex, merge: bool) {
        let secure_delete = i64::from(!merge);
        index
            .conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER check_delete_mode BEFORE DELETE ON docs
             WHEN (SELECT v FROM docs_fts_config WHERE k = 'secure-delete') <> {secure_delete} BEGIN
                 SELECT RAISE(ABORT, '資料の削除方式が一致しません');
             END;",
            ))
            .unwrap();
    }

    fn assert_docs_secure_delete(index: &SearchIndex) {
        let secure_delete = index
            .conn
            .query_row(
                "SELECT v FROM docs_fts_config WHERE k = 'secure-delete'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(secure_delete, 1);
    }

    #[test]
    fn failed_bulk_folder_removal_restores_the_binding_rows_and_secure_delete() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        let original_binding = index.binding(folder).unwrap();
        let body = content(None, &format!("{DOC_MARKER} {}", "x".repeat(150_000)));
        for i in 0..8 {
            index
                .upsert(folder, &entry(&format!("/r/{i}.txt"), 1), &body)
                .unwrap();
        }
        index
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_delete BEFORE DELETE ON docs WHEN old.path = '/r/1.txt' BEGIN
                 SELECT RAISE(ABORT, '資料の削除に失敗しました');
             END;",
            )
            .unwrap();
        assert!(index.remove_folder(folder).is_err());
        assert_eq!(index.binding(folder).unwrap(), original_binding);
        assert_eq!(index.search(&terms(&[DOC_MARKER]), 8).unwrap().len(), 8);
        assert_docs_secure_delete(&index);
    }

    #[test]
    fn failed_bulk_path_removal_restores_rows_and_secure_delete() {
        let index = SearchIndex::open_in_memory().unwrap();
        let folder = Path::new("/r");
        bound(&index, "/r");
        let paths = [folder.join("1.txt"), folder.join("2.txt")];
        let body = content(None, &format!("{DOC_MARKER} {}", "x".repeat(150_000)));
        for path in &paths {
            index
                .upsert(folder, &entry(path.to_str().unwrap(), 1), &body)
                .unwrap();
        }
        index
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_delete BEFORE DELETE ON docs WHEN old.id = 2 BEGIN
                 SELECT RAISE(ABORT, '資料の削除に失敗しました');
             END;",
            )
            .unwrap();

        let error = index.remove_paths(&paths).unwrap_err();
        assert!(error.to_string().contains("資料の削除に失敗しました"));
        assert_eq!(index.search(&terms(&[DOC_MARKER]), 8).unwrap().len(), 2);
        assert_docs_secure_delete(&index);
    }

    // [IDX-123]
    #[test]
    fn deleting_one_document_or_note_erases_its_terms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        let index = SearchIndex::open(&path).unwrap();
        let folder = Path::new("/a");
        let file = entry("/a/a.txt", 1);
        index
            .upsert(folder, &file, &content(None, DOC_MARKER))
            .unwrap();
        index
            .upsert(folder, &entry("/a/b.txt", 1), &content(None, "予算"))
            .unwrap();
        index
            .upsert_note(&note("a", "会議", 1, "", "", NOTE_MARKER))
            .unwrap();
        index
            .upsert_note(&note("b", "会議", 1, "", "", "経費"))
            .unwrap();
        assert_marker_in_fts(&index, "docs_fts", DOC_MARKER);
        assert_marker_in_fts(&index, "notes_fts", NOTE_MARKER);

        index.remove_path(&file.path).unwrap();
        index.remove_note("a").unwrap();
        checkpoint(&index);
        assert_eq!(
            (
                left_on_disk(&path, DOC_MARKER),
                left_on_disk(&path, NOTE_MARKER)
            ),
            (false, false),
            "削除した資料・ノートの語が残らない"
        );
    }

    // [IDX-015]
    #[test]
    fn excerpt_boundaries() {
        let exact = "あ".repeat(EXCERPT_CHARS);
        assert_eq!(
            excerpt(&exact, &terms(&["あ"]), EXCERPT_CHARS)
                .unwrap()
                .chars()
                .count(),
            EXCERPT_CHARS,
            "ちょうど 600 文字"
        );
        let over = format!("{}い", "あ".repeat(EXCERPT_CHARS));
        assert_eq!(
            excerpt(&over, &terms(&["い"]), EXCERPT_CHARS)
                .unwrap()
                .chars()
                .count(),
            EXCERPT_CHARS,
            "601 文字なら 600 文字に切る"
        );
        assert!(excerpt(&over, &terms(&["い"]), EXCERPT_CHARS)
            .unwrap()
            .ends_with('い'));
        assert_eq!(
            excerpt("   \n\t  ", &terms(&["x"]), EXCERPT_CHARS),
            None,
            "空白だけ"
        );

        // 先頭の空白で上限を使い切らない
        let spaced = format!("{}経費の手順{}", " ".repeat(2_000), "\n".repeat(2_000));
        assert_eq!(
            excerpt(&spaced, &terms(&["どこにもない"]), EXCERPT_CHARS).unwrap(),
            "経費の手順"
        );

        // よく出る語があっても、ほかの語が集まっている部分を選ぶ
        let body = format!(
            "{}経費と精算と申請",
            format!("また{}", "ー".repeat(30)).repeat(5_010)
        );
        let text = excerpt(&body, &terms(&["また", "経費", "精算", "申請"]), 20).unwrap();
        assert!(text.contains("経費と精算と申請"), "{text}");
    }

    /// 同じ語が本文の前のほうに疎らに何千回も出ても、後ろの 600 文字に集まった部分を選ぶ（一致の数で打ち切らない）。
    // [IDX-015][IDX-019]
    #[test]
    fn excerpt_finds_the_densest_part_after_many_sparse_hits() {
        let sparse = format!("予算{}", "ー".repeat(120)).repeat(5_100);
        let dense = format!("{}ここが本題{}", "予算 ".repeat(100), "ー".repeat(700));
        let body = format!("{sparse}{dense}");
        let text = excerpt(&body, &terms(&["予算"]), EXCERPT_CHARS).unwrap();
        assert!(
            text.matches("予算").count() >= 90,
            "密な部分を選ぶ: {}",
            text.matches("予算").count()
        );
    }

    /// 検索の範囲を、いま登録しているフォルダと実体の組に絞る。絞るのは件数の上限より前。
    // [IDX-056]
    #[test]
    fn scoped_search_matches_the_registered_place_before_the_limit() {
        let index = SearchIndex::open_in_memory().unwrap();
        let old = Path::new("/data/old");
        let kept = Path::new("/data/kept");
        index
            .rebind(
                old,
                &Binding {
                    place: "old-place".into(),
                    root: "1:1".into(),
                },
            )
            .unwrap();
        index
            .rebind(
                kept,
                &Binding {
                    place: "kept-place".into(),
                    root: "1:2".into(),
                },
            )
            .unwrap();
        for i in 0..8 {
            index
                .upsert(
                    old,
                    &entry(&format!("/data/old/{i}.txt"), 10 + i),
                    &content(None, "予算 経費 精算"),
                )
                .unwrap();
        }
        index
            .upsert(kept, &entry("/data/kept/a.txt", 1), &content(None, "予算"))
            .unwrap();
        let terms = terms(&["予算", "経費", "精算"]);
        assert!(
            index
                .search(&terms, 8)
                .unwrap()
                .iter()
                .all(|h| h.folder == old),
            "絞らなければ、外したフォルダの行で上限が埋まる"
        );
        let scope = vec![("/data/kept".to_string(), "kept-place".to_string())];
        let hits = index.search_in(&terms, &scope, 8).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].folder, kept);
        // 同じパスに別の実体を登録し直したときは、古い実体の行を返さない
        let rebound = vec![
            ("/data/old".to_string(), "new-place".to_string()),
            ("/data/kept".to_string(), "kept-place".to_string()),
        ];
        assert!(index
            .search_in(&terms, &rebound, 8)
            .unwrap()
            .iter()
            .all(|h| h.folder == kept));
        assert!(index.search_in(&terms, &[], 8).unwrap().is_empty());
    }

    /// 書き込めず移行できない場合は索引を残し、書けるようになったら資料を残したまま移行する。
    // [IDX-108]
    #[cfg(unix)]
    #[test]
    fn failed_migration_keeps_the_old_index() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION_WITHOUT_NOTES)
                .unwrap();
            conn.execute(
                "INSERT INTO docs (source, folder, path, title, file_name, body, norm_title, norm_name, norm_body, name_only, modified, size, online_only)
                 VALUES ('folder', '/d', '/d/a.txt', 'a', 'a.txt', '予算', 'a', 'a.txt', '予算', 0, 1, 1, 0)",
                [],
            )
            .unwrap();
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        // 管理者の権限では書き込めてしまうので、確かめられない
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return;
        }
        assert!(SearchIndex::open(&path).is_err(), "移せなければエラー");
        assert!(path.exists(), "壊れていない旧い索引は消さない");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let index = SearchIndex::open(&path).unwrap();
        assert_eq!(index.count().unwrap(), 1, "資料の行を残して移す");
        assert_eq!(index.count_notes().unwrap(), 0);
    }

    /// 版 5 の索引の移行が最後の手順で失敗したら、版 5 のまま表と資料の行を残し、原因を除いて開き直すと版 6 に移る。
    // [IDX-108]
    #[test]
    fn a_version_five_index_whose_last_migration_step_fails_is_kept_and_migrated_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let index = SearchIndex::open(&path).unwrap();
            index
                .upsert(
                    Path::new("/d"),
                    &entry("/d/a.txt", 1),
                    &content(None, "予算"),
                )
                .unwrap();
            // 版 5 の索引にはページの表がない。最後に作る `pages_fts` は、内部の表と同じ名前の表があると作れない
            index
                .conn
                .execute_batch(
                    "DROP TRIGGER pages_fts_insert; DROP TRIGGER pages_fts_update;
                     DROP TRIGGER pages_fts_delete; DROP TABLE pages_fts; DROP TABLE pages;
                     CREATE TABLE pages_fts_data (x);
                     PRAGMA user_version = 5;",
                )
                .unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        let version = || -> i64 {
            conn.query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap()
        };
        let schema = || -> Vec<(String, Option<String>)> {
            conn.prepare("SELECT name, sql FROM sqlite_schema ORDER BY name")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before = schema();

        let err = SearchIndex::open(&path).err().expect("移行できない");
        assert!(err.to_string().contains("pages_fts_data"), "{err}");
        assert_eq!(version(), SCHEMA_VERSION_WITHOUT_PAGES);
        assert_eq!(schema(), before, "表を変えない");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM docs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1, "資料の行を残す");

        conn.execute_batch("DROP TABLE pages_fts_data").unwrap();
        let index = SearchIndex::open(&path).unwrap();
        assert_eq!(version(), SCHEMA_VERSION);
        assert_eq!(index.count().unwrap(), 1);
        assert!(matches_substring(&index, "docs_fts", "予算"));
        assert_eq!(
            index
                .count_pages("chrome:Default", PageKind::History)
                .unwrap(),
            0
        );
    }

    /// 索引は、ノートのデータベースとは別の `search-index.db` に保存する。壊れた索引を作り直しても、ノートは残る。
    // [IDX-012][IDX-108]
    #[test]
    fn a_broken_index_does_not_affect_the_notes_database() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kiroscribe.db");
        let note = crate::db::Database::open(&db_path)
            .unwrap()
            .create_note()
            .unwrap();
        let path = dir.path().join(INDEX_FILE);
        assert_eq!(path.file_name().unwrap(), "search-index.db");
        SearchIndex::open(&path)
            .unwrap()
            .upsert(
                Path::new("/a"),
                &entry("/a/1.txt", 1),
                &content(None, "経費"),
            )
            .unwrap();
        assert!(path.exists());

        remove_index_files(&path).unwrap();
        std::fs::write(&path, vec![0x42u8; 8192]).unwrap();
        assert_eq!(SearchIndex::open(&path).unwrap().count().unwrap(), 0);
        let db = crate::db::Database::open(&db_path).unwrap();
        assert_eq!(db.get_note(&note.id).unwrap().id, note.id);
    }

    /// ほかの接続が書き込みのロックを持ち続けて開けない索引は、壊れているとみなさず、ファイルを残してエラーにする。
    /// ロックが外れたら、中身を残したまま開ける。
    // [IDX-108]
    #[test]
    fn a_locked_index_is_kept_and_opened_after_the_lock_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let index = SearchIndex::open(&path).unwrap();
            index
                .upsert(Path::new("/a"), &entry("/a/1.txt", 1), &content(None, "x"))
                .unwrap();
        }
        let holder = Connection::open(&path).unwrap();
        holder
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        let err = SearchIndex::open(&path)
            .err()
            .expect("ロックが外れるまでは開けない");
        assert!(
            !is_corrupt(&err),
            "ロックで開けないことを、壊れているとみなさない: {err}"
        );
        assert!(path.exists(), "ロックで開けない索引のファイルは消さない");
        holder.execute_batch("COMMIT;").unwrap();
        drop(holder);
        assert_eq!(
            SearchIndex::open(&path).unwrap().count().unwrap(),
            1,
            "ロックが外れたら、中身を残したまま開ける"
        );
    }

    /// SQLite のファイルでない（壊れた）索引は、消して作り直す。
    // [IDX-108]
    #[test]
    fn corrupt_index_is_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        std::fs::write(&path, vec![0x42u8; 8192]).unwrap();
        let index = SearchIndex::open(&path).unwrap();
        assert_eq!(index.count().unwrap(), 0);
    }

    /// 一致したノートをすべて鍵で並べてから件数を絞る（一致した語の少ないノートでも、鍵が大きければ残す）。抜粋は残したものだけに作る。
    // [IDX-018]
    #[test]
    fn notes_are_ranked_by_the_key_before_the_limit() {
        let index = SearchIndex::open_in_memory().unwrap();
        for i in 0..9 {
            index
                .upsert_note(&note(&format!("n{i}"), "採用", i, "予算 経費", "", ""))
                .unwrap();
        }
        index
            .upsert_note(&note("prev", "週次定例", 100, "予算", "", ""))
            .unwrap();
        let plain = index
            .search_notes(&terms(&["予算", "経費"]), &[], 8)
            .unwrap();
        assert!(
            plain.iter().all(|h| h.note_id != "prev"),
            "一致した語が少ないので、鍵がなければ落ちる"
        );
        let ranked = index
            .search_notes_by(&terms(&["予算", "経費"]), &[], 8, |h| {
                h.title == "週次定例"
            })
            .unwrap();
        assert_eq!(ranked.len(), 8);
        assert_eq!(ranked[0].note_id, "prev");
        assert!(ranked[0].excerpt.is_some());
        assert_eq!(
            ranked[1].note_id, "n8",
            "鍵が同じものは、一致した語の数・新しさの順"
        );
        let excluded = index
            .search_notes(
                &terms(&["予算"]),
                &["prev".to_string(), "n8".to_string()],
                20,
            )
            .unwrap();
        assert!(
            excluded
                .iter()
                .all(|h| h.note_id != "prev" && h.note_id != "n8"),
            "除くノートは返さない"
        );
        assert_eq!(excluded.len(), 8);
    }

    /// ノートの抜粋は、600 文字の中の一致の多さで部分を選ぶ（部分全体の語の数では選ばない）。
    // [IDX-015][IDX-019]
    #[test]
    fn note_excerpt_prefers_the_part_with_the_densest_window() {
        let parts = |memo: &str, minutes: &str| {
            [
                (NotePart::Memo, memo.to_string()),
                (NotePart::Minutes, minutes.to_string()),
                (NotePart::Transcript, String::new()),
            ]
        };
        let t = terms(&["予算", "経費"]);
        let (part, cut) = note_excerpt(
            &parts("予算の確認", "予算は据え置き。予算の内訳。予算の上限。"),
            &t,
        )
        .unwrap();
        assert_eq!(part, NotePart::Minutes, "同じ語が多く集まっている部分");
        assert!(cut.text.contains("予算の上限"));
        let far = format!("予算{}経費", "あ".repeat(EXCERPT_CHARS + 10));
        let (part, _) = note_excerpt(&parts(&far, "予算と経費"), &t).unwrap();
        assert_eq!(
            part,
            NotePart::Minutes,
            "遠く離れた語は、同じ範囲に入らない"
        );
        let (part, _) = note_excerpt(&parts("予算", "予算"), &t).unwrap();
        assert_eq!(part, NotePart::Memo, "同じなら、メモを優先");
    }

    /// 抜粋の端で URL が切れても、本文の中で見つけた URL のクエリとフラグメントは送らない。
    // [CMP-081][IDX-015]
    #[test]
    fn excerpts_to_send_drop_url_queries_found_in_the_whole_body() {
        let body = format!(
            "https://wiki.example.com/page?token=SECRET&id=1 を見る。{}経費の申請",
            "あ".repeat(EXCERPT_CHARS - 30)
        );
        let cut = cut_excerpt(&body, &terms(&["経費"]), EXCERPT_CHARS).unwrap();
        assert!(
            !cut.text.starts_with("https://"),
            "抜粋の左端が URL の途中: {}",
            &cut.text[..40]
        );
        assert!(cut.text.contains("SECRET"), "画面に出す抜粋はそのまま");
        assert!(
            !cut.send.contains("SECRET") && !cut.send.contains("id=1"),
            "{}",
            cut.send
        );
        assert!(cut.send.ends_with("経費の申請"));

        let index = SearchIndex::open_in_memory().unwrap();
        bound(&index, "/r");
        index
            .upsert(
                Path::new("/r"),
                &entry("/r/a.txt", 1),
                &content(None, "手順は HTTPS://Wiki.example.com/x?Sig=abc#top を見る"),
            )
            .unwrap();
        let hit = &index.search(&terms(&["手順"]), 8).unwrap()[0];
        assert_eq!(
            hit.send_excerpt.as_deref(),
            Some("手順は HTTPS://Wiki.example.com/x を見る")
        );
        index
            .upsert_note(&note(
                "a",
                "定例",
                1,
                "手順 https://a.example.com/b?k=1",
                "",
                "",
            ))
            .unwrap();
        let note = &index.search_notes(&terms(&["手順"]), &[], 8).unwrap()[0];
        assert_eq!(
            note.send_excerpt.as_deref(),
            Some("手順 https://a.example.com/b")
        );
    }

    /// 版 3（ノートの表がない）の索引は、資料とフォルダの記録を残したまま、ノートの表を足す。
    #[test]
    fn version_three_index_keeps_documents_and_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION_WITHOUT_NOTES)
                .unwrap();
            let index = SearchIndex {
                conn,
                path: None,
                epoch: 0,
                lock_waits: None,
            };
            bound(&index, "/r");
            index
                .upsert(
                    Path::new("/r"),
                    &entry("/r/a.txt", 1),
                    &content(None, "経費"),
                )
                .unwrap();
        }
        let index = SearchIndex::open(&path).unwrap();
        assert_eq!(
            paths(&index.search(&terms(&["経費"]), 8).unwrap()),
            ["/r/a.txt"],
            "資料を残す"
        );
        assert!(
            index.binding(Path::new("/r")).unwrap().is_some(),
            "フォルダの記録を残す"
        );
        index
            .upsert_note(&note("n", "定例", 1, "経費", "", ""))
            .unwrap();
        assert_eq!(
            index.search_notes(&terms(&["経費"]), &[], 8).unwrap().len(),
            1,
            "ノートの表を足す"
        );
        let version: i64 = index
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // 知らない版は、捨てて作り直す
        index.conn.pragma_update(None, "user_version", 2).unwrap();
        drop(index);
        assert_eq!(SearchIndex::open(&path).unwrap().count().unwrap(), 0);
    }

    #[test]
    fn version_four_index_builds_substring_indexes_from_saved_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_FILE);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(SCHEMA_NOTES).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION_WITHOUT_FTS)
                .unwrap();
            let index = SearchIndex {
                conn,
                path: None,
                epoch: 0,
                lock_waits: None,
            };
            bound(&index, "/r");
            index
                .upsert(
                    Path::new("/r"),
                    &entry("/r/a.txt", 1),
                    &content(None, "経費"),
                )
                .unwrap();
            index
                .upsert_note(&note("n", "定例", 1, "経費", "", ""))
                .unwrap();
        }
        assert!(SearchIndex::open_existing(&path).is_err());
        let writer = SearchIndex::open(&path).unwrap();
        let reader = SearchIndex::open_existing(&path).unwrap();
        let query = terms(&["経費"]);
        assert_eq!(paths(&reader.search(&query, 8).unwrap()), ["/r/a.txt"]);
        assert_eq!(
            reader.binding(Path::new("/r")).unwrap(),
            writer.binding(Path::new("/r")).unwrap()
        );
        let notes = reader.search_notes(&query, &[], 8).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].note_id, "n");
    }
}
