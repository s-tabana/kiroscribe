//! ノートに保存する会議の相棒の結果。

use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;

use super::candidates::page_sent_title;
use super::{Found, SourceKind};
use crate::error::{CoreError, Result};
use crate::notes::{Note, NotePatch};
use crate::transcript::{Segment, Speaker};
use crate::Database;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionResult {
    pub segment_id: i64,
    pub title: String,
    pub source: SourceKind,
    pub location: String,
    pub part: Option<String>,
    pub excerpt: Option<String>,
    pub passage: Option<String>,
    pub clues: Vec<String>,
    pub utterance: String,
    /// ノートを開くとき、本体だけが使う。
    #[serde(skip)]
    source_note_id: Option<String>,
}

const SELECT_RESULT: &str = "
    SELECT r.segment_id, r.title, r.source, r.location, r.part, r.excerpt, r.passage,
           r.clues, s.text, r.source_note_id
    FROM companion_results r JOIN transcript_segments s ON r.segment_id = s.id
    WHERE s.note_id = ?1";

fn row_to_result(row: &Row<'_>) -> rusqlite::Result<CompanionResult> {
    let source = match row.get_ref(2)?.as_str()? {
        "folder" => SourceKind::Folder,
        "note" => SourceKind::Note,
        "browser" => SourceKind::Browser,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let clues = serde_json::from_str(&row.get::<_, String>(7)?).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(CompanionResult {
        segment_id: row.get(0)?,
        title: row.get(1)?,
        source,
        location: row.get(3)?,
        part: row.get(4)?,
        excerpt: row.get(5)?,
        passage: row.get(6)?,
        clues,
        utterance: row.get(8)?,
        source_note_id: row.get(9)?,
    })
}

impl CompanionResult {
    pub fn source_note_id(&self) -> Option<&str> {
        self.source_note_id.as_deref()
    }
}

impl Database {
    pub fn save_companion_result(
        &self,
        segment: &Segment,
        found: Found,
    ) -> Result<CompanionResult> {
        let candidate = found.candidate;
        let result = CompanionResult {
            segment_id: segment.id,
            title: candidate.title,
            source: candidate.kind,
            location: candidate.location,
            part: candidate.part.map(str::to_string),
            excerpt: candidate.excerpt,
            passage: found.passage,
            clues: found.clues,
            utterance: segment.text.clone(),
            source_note_id: candidate.note_id,
        };
        let source = match result.source {
            SourceKind::Folder => "folder",
            SourceKind::Note => "note",
            SourceKind::Browser => "browser",
        };
        self.conn().execute(
            "INSERT INTO companion_results
             (segment_id, title, source, location, source_note_id, part, excerpt, passage, clues)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                result.segment_id,
                result.title,
                source,
                result.location,
                result.source_note_id,
                result.part,
                result.excerpt,
                result.passage,
                serde_json::to_string(&result.clues)?,
            ],
        )?;
        Ok(result)
    }

    pub fn list_companion_results(&self, note_id: &str) -> Result<Vec<CompanionResult>> {
        let mut stmt = self
            .conn()
            .prepare(&format!("{SELECT_RESULT} ORDER BY s.started_at, s.id"))?;
        let rows = stmt.query_map([note_id], row_to_result)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_companion_result(&self, note_id: &str, segment_id: i64) -> Result<CompanionResult> {
        self.conn()
            .query_row(
                &format!("{SELECT_RESULT} AND r.segment_id = ?2"),
                params![note_id, segment_id],
                row_to_result,
            )
            .optional()?
            .ok_or_else(|| CoreError::Other("相棒の結果が見つかりません".into()))
    }

    pub fn append_companion_result(&self, note_id: &str, segment_id: i64) -> Result<Note> {
        let result = self.get_companion_result(note_id, segment_id)?;
        let mut memo = self.get_note(note_id)?.user_notes;
        if !memo.is_empty() && !memo.ends_with('\n') {
            memo.push('\n');
        }
        // メモは後の会議で抜粋として送るので、ブラウザのページの題名は AI に送る題名と同じにする
        let title = match result.source {
            SourceKind::Browser => page_sent_title(&result.title, &result.location),
            _ => Some(result.title),
        };
        let line = match title {
            Some(title) => format!("- {title}: {}", result.location),
            None => format!("- {}", result.location),
        };
        memo.push_str(&line.replace(['\r', '\n'], " "));
        self.update_note(
            note_id,
            &NotePatch {
                user_notes: Some(memo),
                ..NotePatch::default()
            },
        )
    }

    /// 発言より前の、同じノートの文字起こしを、件数を絞って読む。
    pub fn companion_context(&self, segment: &Segment) -> Result<Vec<(Speaker, String)>> {
        let mut stmt = self.conn().prepare(
            "SELECT speaker, text FROM transcript_segments
             WHERE note_id = ?1 AND (started_at, id) < (?2, ?3)
             ORDER BY started_at DESC, id DESC LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                segment.note_id,
                segment.started_at,
                segment.id,
                super::ai::CONTEXT_UTTERANCES as i64
            ],
            |row| Ok((Speaker::parse(&row.get::<_, String>(0)?), row.get(1)?)),
        )?;
        let mut previous = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        previous.reverse();
        Ok(previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::candidates::merge;
    use crate::companion::Candidate;
    use crate::search::store::NoteDoc;
    use crate::search::SearchIndex;

    // [CMP-011][CMP-025][CMP-026][CMP-033][CMP-044][NOTE-015][DAT-001]
    #[test]
    fn a_saved_result_belongs_to_its_utterance_and_is_removed_with_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        let db = Database::open(&path).unwrap();
        let note = db.create_note().unwrap();
        let other = db.create_note().unwrap();
        let segment = db
            .add_segment(&note.id, Speaker::Them, 1, 2, "手順はどこですか？")
            .unwrap();
        let found = Found {
            candidate: Candidate {
                kind: SourceKind::Folder,
                title: "資料\n手順".into(),
                location: "共有/手順.txt".into(),
                send_location: "手順.txt".into(),
                excerpt: Some("手順を参照".into()),
                sent_excerpt: None,
                part: None,
                no_content: true,
                path: Some("共有/手順.txt".into()),
                note_id: None,
            },
            passage: Some("手順".into()),
            clues: vec!["手順".into()],
        };
        let result = db.save_companion_result(&segment, found.clone()).unwrap();
        assert!(
            db.save_companion_result(&segment, found).is_err(),
            "1 発言につき 1 件"
        );
        drop(db);

        let db = Database::open(&path).unwrap();
        assert_eq!(
            db.list_companion_results(&note.id).unwrap(),
            vec![result.clone()]
        );
        assert_eq!(result.utterance, segment.text);
        assert_eq!(result.location, "共有/手順.txt", "表示に使う場所を保存する");
        assert!(db.get_companion_result(&other.id, segment.id).is_err());
        db.update_note(
            &note.id,
            &NotePatch {
                user_notes: Some("既存のメモ".into()),
                ..NotePatch::default()
            },
        )
        .unwrap();
        assert_eq!(
            db.append_companion_result(&note.id, segment.id)
                .unwrap()
                .user_notes,
            "既存のメモ\n- 資料 手順: 共有/手順.txt"
        );
        db.delete_note(&note.id).unwrap();
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM companion_results", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "結果の行もデータベースから削除する");
    }

    // [CMP-025][CMP-033][IDX-033]
    #[test]
    fn a_browser_result_keeps_its_url_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe.db");
        let db = Database::open(&path).unwrap();
        let note = db.create_note().unwrap();
        let segment = db
            .add_segment(
                &note.id,
                Speaker::Them,
                1,
                2,
                "経費の申請のページはどこですか？",
            )
            .unwrap();
        let url = "http://wiki.example.com/expense?id=1";
        let found = Found {
            candidate: Candidate {
                kind: SourceKind::Browser,
                title: "経費の申請".into(),
                location: url.into(),
                send_location: "http://wiki.example.com/expense".into(),
                excerpt: Some(format!("経費の申請\n{url}")),
                sent_excerpt: None,
                part: None,
                no_content: false,
                path: None,
                note_id: None,
            },
            passage: None,
            clues: vec![],
        };
        let saved = db.save_companion_result(&segment, found).unwrap();
        drop(db);

        let db = Database::open(&path).unwrap();
        assert_eq!(
            db.list_companion_results(&note.id).unwrap(),
            vec![saved.clone()]
        );
        assert_eq!(serde_json::to_value(&saved).unwrap()["source"], "browser");
        assert_eq!(
            db.append_companion_result(&note.id, segment.id)
                .unwrap()
                .user_notes,
            format!("- 経費の申請: {url}")
        );
    }

    // [CMP-033][CMP-043]
    #[test]
    fn a_page_title_in_the_memo_has_the_form_sent_to_the_ai() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("kiroscribe.db")).unwrap();
        let url = "https://wiki.example.com/expense?id=EXAMPLE";
        for (title, expected) in [
            // URL の形の題名は省く
            ("wiki.example.com/expense?id=EXAMPLE", format!("- {url}")),
            // 題名の途中の URL は、クエリを除く
            (
                "検索 - wiki.example.com/find?q=EXAMPLE",
                format!("- 検索 - wiki.example.com/find: {url}"),
            ),
        ] {
            let note = db.create_note().unwrap();
            let segment = db
                .add_segment(&note.id, Speaker::Them, 1, 2, "経費のページはどこですか？")
                .unwrap();
            let found = Found {
                candidate: Candidate {
                    kind: SourceKind::Browser,
                    title: title.into(),
                    location: url.into(),
                    send_location: "https://wiki.example.com/expense".into(),
                    excerpt: Some(url.into()),
                    sent_excerpt: None,
                    part: None,
                    no_content: false,
                    path: None,
                    note_id: None,
                },
                passage: None,
                clues: vec![],
            };
            db.save_companion_result(&segment, found).unwrap();
            let memo = db
                .append_companion_result(&note.id, segment.id)
                .unwrap()
                .user_notes;
            assert_eq!(memo, expected);

            // 後の会議で、過去のノートとして見つかったときに送る抜粋
            let index = SearchIndex::open_in_memory().unwrap();
            index
                .upsert_note(&NoteDoc {
                    note_id: note.id,
                    title: "定例".into(),
                    created_at: 1,
                    memo,
                    minutes: String::new(),
                    transcript: String::new(),
                })
                .unwrap();
            let hits = index.search_notes(&["expense".into()], &[], 8).unwrap();
            let candidates = merge(vec![], hits, vec![], &[], None, None, 0);
            let sent = candidates[0].send_excerpt().unwrap();
            assert!(sent.contains("https://wiki.example.com/expense"), "{sent}");
            assert!(!sent.contains("EXAMPLE"), "{sent}");
        }
    }
}
