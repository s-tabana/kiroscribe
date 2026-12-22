//! SQLite の接続とスキーマ管理。
//!
//! スキーマのバージョンは `PRAGMA user_version` で管理し、起動時に未適用のマイグレーションを順に流す。

use std::path::Path;
use std::sync::atomic::AtomicU64;

use rusqlite::Connection;

use crate::error::Result;

/// 適用順に並べたマイグレーション。既存の要素は変更せず、末尾に追加していく。
const MIGRATIONS: &[&str] = &[
    // v1: 初期スキーマ
    r#"
    CREATE TABLE notes (
        id              TEXT PRIMARY KEY,
        title           TEXT NOT NULL DEFAULT '',
        user_notes      TEXT NOT NULL DEFAULT '',
        enhanced_notes  TEXT,
        enhanced_at     INTEGER,
        created_at      INTEGER NOT NULL,
        updated_at      INTEGER NOT NULL
    );
    CREATE INDEX idx_notes_updated_at ON notes(updated_at DESC);

    CREATE TABLE transcript_segments (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        note_id     TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
        speaker     TEXT NOT NULL CHECK (speaker IN ('me', 'them')),
        started_at  INTEGER NOT NULL,
        ended_at    INTEGER NOT NULL,
        text        TEXT NOT NULL
    );
    CREATE INDEX idx_segments_note ON transcript_segments(note_id, started_at);

    CREATE TABLE chat_messages (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        note_id     TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
        role        TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
        content     TEXT NOT NULL,
        created_at  INTEGER NOT NULL
    );
    CREATE INDEX idx_chat_note ON chat_messages(note_id, id);

    CREATE TABLE settings (
        key    TEXT PRIMARY KEY,
        value  TEXT NOT NULL
    );
    "#,
    // v2: 文字起こしの区切り（同じノートで録音を再開した位置）。区切りのないノートは 1 回分の録音として扱う
    r#"
    CREATE TABLE transcript_breaks (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        note_id     TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
        round       INTEGER NOT NULL,
        started_at  INTEGER NOT NULL
    );
    CREATE INDEX idx_breaks_note ON transcript_breaks(note_id, started_at);
    "#,
    // v3: 発言ごとに確定した会議の相棒の結果
    r#"
    CREATE TABLE companion_results (
        segment_id     INTEGER PRIMARY KEY REFERENCES transcript_segments(id) ON DELETE CASCADE,
        title          TEXT NOT NULL,
        source         TEXT NOT NULL CHECK (source IN ('folder', 'note')),
        location       TEXT NOT NULL,
        source_note_id TEXT,
        part           TEXT,
        excerpt        TEXT,
        passage        TEXT,
        clues          TEXT NOT NULL
    );
    "#,
    // v4: 会議の相棒の探し先に、ブラウザの履歴とブックマークを加える（source の条件を変えるため、表を作り直す）
    r#"
    CREATE TABLE companion_results_v4 (
        segment_id     INTEGER PRIMARY KEY REFERENCES transcript_segments(id) ON DELETE CASCADE,
        title          TEXT NOT NULL,
        source         TEXT NOT NULL CHECK (source IN ('folder', 'note', 'browser')),
        location       TEXT NOT NULL,
        source_note_id TEXT,
        part           TEXT,
        excerpt        TEXT,
        passage        TEXT,
        clues          TEXT NOT NULL
    );
    INSERT INTO companion_results_v4
        (segment_id, title, source, location, source_note_id, part, excerpt, passage, clues)
    SELECT segment_id, title, source, location, source_note_id, part, excerpt, passage, clues
    FROM companion_results;
    DROP TABLE companion_results;
    ALTER TABLE companion_results_v4 RENAME TO companion_results;
    "#,
];

