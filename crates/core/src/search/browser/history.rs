//! 履歴（IDX-021・IDX-022）。
//!
//! `History` と付随するファイルを、アプリのデータのフォルダの中の一時フォルダへ写してから読む。
//! 写しには索引に入れない情報（検索語・ダウンロードの記録など）も含まれるので、読み終えたときも失敗したときも消す。

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::{filter, merge_by_url, PageEntry, ReadFailure};

/// 写しを置くフォルダの名前（アプリのデータのフォルダの中）。
pub const COPY_DIR: &str = "browser-copy";
/// 履歴のファイルと、写しに含める付随ファイル。
const FILES: [&str; 3] = ["History", "History-journal", "History-wal"];
/// 写しの整合性の検査に通らないときに、写す回数。
const ATTEMPTS: usize = 3;
/// 索引に入れる履歴の期間。
const KEEP_MS: i64 = 180 * 24 * 60 * 60 * 1000;
/// ブラウザの日時（1601 年からのマイクロ秒）と UNIX 時刻の差。
const WEBKIT_EPOCH_US: i64 = 11_644_473_600_000_000;
/// 検索語の表にある検索結果のページは、読み出さない。
const QUERY: &str = "SELECT url, title, last_visit_time, visit_count FROM urls
     WHERE last_visit_time > ?1 AND id NOT IN (SELECT url_id FROM keyword_search_terms)";

