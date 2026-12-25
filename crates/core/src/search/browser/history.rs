//! 履歴（IDX-021・IDX-069・IDX-070・IDX-022・IDX-072）。
//!
//! `History` と付随するファイルを、アプリのデータのフォルダの中の一時フォルダへ写してから読む。
//! 写しには索引に入れない情報（検索語・ダウンロードの記録など）も含まれるので、読み終えたときも失敗したときも消す。
//! 写している間にブラウザが書き込むと、書き込みの前後の内容が混ざるので、写した後に読み取り元と比べる。

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::{filter, merge_by_url, PageEntry, ReadFailure, RETRY_WAIT};

/// 写しを置くフォルダの名前（アプリのデータのフォルダの中）。
pub const COPY_DIR: &str = "browser-copy";
/// 履歴のファイルと、写しに含める付随ファイル。
const FILES: [&str; 3] = ["History", "History-journal", "History-wal"];
/// 写している間にファイルが変わったときや、写しが整合性の検査に通らないときに、写す回数。
const ATTEMPTS: usize = 3;
/// 索引に入れる履歴の期間。
const KEEP_MS: i64 = 180 * 24 * 60 * 60 * 1000;
/// ブラウザの日時（1601 年からのマイクロ秒）と UNIX 時刻の差。
const WEBKIT_EPOCH_US: i64 = 11_644_473_600_000_000;
/// 検索語の表にある検索結果のページは、読み出さない。
const QUERY: &str = "SELECT url, title, last_visit_time, visit_count FROM urls
     WHERE last_visit_time > ?1 AND id NOT IN (SELECT url_id FROM keyword_search_terms)";

/// ファイルを一度に読む大きさ。
const CHUNK: usize = 64 * 1024;

