//! SQLite の接続とスキーマ管理。
//!
//! スキーマのバージョンは `PRAGMA user_version` で管理し、起動時に未適用のマイグレーションを順に流す。

use std::path::Path;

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
    // v4: 録音の回と、再開時に保存済みだった最後の発話。旧版の書き込みではどちらも NULL になる。
    r#"
    ALTER TABLE transcript_segments ADD COLUMN round INTEGER;
    ALTER TABLE transcript_breaks ADD COLUMN previous_segment_id INTEGER;
    CREATE INDEX idx_breaks_previous ON transcript_breaks(note_id, previous_segment_id);

    -- 旧版の発話は、次に回番号を記録する録音の直前までをまとめて時刻順にする。
    CREATE VIEW ordered_segments AS
    SELECT s.*, coalesce(s.round,
        (SELECT min(b.round) - 1 FROM transcript_breaks b
         WHERE b.note_id = s.note_id AND b.previous_segment_id >= s.id),
        (SELECT max(b.round) FROM transcript_breaks b WHERE b.note_id = s.note_id),
        1) AS sort_round
    FROM transcript_segments s;
    "#,
];

/// アプリのデータベース。`rusqlite::Connection` は `Sync` ではないため、呼び出し側で `Mutex` に包む。
pub struct Database {
    conn: Connection,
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
        Ok(Self { conn })
    }

    /// テスト用のインメモリデータベース。
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut db = Self { conn };
        db.migrate()?;
        Ok(db)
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
        let old = Database { conn };
        let note = old.create_note().unwrap();
        old.conn()
            .execute(
                "INSERT INTO transcript_segments (note_id, speaker, started_at, ended_at, text)
             VALUES (?1, 'me', 1, 2, '旧版の発言')",
                [&note.id],
            )
            .unwrap();
        let segment = crate::transcript::Segment {
            id: old.conn().last_insert_rowid(),
            note_id: note.id.clone(),
            round: None,
            speaker: Speaker::Me,
            started_at: 1,
            ended_at: 2,
            text: "旧版の発言".into(),
        };
        drop(old);

        let db = Database::open(&path).unwrap();
        assert_eq!(db.get_note(&note.id).unwrap().id, note.id);
        assert_eq!(db.list_segments(&note.id).unwrap(), vec![segment]);
        assert!(db.list_companion_results(&note.id).unwrap().is_empty());
        assert_eq!(db.schema_version().unwrap(), 4);
    }

    // [DAT-002][DAT-010][TRN-023]
    #[test]
    fn legacy_rounds_keep_time_order_when_a_new_recording_starts_earlier() {
        let conn = Connection::open_in_memory().unwrap();
        for migration in &MIGRATIONS[..3] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 3).unwrap();
        let mut db = Database { conn };
        let id = db.create_note().unwrap().id;
        let old_break = "INSERT INTO transcript_breaks (note_id, round, started_at) VALUES (?1, ?2, ?3)";
        db.conn().execute(old_break, rusqlite::params![id, 2, 900]).unwrap();
        db.conn().execute(old_break, rusqlite::params![id, 3, 500]).unwrap();
        let old_segment = "INSERT INTO transcript_segments (note_id, speaker, started_at, ended_at, text)
                           VALUES (?1, 'me', ?2, ?2 + 1, '旧版')";
        for at in [900, 300, 500] {
            db.conn().execute(old_segment, rusqlite::params![id, at]).unwrap();
        }
        db.migrate().unwrap();
        let shape = || {
            let segments = db.list_segments(&id).unwrap();
            let breaks = db.list_breaks(&id).unwrap();
            crate::transcript::split_rounds(&segments, &breaks)
                .iter()
                .map(|r| (r.number, r.segments.iter().map(|s| s.started_at).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
        };
        let mut expected = vec![(1, vec![300]), (3, vec![500]), (2, vec![900])];
        assert_eq!(shape(), expected);
        let resumed = db.add_break_if_resumed(&id, 100).unwrap().unwrap();
        assert_eq!(resumed.round, 4);
        assert!(db.remove_break_if_empty(resumed.id).unwrap());
        assert_eq!(shape(), expected);
        let resumed = db.add_break_if_resumed(&id, 100).unwrap().unwrap();
        db.add_segment_in_round(&id, resumed.round, crate::transcript::Speaker::Them, 150, 200, "再開")
            .unwrap();
        expected.push((4, vec![150]));
        assert_eq!(shape(), expected);

        // 旧版で開き直した場合も、列名を指定した書き込みと時刻による区切りを利用できる。
        db.conn().execute(old_break, rusqlite::params![id, 5, 1000]).unwrap();
        db.conn().execute(old_segment, rusqlite::params![id, 1100]).unwrap();
        expected.push((5, vec![1100]));
        assert_eq!(shape(), expected);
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
        assert_eq!(db.add_break_if_resumed("old", 1_000).unwrap().unwrap().round, 2);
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