/// アプリのデータベース。`rusqlite::Connection` は `Sync` ではないため、呼び出し側で `Mutex` に包む。
pub struct Database {
    conn: Connection,
    /// 自動録音の保存値の通し番号。保存値が変わるたびと、トレイで保存するたびに 1 つ進める。起動の間だけ有効で、保存しない。
    /// 値と同じ排他（呼び出し側の `Mutex`）の中で読み書きする（`settings.rs`）。
    pub(crate) auto_record_revision: AtomicU64,
}

impl Database {
    /// ファイルを開き（なければ作成し）、マイグレーションを適用する。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    /// 読むためだけの接続（マイグレーションは流さない）。アプリが開いている接続とは別なので、
    /// 多くのノートを読むあいだも、ほかの読み書きを待たせない（WAL なので、書き込みの途中でも読める）。
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self::with_connection(conn))
    }

    /// テスト用のインメモリデータベース。
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut db = Self::with_connection(conn);
        db.migrate()?;
        Ok(db)
    }

    fn with_connection(conn: Connection) -> Self {
        Self {
            conn,
            auto_record_revision: AtomicU64::new(0),
        }
    }

    fn migrate(&mut self) -> Result<()> {
        let current: usize = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?
            as usize;
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(current) {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (index + 1) as i64)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [DAT-001][DAT-002]
    #[test]
    fn migrations_apply_once_and_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("kiroscribe.db");
        {
            let db = Database::open(&path).unwrap();
            assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
        }
        // 2 回目に開いても再適用されずに成功する
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    }

    // [DAT-002]
    #[test]
    fn companion_migration_keeps_notes_and_transcripts_from_schema_v2() {
        use crate::transcript::Speaker;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        let conn = Connection::open(&path).unwrap();
        for migration in &MIGRATIONS[..2] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 2).unwrap();
        let old = Database::with_connection(conn);
        let note = old.create_note().unwrap();
        let segment = old
            .add_segment(&note.id, Speaker::Me, 1, 2, "旧版の発言")
            .unwrap();
        drop(old);

        let db = Database::open(&path).unwrap();
        assert_eq!(db.get_note(&note.id).unwrap().id, note.id);
        assert_eq!(db.list_segments(&note.id).unwrap(), vec![segment]);
        assert!(db.list_companion_results(&note.id).unwrap().is_empty());
        assert_eq!(db.schema_version().unwrap(), 4);
    }

    /// 相棒の結果があるスキーマ v3 のデータベースを作り、2 件の発言の ID を返す。
    fn schema_v3_with_results(path: &Path, excerpt: &str) -> (String, [i64; 2]) {
        use crate::transcript::Speaker;

        let conn = Connection::open(path).unwrap();
        for migration in &MIGRATIONS[..3] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 3).unwrap();
        let old = Database::with_connection(conn);
        let note = old.create_note().unwrap();
        let ids = ["folder", "note"].map(|source| {
            let segment = old
                .add_segment(&note.id, Speaker::Me, 1, 2, "経費の手順はどこですか")
                .unwrap();
            old.conn()
                .execute(
                    "INSERT INTO companion_results
                       (segment_id, title, source, location, source_note_id, part, excerpt, passage, clues)
                     VALUES (?1, '経費の手順', ?2, '経理\\手順.md', 'other', '1 ページ', ?3, '申請は月末まで', '[\"経費\"]')",
                    rusqlite::params![segment.id, source, excerpt],
                )
                .unwrap();
            segment.id
        });
        (note.id, ids)
    }

    fn result_rows(conn: &Connection) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = conn
            .prepare("SELECT * FROM companion_results ORDER BY segment_id")
            .unwrap();
        let columns = stmt.column_count();
        let rows = stmt
            .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
            .unwrap();
        rows.map(|row| row.unwrap()).collect()
    }

    // [DAT-002]
    #[test]
    fn browser_source_migration_keeps_results_and_their_cascade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        let (note, [first, second]) = schema_v3_with_results(&path, "抜粋");
        let before = result_rows(&Connection::open(&path).unwrap());
        assert_eq!(before.len(), 2);

        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), 4);
        assert_eq!(result_rows(db.conn()), before);
        assert_eq!(db.list_companion_results(&note).unwrap().len(), 2);
        let update = |source: &str| {
            db.conn().execute(
                "UPDATE companion_results SET source = ?1 WHERE segment_id = ?2",
                rusqlite::params![source, first],
            )
        };
        assert!(update("browser").is_ok());
        assert!(update("web").is_err(), "決めた探し先のほかは入らない");
        // 文字起こしの行を消すと、結果の行も消える
        db.conn()
            .execute("DELETE FROM transcript_segments WHERE id = ?1", [second])
            .unwrap();
        assert_eq!(result_rows(db.conn()).len(), 1);
        db.delete_note(&note).unwrap();
        assert!(result_rows(db.conn()).is_empty());
    }

    // [DAT-002]
    #[test]
    fn failed_browser_source_migration_leaves_the_old_table_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        schema_v3_with_results(&path, &"長い抜粋".repeat(5_000));
        let conn = Connection::open(&path).unwrap();
        let before = result_rows(&conn);
        // 新しい表は作れるが、行を写す途中で容量が足りなくなるようにする
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        conn.query_row(
            &format!("PRAGMA max_page_count = {}", pages + 2),
            [],
            |_| Ok(()),
        )
        .unwrap();
        let mut db = Database::with_connection(conn);
        let err = db.migrate().unwrap_err();
        assert!(err.to_string().contains("full"), "{err}");

        assert_eq!(db.schema_version().unwrap(), 3);
        assert_eq!(result_rows(db.conn()), before);
        let tables: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'companion_results%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1, "作りかけの表は残らない");
        assert!(db
            .conn()
            .execute("UPDATE companion_results SET source = 'browser'", [])
            .is_err());
    }

    /// 読むためだけの接続では、書き込んだノートが読め、書き込めない。
    // [IDX-008][IDX-017]
    #[test]
    fn read_only_connection_reads_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        let db = Database::open(&path).unwrap();
        let note = db.create_note().unwrap();
        let reader = Database::open_read_only(&path).unwrap();
        assert_eq!(reader.get_note(&note.id).unwrap().id, note.id);
        assert!(reader.create_note().is_err(), "書き込めない");
    }

    // [DAT-010][DAT-002]
    #[test]
    fn notes_from_before_breaks_open_as_a_single_round() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        {
            // 区切りの表がない版（v1）のデータベース
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute_batch(
                "INSERT INTO notes (id, title, user_notes, enhanced_notes, created_at, updated_at)
                     VALUES ('old', '定例', '- メモ', '## 決定事項', 1, 2);
                 INSERT INTO transcript_segments (note_id, speaker, started_at, ended_at, text)
                     VALUES ('old', 'me', 100, 200, '以前の発話');",
            )
            .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
        let note = db.get_note("old").unwrap();
        assert_eq!(note.enhanced_notes.as_deref(), Some("## 決定事項"));
        let segments = db.list_segments("old").unwrap();
        assert!(db.list_breaks("old").unwrap().is_empty());
        let rounds = crate::transcript::split_rounds(&segments, &[]);
        assert_eq!(rounds.len(), 1, "区切りのない古いノートは 1 回分の録音");
        // 古いノートで録音を再開すると、2 回目の区切りが付く
        assert_eq!(
            db.add_break_if_resumed("old", 1_000)
                .unwrap()
                .unwrap()
                .round,
            2
        );
    }

    // [DAT-003]
    #[test]
    fn foreign_keys_are_enforced() {
        let db = Database::open_in_memory().unwrap();
        let err = db.conn().execute(
            "INSERT INTO transcript_segments (note_id, speaker, started_at, ended_at, text)
             VALUES ('missing', 'me', 0, 1, 'x')",
            [],
        );
        assert!(err.is_err(), "存在しないノートへのセグメントは拒否される");
    }
}