/// 残っている写しをすべて消す（前回の起動が途中で終わったときに残る）。
pub fn remove_copies(work_dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(work_dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// 消せていない写しがあるか。
pub(super) fn has_copies(work_dir: &Path) -> bool {
    match std::fs::read_dir(work_dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(err) => err.kind() != io::ErrorKind::NotFound,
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
            eprintln!("履歴の写しを消せません（あとで消し直します）");
        }
    }
}

/// `file` から `buffer` がいっぱいになるか終わりまで読み、読んだ大きさを返す。
fn fill(file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// ブラウザが開いたままのファイルを、読むだけで写す。読み取り元の失敗と、写し先の失敗を分ける。
fn copy(from: &Path, to: &Path) -> Result<(), ReadFailure> {
    let mut source = File::open(from).map_err(|err| ReadFailure::from_io(&err))?;
    let mut target = File::create(to).map_err(|_| ReadFailure::CopyFailed)?;
    let mut buffer = vec![0; CHUNK];
    loop {
        let read = fill(&mut source, &mut buffer).map_err(|err| ReadFailure::from_io(&err))?;
        if read == 0 {
            return Ok(());
        }
        target
            .write_all(&buffer[..read])
            .map_err(|_| ReadFailure::CopyFailed)?;
    }
}

/// 読み取り元の今の内容が、写しと同じか。
fn same_content(source: &Path, copied: &Path) -> Result<bool, ReadFailure> {
    let mut source = File::open(source).map_err(|err| ReadFailure::from_io(&err))?;
    let mut copied = File::open(copied).map_err(|_| ReadFailure::CopyFailed)?;
    let (mut now, mut then) = (vec![0; CHUNK], vec![0; CHUNK]);
    loop {
        let read = fill(&mut source, &mut now).map_err(|err| ReadFailure::from_io(&err))?;
        let kept = fill(&mut copied, &mut then).map_err(|_| ReadFailure::CopyFailed)?;
        if now[..read] != then[..kept] {
            return Ok(false);
        }
        if read == 0 {
            return Ok(true);
        }
    }
}

/// 写す前と後で比べる、読み取り元の状態。
#[derive(PartialEq, Eq)]
struct Stamp {
    /// `History` の先頭にある変更カウンター
    counter: [u8; 4],
    /// `History` と付随ファイルの大きさ（[`FILES`] の順。なければ None）
    sizes: [Option<u64>; 3],
}

fn stamp(profile_dir: &Path) -> Result<Stamp, ReadFailure> {
    let mut sizes = [None; 3];
    for (size, name) in sizes.iter_mut().zip(FILES) {
        *size = match std::fs::metadata(profile_dir.join(name)) {
            Ok(meta) => Some(meta.len()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(ReadFailure::from_io(&err)),
        };
    }
    let mut header = [0; 28];
    let read = File::open(profile_dir.join(FILES[0]))
        .and_then(|mut file| fill(&mut file, &mut header))
        .map_err(|err| ReadFailure::from_io(&err))?;
    let mut counter = [0; 4];
    if read == header.len() {
        counter.copy_from_slice(&header[24..]);
    }
    Ok(Stamp { counter, sizes })
}

/// `History` と付随ファイルを写す。写している間に変わっていなければ true。
/// `copying` は、`History` を写した直後に呼ぶ（テストで、読み取り元を変える）。
fn copy_unchanged(
    profile_dir: &Path,
    snapshot: &Path,
    copying: &mut impl FnMut(),
) -> Result<bool, ReadFailure> {
    let before = stamp(profile_dir)?;
    for (i, name) in FILES.into_iter().enumerate() {
        match copy(&profile_dir.join(name), &snapshot.join(name)) {
            Ok(()) => {}
            // 付随ファイルは、ないことがある
            Err(ReadFailure::Missing) if i > 0 => {}
            Err(failure) => return Err(failure),
        }
        if i == 0 {
            copying();
        }
    }
    // 排他ロックを持つブラウザは、書き込んでも変更カウンターを増やさないことがあるので、内容も比べる
    let same = same_content(&profile_dir.join(FILES[0]), &snapshot.join(FILES[0]))?;
    Ok(same && stamp(profile_dir)? == before)
}

/// SQLite のファイルでないもの（暗号化されたファイルなど）は、写し直しても読めない。
fn is_sqlite(path: &Path) -> io::Result<bool> {
    let mut header = [0u8; 16];
    let read = fill(&mut File::open(path)?, &mut header)?;
    Ok(read == header.len() && header == *b"SQLite format 3\0")
}

/// プロファイルの履歴を読む。`now_ms` から 180 日より前に見たページは入れない。
pub fn read(
    profile_dir: &Path,
    work_dir: &Path,
    now_ms: i64,
) -> Result<Vec<PageEntry>, ReadFailure> {
    read_with(profile_dir, work_dir, now_ms, || {}, |_| {})
}

/// [`read`] の本体。`copying` は `History` を写した直後に、`copied` は写し終えたことを確かめた直後に呼ぶ
/// （テストで、読み取り元や写しを変える）。
pub(super) fn read_with(
    profile_dir: &Path,
    work_dir: &Path,
    now_ms: i64,
    mut copying: impl FnMut(),
    mut copied: impl FnMut(&Path),
) -> Result<Vec<PageEntry>, ReadFailure> {
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RETRY_WAIT);
        }
        let snapshot = Snapshot::create(work_dir).map_err(|_| ReadFailure::CopyFailed)?;
        match copy_unchanged(profile_dir, &snapshot.0, &mut copying) {
            Ok(true) => {}
            Ok(false) | Err(ReadFailure::Writing) => continue,
            Err(failure) => return Err(failure),
        }
        copied(&snapshot.0);
        let database = snapshot.0.join(FILES[0]);
        if !is_sqlite(&database).map_err(|_| ReadFailure::CopyFailed)? {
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

    mod changes;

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

    // [IDX-021][IDX-069][IDX-022][IDX-075]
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

    // [IDX-072]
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
    // [IDX-069][IDX-070]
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
        let result = read_with(
            &profile,
            &work,
            NOW,
            || {},
            |snapshot| {
                copies += 1;
                damage(snapshot);
            },
        );
        assert_eq!((result, copies), (Err(ReadFailure::Writing), 3));
        assert_eq!(copies_left(&work), 0);

        let mut copies = 0;
        let pages = read_with(
            &profile,
            &work,
            NOW,
            || {},
            |snapshot| {
                copies += 1;
                if copies < 3 {
                    damage(snapshot);
                }
            },
        )
        .unwrap();
        assert_eq!((pages.len(), copies), (1, 3));
        assert_eq!(copies_left(&work), 0);
    }

    /// 検査がエラーにならず「ok」以外を返す写しも使わない（ここでは、空の値を許さない列に空の値がある）。
    // [IDX-070]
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

    // [IDX-069][IDX-084]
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

    /// 写している間の書き込みは、変更カウンターと大きさが変わらなくても、内容を比べて写し直す。
    // [IDX-070]
    #[test]
    fn a_history_changed_while_copying_is_copied_again() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        let conn = write_history(&profile, &[]);
        conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = TRUNCATE;")
            .unwrap();
        conn.execute(
            "INSERT INTO urls(url, title, visit_count, last_visit_time) VALUES ('https://a.example/', 'title-0', 1, ?1)",
            [webkit(NOW)],
        )
        .unwrap();
        let write = |n: usize| {
            conn.execute("UPDATE urls SET title = ?1", [format!("title-{n}")])
                .unwrap();
        };
        let before = stamp(&profile).unwrap();
        write(1);
        assert!(
            stamp(&profile).unwrap() == before,
            "変更カウンターと大きさは変わらない"
        );

        let mut copies = 0;
        let result = read_with(
            &profile,
            &work,
            NOW,
            || {
                copies += 1;
                write(copies + 1);
            },
            |_| panic!("混ざった内容は使わない"),
        );
        assert_eq!((result, copies), (Err(ReadFailure::Writing), 3));
        assert_eq!(copies_left(&work), 0);

        let mut copies = 0;
        let pages = read_with(
            &profile,
            &work,
            NOW,
            || {
                copies += 1;
                if copies == 1 {
                    write(9);
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!((pages[0].title.as_str(), copies), ("title-9", 2));
        assert_eq!(copies_left(&work), 0);
    }

    /// 写している間に付随ファイルができたときや、大きさが変わったときは、写し直す。
    // [IDX-070]
    #[test]
    fn a_side_file_changed_while_copying_is_copied_again() {
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        drop(write_history(
            &profile,
            &[("https://a.example/", "a", NOW, 1)],
        ));
        for name in ["History-journal", "History-wal"] {
            let mut copies = 0;
            let pages = read_with(
                &profile,
                &work,
                NOW,
                || {
                    copies += 1;
                    if copies == 1 {
                        std::fs::write(profile.join(name), b"").unwrap();
                    }
                },
                |_| {},
            )
            .unwrap();
            assert_eq!((pages.len(), copies), (1, 2), "{name}");
            std::fs::remove_file(profile.join(name)).unwrap();
        }
    }

    // [IDX-070]
    #[test]
    fn failures_of_the_copy_target_are_not_failures_of_the_browser_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("History");
        std::fs::write(&source, b"x").unwrap();
        assert_eq!(
            copy(&source, &dir.path().join("none").join("History")),
            Err(ReadFailure::CopyFailed)
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            copy(&source, Path::new("/dev/full")),
            Err(ReadFailure::CopyFailed),
            "容量が足りない"
        );
        assert_eq!(
            copy(&dir.path().join("none"), &dir.path().join("copy")),
            Err(ReadFailure::Missing)
        );
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        drop(write_history(&profile, &[]));
        std::fs::write(&work, b"").unwrap();
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::CopyFailed));
    }

    /// ほかのプロセスが共有を許さずに開いているファイルは、「書き込み中」にする。
    // [IDX-070][IDX-071]
    #[cfg(windows)]
    #[test]
    fn files_in_use_by_another_process_are_being_written() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (profile, work) = (dir.path().join("Default"), dir.path().join(COPY_DIR));
        drop(write_history(&profile, &[]));
        std::fs::write(profile.join("Bookmarks"), r#"{"version":1,"roots":{}}"#).unwrap();
        let hold = |name: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(profile.join(name))
                .unwrap()
        };
        let held = (hold("History"), hold("Bookmarks"));
        assert_eq!(read(&profile, &work, NOW), Err(ReadFailure::Writing));
        assert_eq!(
            crate::search::browser::bookmarks::read(&profile),
            Err(ReadFailure::Writing)
        );
        assert_eq!(copies_left(&work), 0);
        drop(held);
        assert!(read(&profile, &work, NOW).is_ok());
    }

    // [IDX-069]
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