/// 残っている写しをすべて消す（前回の起動が途中で終わったときに残る）。
pub fn remove_copies(work_dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(work_dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// 1 回分の写し。どの経路でも、手放すときに消す。
struct Snapshot(PathBuf);

impl Snapshot {
    fn create(work_dir: &Path) -> io::Result<Self> {
        let dir = work_dir.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if remove_copies(&self.0).is_err() {
            eprintln!("履歴の写しを消せません（次の起動で消します）");
        }
    }
}

/// ブラウザが開いたままのファイルを、読むだけで写す。
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mut target = File::create(to)?;
    io::copy(&mut source, &mut target)?;
    Ok(())
}

fn copy_files(profile_dir: &Path, snapshot: &Path) -> Result<(), ReadFailure> {
    for (i, name) in FILES.into_iter().enumerate() {
        match copy(&profile_dir.join(name), &snapshot.join(name)) {
            Ok(()) => {}
            // 付随ファイルは、ないことがある
            Err(err) if i > 0 && err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(ReadFailure::from_io(&err)),
        }
    }
    Ok(())
}

/// SQLite のファイルでないもの（暗号化されたファイルなど）は、写し直しても読めない。
fn is_sqlite(path: &Path) -> bool {
    let mut header = [0u8; 16];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok_and(|()| header == *b"SQLite format 3\0")
}

/// プロファイルの履歴を読む。`now_ms` から 180 日より前に見たページは入れない。
pub fn read(
    profile_dir: &Path,
    work_dir: &Path,
    now_ms: i64,
) -> Result<Vec<PageEntry>, ReadFailure> {
    read_with(profile_dir, work_dir, now_ms, |_| {})
}

/// [`read`] の本体。`copied` は、写した直後に呼ぶ（テストで、写しの内容を変える）。
fn read_with(
    profile_dir: &Path,
    work_dir: &Path,
    now_ms: i64,
    mut copied: impl FnMut(&Path),
) -> Result<Vec<PageEntry>, ReadFailure> {
    for _ in 0..ATTEMPTS {
        let snapshot = Snapshot::create(work_dir).map_err(|_| ReadFailure::Unopenable)?;
        copy_files(profile_dir, &snapshot.0)?;
        copied(&snapshot.0);
        let database = snapshot.0.join(FILES[0]);
        if !is_sqlite(&database) {
            // 作成の途中の空のファイルは、写し直す
            if std::fs::metadata(&database).is_ok_and(|meta| meta.len() > 0) {
                return Err(ReadFailure::Unsupported);
            }
            continue;
        }
        match query(&database, now_ms) {
            Err(ReadFailure::Writing) => continue,
            result => return result,
        }
    }
    Err(ReadFailure::Writing)
}

/// 写しを検査してから読む。内容がそろっていなければ [`ReadFailure::Writing`]。
fn query(database: &Path, now_ms: i64) -> Result<Vec<PageEntry>, ReadFailure> {
    let inconsistent = |_| ReadFailure::Writing;
    // 写しは、付随ファイルを反映するために書き込みもできる形で開く
    let conn = Connection::open(database).map_err(inconsistent)?;
    // 並べ替えなどの作業用の内容を、アプリのデータのフォルダの外に書かない
    conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA trusted_schema = OFF;")
        .map_err(inconsistent)?;
    let check: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(inconsistent)?;
    if check != "ok" {
        return Err(ReadFailure::Writing);
    }
    // 検査に通った写しで文を作れないのは、表か列がないため
    let mut statement = conn.prepare(QUERY).map_err(|_| ReadFailure::Unsupported)?;
    let cutoff = (now_ms - KEEP_MS)
        .saturating_mul(1000)
        .saturating_add(WEBKIT_EPOCH_US);
    let mut rows = statement.query([cutoff]).map_err(inconsistent)?;
    let mut pages = Vec::new();
    while let Some(row) = rows.next().map_err(inconsistent)? {
        let url: Option<String> = row.get(0).unwrap_or_default();
        let Some(url) = url.as_deref().and_then(filter::admit) else {
            continue;
        };
        let title: Option<String> = row.get(1).unwrap_or_default();
        let visited: i64 = row.get(2).unwrap_or_default();
        pages.push(PageEntry {
            url,
            title: title.unwrap_or_default().trim().to_string(),
            folder: String::new(),
            last_visit: visited.saturating_sub(WEBKIT_EPOCH_US) / 1000,
            visits: row.get(3).unwrap_or_default(),
        });
    }
    Ok(merge_by_url(pages))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const DAY_MS: i64 = 24 * 60 * 60 * 1000;
    pub(crate) const NOW: i64 = 1_800_000_000_000;

    pub(crate) fn webkit(ms: i64) -> i64 {
        ms * 1000 + WEBKIT_EPOCH_US
    }

    /// Chrome の履歴と同じ名前の表と列を持つ、架空の履歴を作る。
    pub(crate) fn write_history(profile: &Path, pages: &[(&str, &str, i64, i64)]) -> Connection {
        std::fs::create_dir_all(profile).unwrap();
        let conn = Connection::open(profile.join("History")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS urls(id INTEGER PRIMARY KEY, url LONGVARCHAR, title LONGVARCHAR,
                visit_count INTEGER DEFAULT 0 NOT NULL, last_visit_time INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS keyword_search_terms(keyword_id INTEGER NOT NULL, url_id INTEGER NOT NULL,
                term LONGVARCHAR NOT NULL, normalized_term LONGVARCHAR NOT NULL);
             DELETE FROM urls; DELETE FROM keyword_search_terms;",
        )
        .unwrap();
        for (url, title, visited, count) in pages {
            conn.execute(
                "INSERT INTO urls(url, title, visit_count, last_visit_time) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![url, title, count, webkit(*visited)],
            )
            .unwrap();
        }
        conn
    }

    fn urls(pages: &[PageEntry]) -> Vec<&str> {
        pages.iter().map(|page| page.url.as_str()).collect()
    }

    fn copies_left(work: &Path) -> usize {
        std::fs::read_dir(work).map_or(0, |entries| entries.count())
    }

    // [IDX-021][IDX-022]
    #[test]
    fn history_is_read_from_a_copy_which_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        write_history(
            &profile,
            &[
                ("https://a.example/expense#top", " 経費の申請 ", NOW, 3),
                ("https://a.example/expense#end", "", NOW - DAY_MS, 2),
                ("https://a.example/edge", "境界", NOW - 180 * DAY_MS + 1, 1),
                ("https://a.example/old", "古い", NOW - 180 * DAY_MS, 1),
                ("file:///C:/x", "ファイル", NOW, 1),
                ("https://a.example/?token=EXAMPLE", "認証", NOW, 1),
            ],
        );
        let before = std::fs::read(profile.join("History")).unwrap();
        let pages = read(&profile, &work, NOW).unwrap();
        assert_eq!(
            pages,
            [
                PageEntry {
                    url: "https://a.example/edge".into(),
                    title: "境界".into(),
                    folder: String::new(),
                    last_visit: NOW - 180 * DAY_MS + 1,
                    visits: 1,
                },
                PageEntry {
                    url: "https://a.example/expense".into(),
                    title: "経費の申請".into(),
                    folder: String::new(),
                    last_visit: NOW,
                    visits: 5,
                },
            ]
        );
        assert_eq!(copies_left(&work), 0);
        assert_eq!(std::fs::read(profile.join("History")).unwrap(), before);
        assert_eq!(std::fs::read_dir(&profile).unwrap().count(), 1);
    }

    // [IDX-022]
    #[test]
    fn pages_in_the_search_term_table_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        let conn = write_history(
            &profile,
            &[
                ("https://search.example/?s=a", "検索", NOW, 1),
                ("https://a.example/", "本文", NOW, 1),
            ],
        );
        conn.execute(
            "INSERT INTO keyword_search_terms VALUES (1, 1, 'a', 'a')",
            [],
        )
        .unwrap();
        assert_eq!(
            urls(&read(&profile, &work, NOW).unwrap()),
            ["https://a.example/"]
        );
    }

    /// ブラウザが排他ロックを持つ書き込みの途中でも、ファイルは写して読める。反映前の内容は、付随ファイルで戻る。
    // [IDX-021]
    #[test]
    fn a_history_being_written_is_read_with_its_journal() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        let conn = write_history(&profile, &[("https://a.example/", "a", NOW, 1)]);
        conn.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = TRUNCATE; PRAGMA cache_size = 1;
             BEGIN IMMEDIATE;",
        )
        .unwrap();
        for i in 0..2000 {
            conn.execute(
                "INSERT INTO urls(url, title, visit_count, last_visit_time) VALUES (?1, ?2, 1, ?3)",
                rusqlite::params![
                    format!("https://b.example/{i}"),
                    "x".repeat(200),
                    webkit(NOW)
                ],
            )
            .unwrap();
        }
        assert!(
            std::fs::metadata(profile.join("History-journal")).is_ok_and(|m| m.len() > 0),
            "書き込みの途中の内容がある"
        );
        assert_eq!(
            urls(&read(&profile, &work, NOW).unwrap()),
            ["https://a.example/"]
        );
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(copies_left(&work), 0);
    }

    // [IDX-021]
    #[test]
    fn a_wal_history_includes_the_committed_rows_in_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        let conn = write_history(&profile, &[]);
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        conn.execute(
            "INSERT INTO urls(url, title, visit_count, last_visit_time) VALUES ('https://wal.example/', 'w', 1, ?1)",
            [webkit(NOW)],
        )
        .unwrap();
        assert_eq!(
            urls(&read(&profile, &work, NOW).unwrap()),
            ["https://wal.example/"]
        );
    }

    /// 検査に通らない写しは写し直し、3 回続けて通らなければ「書き込み中」にする。写しは残さない。
    // [IDX-021]
    #[test]
    fn an_inconsistent_copy_is_copied_again_and_given_up_after_three_times() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        let conn = write_history(&profile, &[("https://a.example/", "a", NOW, 1)]);
        drop(conn);
        // 2 ページ目より後ろを壊す
        let damage = |snapshot: &Path| {
            let path = snapshot.join("History");
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[4096..].fill(0xA5);
            std::fs::write(path, bytes).unwrap();
        };
        let mut copies = 0;
        let result = read_with(&profile, &work, NOW, |snapshot| {
            copies += 1;
            damage(snapshot);
        });
        assert_eq!((result, copies), (Err(ReadFailure::Writing), 3));
        assert_eq!(copies_left(&work), 0);

        let mut copies = 0;
        let pages = read_with(&profile, &work, NOW, |snapshot| {
            copies += 1;
            if copies < 3 {
                damage(snapshot);
            }
        })
        .unwrap();
        assert_eq!((pages.len(), copies), (1, 3));
        assert_eq!(copies_left(&work), 0);
    }

    /// 検査がエラーにならず「ok」以外を返す写しも使わない（ここでは、空の値を許さない列に空の値がある）。
    // [IDX-021]
    #[test]
    fn a_copy_that_does_not_pass_the_check_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        std::fs::create_dir_all(&profile).unwrap();
        let conn = Connection::open(profile.join("History")).unwrap();
        conn.execute_batch(
            "CREATE TABLE urls(id INTEGER PRIMARY KEY, url TEXT, title TEXT, visit_count INTEGER, last_visit_time INTEGER);
             CREATE TABLE keyword_search_terms(url_id INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO urls VALUES (1, 'https://a.example/', 'a', NULL, ?1)",
            [webkit(NOW)],
        )
        .unwrap();
        assert_eq!(read(&profile, &work, NOW).unwrap().len(), 1);
        conn.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema SET sql = replace(sql, 'visit_count INTEGER', 'visit_count INTEGER NOT NULL')
             WHERE name = 'urls';",
        )
        .unwrap();
        drop(conn);
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Writing));
        assert_eq!(copies_left(&work), 0);
    }

    // [IDX-021]
    #[test]
    fn failures_are_classified_and_leave_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Missing));
        std::fs::create_dir_all(profile.join("History")).unwrap();
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Unopenable));
        std::fs::remove_dir(profile.join("History")).unwrap();
        std::fs::write(profile.join("History"), b"not a database, but long enough").unwrap();
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Unsupported));
        std::fs::write(profile.join("History"), b"").unwrap();
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Writing));
        std::fs::remove_file(profile.join("History")).unwrap();
        Connection::open(profile.join("History"))
            .unwrap()
            .execute_batch("CREATE TABLE urls(id INTEGER PRIMARY KEY, url TEXT)")
            .unwrap();
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Unsupported));
        assert_eq!(copies_left(&work), 0);
    }

    // [IDX-021]
    #[test]
    fn leftover_copies_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join(COPY_DIR);
        remove_copies(&work).unwrap();
        std::fs::create_dir_all(work.join("leftover")).unwrap();
        std::fs::write(work.join("leftover").join("History"), b"x").unwrap();
        remove_copies(&work).unwrap();
        assert!(!work.exists());
    }
}
