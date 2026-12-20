//! 文字起こしセグメントの保存。

use rusqlite::{params, Row};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::error::Result;

/// 話者。マイク＝自分、システム音声＝相手。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    Me,
    Them,
}

impl Speaker {
    pub fn as_str(self) -> &'static str {
        match self {
            Speaker::Me => "me",
            Speaker::Them => "them",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Speaker::Me => "自分",
            Speaker::Them => "相手",
        }
    }

    pub(crate) fn parse(value: &str) -> Speaker {
        if value == "them" {
            Speaker::Them
        } else {
            Speaker::Me
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub id: i64,
    pub note_id: String,
    /// 音声を取り込んだ録音の回。旧版の発話だけが None。
    pub round: Option<i64>,
    pub speaker: Speaker,
    /// 発話の開始・終了（UNIX ミリ秒）
    pub started_at: i64,
    pub ended_at: i64,
    pub text: String,
}

fn row_to_segment(row: &Row<'_>) -> rusqlite::Result<Segment> {
    let speaker: String = row.get("speaker")?;
    Ok(Segment {
        id: row.get("id")?,
        note_id: row.get("note_id")?,
        round: row.get("round")?,
        speaker: Speaker::parse(&speaker),
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        text: row.get("text")?,
    })
}

impl Database {
    /// 区切りのないノートに 1 回目の発話を追加する。
    pub fn add_segment(
        &self,
        note_id: &str,
        speaker: Speaker,
        started_at: i64,
        ended_at: i64,
        text: &str,
    ) -> Result<Segment> {
        self.add_segment_in_round(note_id, 1, speaker, started_at, ended_at, text)
    }

    pub fn add_segment_in_round(
        &self,
        note_id: &str,
        round: i64,
        speaker: Speaker,
        started_at: i64,
        ended_at: i64,
        text: &str,
    ) -> Result<Segment> {
        self.conn().execute(
            "INSERT INTO transcript_segments (note_id, speaker, started_at, ended_at, text, round)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![note_id, speaker.as_str(), started_at, ended_at, text, round],
        )?;
        let id = self.conn().last_insert_rowid();
        // 文字起こしが増えたらノートの更新日時も進める
        self.conn().execute(
            "UPDATE notes SET updated_at = max(updated_at, ?2) WHERE id = ?1",
            params![note_id, ended_at],
        )?;
        Ok(Segment {
            id,
            note_id: note_id.to_string(),
            round: Some(round),
            speaker,
            started_at,
            ended_at,
            text: text.to_string(),
        })
    }

    /// 録音の回、発話の開始時刻、保存順で並べる。
    pub fn list_segments(&self, note_id: &str) -> Result<Vec<Segment>> {
        self.ordered_transcript_rows(
            note_id,
            "SELECT * FROM transcript_segments WHERE note_id = ?1",
            row_to_segment,
        )
    }

    /// 発話と相棒の結果を同じ順に並べる。区切りと発話は同じ時点のデータを読む。
    pub(crate) fn ordered_transcript_rows<T>(
        &self,
        note_id: &str,
        sql: &str,
        read: fn(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let tx = self.conn().unchecked_transaction()?;
        let breaks = self.list_breaks(note_id)?;
        let mut rows = tx
            .prepare(sql)?
            .query_map([note_id], |row| {
                let id = row.get("id")?;
                let at = row.get("started_at")?;
                let index = round_index(&breaks, row.get("round")?, id, at);
                Ok(((index, at, id), read(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        rows.sort_unstable_by_key(|(key, _)| *key);
        Ok(rows.into_iter().map(|(_, value)| value).collect())
    }
}

/// 文字起こしの区切り。文字起こしのあるノートで録音を始め直した位置（回の番号と開始時刻）を表す。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptBreak {
    pub id: i64,
    pub note_id: String,
    /// 何回目の録音か。1 回目には区切りを付けない。
    pub round: i64,
    /// 再開直前の最後の発話 ID。回番号のない旧版の発話だけに使う。
    pub previous_segment_id: Option<i64>,
    /// 録音を始めた時刻（UNIX ミリ秒）。見出しには PC の時計を使う。
    pub started_at: i64,
}

fn row_to_break(row: &Row<'_>) -> rusqlite::Result<TranscriptBreak> {
    Ok(TranscriptBreak {
        id: row.get("id")?,
        note_id: row.get("note_id")?,
        round: row.get("round")?,
        previous_segment_id: row.get("previous_segment_id")?,
        started_at: row.get("started_at")?,
    })
}

/// 回ごとに分けた文字起こし（[`split_rounds`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round<'a> {
    /// 何回目の録音か（1 から）
    pub number: i64,
    /// 録音を始めた時刻。1 回目は区切りがないので、最初の発話の時刻
    pub started_at: i64,
    pub segments: &'a [Segment],
}

/// 「2回目の録音（14:30〜）」の形の見出し。`time` は時刻の表記（呼び出し側で作る）。
pub fn round_label(number: i64, time: &str) -> String {
    format!("{number}回目の録音（{time}〜）")
}

/// 新版の区切りを境に、旧版の区切りだけを従来の時刻順に並べる。
fn order_breaks(breaks: &mut [TranscriptBreak]) {
    breaks.sort_by_key(|b| b.round);
    for legacy in breaks.split_mut(|b| b.previous_segment_id.is_some()) {
        legacy.sort_by_key(|b| (b.started_at, b.id));
    }
}

/// 表示順の区切りに対し、発話の入る回の位置を返す。最初の回は 0。
fn round_index(breaks: &[TranscriptBreak], round: Option<i64>, id: i64, started_at: i64) -> usize {
    if let Some(number) = round {
        // 旧版の区切りは時刻順なので、表示順と番号順が異なることがある。
        return breaks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.round <= number)
            .max_by_key(|(_, b)| b.round)
            .map_or(0, |(i, _)| i + 1);
    }
    // 旧版の発話は、次に新版で再開した位置までの区切りだけを使う。
    let mut index = 0;
    for (i, brk) in breaks.iter().enumerate() {
        if let Some(previous) = brk.previous_segment_id {
            if id <= previous {
                break;
            }
        } else if started_at < brk.started_at {
            continue;
        }
        index = i + 1;
    }
    index
}

/// 録音の回と開始時刻で並べた発話を分ける。
pub fn split_rounds<'a>(segments: &'a [Segment], breaks: &[TranscriptBreak]) -> Vec<Round<'a>> {
    let mut breaks = breaks.to_vec();
    order_breaks(&mut breaks);
    let mut rounds = Vec::with_capacity(breaks.len() + 1);
    let mut start = 0;
    let mut number = 1;
    let mut started_at = segments.first().map_or(0, |s| s.started_at);
    for (i, brk) in breaks.iter().enumerate() {
        let end = start + segments[start..].partition_point(|s| round_index(&breaks, s.round, s.id, s.started_at) <= i);
        if number != 1 || end > start {
            rounds.push(Round {
                number,
                started_at,
                segments: &segments[start..end],
            });
        }
        start = end;
        number = brk.round;
        started_at = brk.started_at;
    }
    if number != 1 || start < segments.len() {
        rounds.push(Round {
            number,
            started_at,
            segments: &segments[start..],
        });
    }
    rounds
}

impl Database {
    /// 文字起こしが 1 件以上あるノートで録音を始めるときに、`started_at` の位置に区切りを足す。
    /// 保存済みの発話と区切りの回番号は再利用しない。文字起こしがなければ何もしない。
    pub fn add_break_if_resumed(&self, note_id: &str, started_at: i64) -> Result<Option<TranscriptBreak>> {
        let mut stmt = self.conn().prepare(
            "INSERT INTO transcript_breaks (note_id, round, started_at, previous_segment_id)
             SELECT ?1, max((SELECT max(count(*) + 2, coalesce(max(round), 1) + 1)
                             FROM transcript_breaks WHERE note_id = ?1),
                            coalesce(max(round), 1) + 1), ?2, max(id)
             FROM transcript_segments WHERE note_id = ?1 HAVING count(*) > 0
             RETURNING *",
        )?;
        // RETURNING の行を返した後に起きるコミットの失敗も受け取る。
        let rows = stmt.query_map(params![note_id, started_at], row_to_break)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.pop())
    }

    /// ノートの区切りを、文字起こしを表示する順に返す。
    pub fn list_breaks(&self, note_id: &str) -> Result<Vec<TranscriptBreak>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT * FROM transcript_breaks WHERE note_id = ?1")?;
        let mut breaks = stmt
            .query_map([note_id], row_to_break)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        order_breaks(&mut breaks);
        Ok(breaks)
    }

    /// 区切りのあとに発話が 1 件も保存されていなければ、その区切りを消す（消したら true）。
    /// 録音を止めたときに呼び、何も話さなかった回を残さない。
    pub fn remove_break_if_empty(&self, break_id: i64) -> Result<bool> {
        let removed = self.conn().execute(
            "DELETE FROM transcript_breaks WHERE id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM transcript_segments s
                 WHERE s.note_id = transcript_breaks.note_id AND s.round = transcript_breaks.round
             )",
            [break_id],
        )?;
        Ok(removed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [TRN-023][TRN-024][MIN-021]
    #[test]
    fn an_empty_break_does_not_mix_the_next_recording_into_minutes_or_export() {
        use crate::export::{note_to_markdown, ExportOptions};
        use crate::prompts::MeetingContext;
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        let id = &note.id;
        db.add_segment(id, Speaker::Them, 50, 51, "冒頭").unwrap();
        let empty = db.add_break_if_resumed(id, 30).unwrap().unwrap();
        let next = db.add_break_if_resumed(id, 20).unwrap().unwrap();
        assert_eq!((empty.round, next.round), (2, 3));
        db.add_segment_in_round(id, next.round, Speaker::Me, 10, 11, "再開")
            .unwrap();
        let breaks = db.list_breaks(id).unwrap();
        let segments = db.list_segments(id).unwrap();
        let text = MeetingContext {
            title: "",
            created_at: 0,
            user_notes: "",
            enhanced_notes: None,
            segments: &segments,
            breaks: &breaks,
            my_name: "",
        }
        .transcript_text();
        assert!(!text.contains("2回目の録音"));
        let (first, third) = text.split_once("3回目の録音").unwrap();
        assert!(first.contains("冒頭"));
        assert!(third.contains("再開"));
        let options = ExportOptions {
            minutes: false,
            notes: false,
            transcript: true,
        };
        let markdown = note_to_markdown(&note, &segments, options, "");
        assert!(markdown.find("冒頭").unwrap() < markdown.find("再開").unwrap());
        assert!(db.remove_break_if_empty(empty.id).unwrap());
        assert_eq!(db.list_breaks(id).unwrap(), [next]);
    }

    // [CMP-006][TRN-011]
    #[test]
    fn context_keeps_only_the_six_previous_segments_in_order() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        for at in (1..=8).rev() {
            db.add_segment(&id, Speaker::Me, at, at + 1, &at.to_string()).unwrap();
        }
        let target = db.add_segment(&id, Speaker::Them, 9, 10, "対象").unwrap();
        let expected: Vec<_> = (3..=8).map(|n| (Speaker::Me, n.to_string())).collect();
        assert_eq!(db.companion_context(&target).unwrap(), expected);
        db.delete_note(&id).unwrap();
        assert!(db.companion_context(&target).unwrap().is_empty());
    }

    // [TRN-023]
    #[test]
    fn break_commit_failure_is_reported() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        db.add_segment(&id, Speaker::Me, 10, 11, "開始").unwrap();
        // 遅延外部キー制約で、行を返した後のコミットだけを失敗させる。
        db.conn()
            .execute_batch(
                "CREATE TABLE checks (note TEXT REFERENCES notes(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_break AFTER INSERT ON transcript_breaks
             BEGIN INSERT INTO checks VALUES ('missing'); END;",
            )
            .unwrap();
        let result = db.add_break_if_resumed(&id, 20);
        assert!(db.list_breaks(&id).unwrap().is_empty());
        assert!(result.is_err(), "{result:?}");
    }

    // [TRN-023]
    #[test]
    fn break_numbers_and_empty_rounds_are_local_to_the_note() {
        let db = Database::open_in_memory().unwrap();
        let a = db.create_note().unwrap().id;
        let b = db.create_note().unwrap().id;
        for id in [&a, &b] {
            db.add_segment(id, Speaker::Me, 10, 11, "開始").unwrap();
        }
        let second = db.add_break_if_resumed(&a, 20).unwrap().unwrap();
        db.add_segment_in_round(&a, second.round, Speaker::Me, 20, 21, "再開")
            .unwrap();
        let empty = db.add_break_if_resumed(&b, 30).unwrap().unwrap();
        assert_eq!(empty.round, 2);
        assert!(db.remove_break_if_empty(empty.id).unwrap());
        db.add_segment_in_round(&b, 4, Speaker::Me, 40, 41, "区切りのない発話")
            .unwrap();
        assert_eq!(db.add_break_if_resumed(&b, 50).unwrap().unwrap().round, 5);
        assert_eq!(db.add_break_if_resumed(&a, 60).unwrap().unwrap().round, 3);
    }

    // [TRN-011][TRN-023]
    #[test]
    fn listing_uses_the_same_snapshot_for_breaks_and_segments() {
        use rusqlite::functions::FunctionFlags;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.db");
        let db = Database::open(&path).unwrap();
        let id = db.create_note().unwrap().id;
        let first = db.add_segment(&id, Speaker::Me, 10, 11, "開始").unwrap();
        db.add_break_if_resumed(&id, 20).unwrap();

        // 区切りを読む間に、別の接続から発話を保存する。
        let reader = Database::open_read_only(&path).unwrap();
        let note_id = id.clone();
        reader
            .conn()
            .create_scalar_function("save_segment", 0, FunctionFlags::SQLITE_UTF8, move |_| {
                db.add_segment_in_round(&note_id, 2, Speaker::Them, 21, 22, "再開")
                    .unwrap();
                Ok(20)
            })
            .unwrap();
        reader
            .conn()
            .execute_batch(
                "CREATE TEMP VIEW transcript_breaks AS
             SELECT id, note_id, round, previous_segment_id, save_segment() AS started_at
             FROM main.transcript_breaks",
            )
            .unwrap();
        assert_eq!(reader.list_segments(&id).unwrap(), [first]);
        reader.conn().execute_batch("DROP VIEW temp.transcript_breaks").unwrap();
        assert_eq!(reader.list_segments(&id).unwrap().len(), 2);
    }

    // [TRN-023][TRY-012]
    #[test]
    fn resuming_after_still_running_skips_the_empty_break() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        db.add_segment_in_round(&id, 4, Speaker::Me, 40, 41, "区切りのない発話")
            .unwrap();
        let pending = db.add_break_if_resumed(&id, 50).unwrap().unwrap();
        assert!(!crate::session::SessionEnd::StillRunning.can_remove_break());
        let next = db.add_break_if_resumed(&id, 60).unwrap().unwrap();
        assert_eq!((pending.round, next.round), (5, 6));
        db.add_segment_in_round(&id, next.round, Speaker::Me, 10, 11, "再開")
            .unwrap();
        db.add_segment_in_round(&id, pending.round, Speaker::Them, 20, 21, "遅れて保存")
            .unwrap();
        let segments = db.list_segments(&id).unwrap();
        let rounds = split_rounds(&segments, &db.list_breaks(&id).unwrap());
        assert_eq!(
            rounds
                .iter()
                .map(|r| (r.number, r.segments[0].round))
                .collect::<Vec<_>>(),
            [(1, Some(4)), (5, Some(5)), (6, Some(6))]
        );
    }

    // [TRN-023]
    #[test]
    fn resuming_after_removing_a_middle_break_skips_the_last_number() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        db.add_segment(&id, Speaker::Me, 10, 11, "開始").unwrap();
        let middle = db.add_break_if_resumed(&id, 20).unwrap().unwrap();
        let last = db.add_break_if_resumed(&id, 30).unwrap().unwrap();
        assert!(db.remove_break_if_empty(middle.id).unwrap());
        let next = db.add_break_if_resumed(&id, 40).unwrap().unwrap();
        assert_eq!((last.round, next.round), (3, 4));
        let segments = db.list_segments(&id).unwrap();
        let rounds = split_rounds(&segments, &db.list_breaks(&id).unwrap());
        assert_eq!(rounds.iter().map(|r| r.number).collect::<Vec<_>>(), [1, 3, 4]);
        assert!(rounds[2].segments.is_empty());
    }

    // [TRN-024][DAT-002]
    #[test]
    fn missing_round_uses_the_highest_earlier_number_even_in_legacy_time_order() {
        let breaks = [brk(1, 2, 80), brk(2, 3, 40), brk(3, 5, 20)];
        let segments = [Segment {
            round: Some(4),
            ..seg(1, 10)
        }];
        let rounds = split_rounds(&segments, &breaks);
        assert_eq!(rounds.iter().map(|r| r.number).collect::<Vec<_>>(), [5, 3, 2]);
        assert_eq!(rounds[1].segments, segments);
    }

    fn legacy_segment(db: &Database, id: &str, at: i64, text: &str) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO transcript_segments (note_id, speaker, started_at, ended_at, text)
            VALUES (?1, 'me', ?2, ?2 + 1, ?3)",
                params![id, at, text],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    // [DAT-002][TRN-011][CMP-006][CMP-025]
    #[test]
    fn mixed_versions_share_one_order_inside_the_round() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        let first = db.add_segment(&id, Speaker::Me, 100, 101, "開始").unwrap();
        db.add_break_if_resumed(&id, 110).unwrap();
        let last = db
            .add_segment_in_round(&id, 2, Speaker::Them, 120, 121, "最後")
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO transcript_breaks (note_id, round, started_at) VALUES (?1, 3, 130)",
                [&id],
            )
            .unwrap();
        let early = legacy_segment(&db, &id, 105, "先");
        let tie = legacy_segment(&db, &id, 105, "同時");
        let end = legacy_segment(&db, &id, 140, "旧版の末尾");
        let expected = [first.id, early, tie, last.id, end];
        for segment_id in expected {
            db.conn()
                .execute(
                    "INSERT INTO companion_results (segment_id, title, source, location, clues)
                VALUES (?1, '手順', 'folder', '資料', '[]')",
                    [segment_id],
                )
                .unwrap();
        }
        let segments = db.list_segments(&id).unwrap();
        assert_eq!(segments.iter().map(|s| s.id).collect::<Vec<_>>(), expected);
        let rounds = split_rounds(&segments, &db.list_breaks(&id).unwrap());
        assert_eq!(rounds[1].segments, &segments[1..4]);
        let results = db.list_companion_results(&id).unwrap();
        assert_eq!(results.iter().map(|r| r.segment_id).collect::<Vec<_>>(), expected);
        assert_eq!(
            db.companion_context(&last).unwrap(),
            [
                (Speaker::Me, "開始".into()),
                (Speaker::Me, "先".into()),
                (Speaker::Me, "同時".into())
            ]
        );
    }

    // [DAT-002][TRN-011]
    #[test]
    fn two_resumptions_preserve_the_last_legacy_segment() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        legacy_segment(&db, &id, 10, "冒頭");
        let last = legacy_segment(&db, &id, 20, "結び");
        for round in [2, 3] {
            let brk = db.add_break_if_resumed(&id, 30).unwrap().unwrap();
            assert_eq!(brk.round, round);
            db.add_segment_in_round(&id, round, Speaker::Me, 5, 6, "再開").unwrap();
            let segments = db.list_segments(&id).unwrap();
            let rounds = split_rounds(&segments, &db.list_breaks(&id).unwrap());
            assert_eq!(rounds[0].segments.len(), 2);
            assert_eq!(rounds[0].segments[1].id, last);
            assert_eq!(rounds.len(), round as usize);
            assert_eq!(rounds.last().unwrap().segments[0].round, Some(round));
        }
    }

    // [DAT-002][TRN-023]
    #[test]
    fn legacy_boundaries_follow_time_and_id_between_new_recordings() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        legacy_segment(&db, &id, 10, "最初");
        for round in [2, 3] {
            db.conn()
                .execute(
                    "INSERT INTO transcript_breaks (note_id, round, started_at) VALUES (?1, ?2, 20)",
                    params![id, round],
                )
                .unwrap();
        }
        legacy_segment(&db, &id, 20, "同時");
        db.add_break_if_resumed(&id, 30).unwrap();
        db.add_segment_in_round(&id, 4, Speaker::Me, 30, 31, "新版").unwrap();
        legacy_segment(&db, &id, 5, "時計が戻った後");
        db.add_break_if_resumed(&id, 40).unwrap();
        legacy_segment(&db, &id, 1, "最後");
        let segments = db.list_segments(&id).unwrap();
        let rounds = split_rounds(&segments, &db.list_breaks(&id).unwrap());
        let shape: Vec<_> = rounds
            .iter()
            .map(|r| (r.number, r.segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            shape,
            [
                (1, vec!["最初"]),
                (2, vec![]),
                (3, vec!["同時"]),
                (4, vec!["時計が戻った後", "新版"]),
                (5, vec!["最後"])
            ]
        );
    }

    // [TRN-023][REC-015]
    #[test]
    fn clock_rollback_keeps_the_end_of_the_first_recording_in_round_one() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        let minute = 60_000;
        db.add_break_if_resumed(&id, 0).unwrap();
        db.add_segment(&id, Speaker::Me, minute, 2 * minute, "冒頭").unwrap();
        db.add_segment(&id, Speaker::Them, 29 * minute, 30 * minute, "結び")
            .unwrap();
        let restart = (30 - 10 + 2) * minute;
        let second = db.add_break_if_resumed(&id, restart).unwrap().unwrap();
        db.add_segment_in_round(&id, second.round, Speaker::Me, restart, restart + minute, "再開")
            .unwrap();

        let segments = db.list_segments(&id).unwrap();
        let rounds = split_rounds(&segments, &db.list_breaks(&id).unwrap());
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0].segments.len(), 2);
        assert_eq!(rounds[0].segments[1].text, "結び");
        assert_eq!(rounds[1].started_at, restart);
        assert_eq!(rounds[1].segments.len(), 1);
        assert_eq!(rounds[1].segments[0].text, "再開");
    }

    // [TRN-011][TRN-023][CMP-006][MIN-021]
    #[test]
    fn late_transcripts_follow_their_recording_in_minutes_export_and_companion_context() {
        use crate::export::{note_to_markdown, ExportOptions};
        use crate::prompts::{chat_system_prompt, enhance_user_message, MeetingContext};
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        let id = &note.id;
        db.add_segment_in_round(id, 1, Speaker::Them, 80, 90, "前半").unwrap();
        let second = db.add_break_if_resumed(id, 40).unwrap().unwrap();
        let last = db
            .add_segment_in_round(id, second.round, Speaker::Them, 60, 70, "末尾")
            .unwrap();
        db.add_segment_in_round(id, second.round, Speaker::Me, 50, 55, "再開")
            .unwrap();
        let late = db.add_segment_in_round(id, 1, Speaker::Me, 95, 99, "後半").unwrap();
        let third = db.add_break_if_resumed(id, 20).unwrap().unwrap();
        db.add_segment_in_round(id, third.round, Speaker::Me, 10, 15, "次回")
            .unwrap();
        assert!(!db.remove_break_if_empty(third.id).unwrap());
        let breaks = db.list_breaks(id).unwrap();
        assert_eq!(breaks, [second, third]);
        let segments = db.list_segments(id).unwrap();
        let texts: Vec<_> = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["前半", "後半", "再開", "末尾", "次回"]);
        assert_eq!(db.companion_context(&late).unwrap(), [(Speaker::Them, "前半".into())]);
        assert_eq!(
            db.companion_context(&last).unwrap(),
            [
                (Speaker::Them, "前半".into()),
                (Speaker::Me, "後半".into()),
                (Speaker::Me, "再開".into())
            ]
        );
        let ctx = MeetingContext {
            title: "",
            created_at: 0,
            user_notes: "",
            enhanced_notes: None,
            segments: &segments,
            breaks: &breaks,
            my_name: "",
        };
        let options = ExportOptions {
            minutes: false,
            notes: false,
            transcript: true,
        };
        let markdown = note_to_markdown(&note, &segments, options, "");
        for content in [enhance_user_message(&ctx).unwrap(), chat_system_prompt(&ctx), markdown] {
            let positions = texts.iter().map(|t| content.find(t).unwrap()).collect::<Vec<_>>();
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{content}");
        }
        let text = ctx.transcript_text();
        let sections = text.split("--- 2回目の録音").collect::<Vec<_>>();
        assert!(sections[0].contains("後半"));
        assert!(sections[1].contains("再開"));
        assert!(sections[1].split("--- 3回目の録音").nth(1).unwrap().contains("次回"));
    }

    // [TRN-023]
    #[test]
    fn a_late_previous_segment_does_not_keep_an_empty_round() {
        let db = Database::open_in_memory().unwrap();
        let id = db.create_note().unwrap().id;
        db.add_segment_in_round(&id, 1, Speaker::Me, 90, 100, "開始").unwrap();
        let empty = db.add_break_if_resumed(&id, 30).unwrap().unwrap();
        db.add_segment_in_round(&id, 1, Speaker::Them, 100, 110, "遅れて到着")
            .unwrap();
        assert!(db.remove_break_if_empty(empty.id).unwrap());
        assert!(db.list_breaks(&id).unwrap().is_empty());
        assert_eq!(db.add_break_if_resumed(&id, 20).unwrap().unwrap().round, 2);
    }

    // [TRN-011]
    #[test]
    fn segments_are_ordered_by_start_time_across_speakers() {
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        // 相手の発話の文字起こしが後から届いても、開始時刻順に並ぶ
        db.add_segment(&note.id, Speaker::Me, 2_000, 3_000, "二番目").unwrap();
        db.add_segment(&note.id, Speaker::Them, 1_000, 1_800, "一番目").unwrap();
        db.add_segment(&note.id, Speaker::Them, 4_000, 5_000, "三番目").unwrap();

        let segments = db.list_segments(&note.id).unwrap();
        let texts: Vec<_> = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["一番目", "二番目", "三番目"]);
        assert_eq!(segments[0].speaker, Speaker::Them);
        assert_eq!(segments[1].speaker, Speaker::Me);
    }

    // [NOTE-015]
    #[test]
    fn segments_are_deleted_with_note() {
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        db.add_segment(&note.id, Speaker::Me, 0, 1, "x").unwrap();
        db.delete_note(&note.id).unwrap();
        assert!(db.list_segments(&note.id).unwrap().is_empty());
    }

    fn seg(id: i64, started_at: i64) -> Segment {
        Segment {
            id,
            note_id: "n".into(),
            round: None,
            speaker: Speaker::Me,
            started_at,
            ended_at: started_at + 500,
            text: format!("発話{id}"),
        }
    }

    fn brk(id: i64, round: i64, started_at: i64) -> TranscriptBreak {
        TranscriptBreak {
            id,
            note_id: "n".into(),
            round,
            previous_segment_id: None,
            started_at,
        }
    }

    // [TRN-023]
    #[test]
    fn a_break_is_added_only_when_the_note_already_has_a_transcript() {
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        // 文字起こしのないノートで始めた録音（1 回目）には、区切りを付けない
        assert_eq!(db.add_break_if_resumed(&note.id, 1_000).unwrap(), None);
        db.add_segment(&note.id, Speaker::Me, 1_500, 2_000, "一回目").unwrap();

        let second = db.add_break_if_resumed(&note.id, 10_000).unwrap().unwrap();
        assert_eq!((second.round, second.started_at), (2, 10_000));
        db.add_segment_in_round(&note.id, second.round, Speaker::Them, 10_500, 11_000, "二回目")
            .unwrap();
        let third = db.add_break_if_resumed(&note.id, 20_000).unwrap().unwrap();
        assert_eq!(third.round, 3);
        assert_eq!(db.list_breaks(&note.id).unwrap(), vec![second, third]);
    }

    // [TRN-023]
    #[test]
    fn a_break_without_any_utterance_after_it_is_removed() {
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        db.add_segment(&note.id, Speaker::Me, 1_000, 2_000, "一回目").unwrap();
        let kept = db.add_break_if_resumed(&note.id, 10_000).unwrap().unwrap();
        db.add_segment_in_round(&note.id, kept.round, Speaker::Me, 10_200, 11_000, "二回目")
            .unwrap();
        assert!(!db.remove_break_if_empty(kept.id).unwrap(), "発話のある回は残す");

        let empty = db.add_break_if_resumed(&note.id, 20_000).unwrap().unwrap();
        assert!(db.remove_break_if_empty(empty.id).unwrap(), "何も話さなかった回は消す");
        assert_eq!(db.list_breaks(&note.id).unwrap(), vec![kept]);
        // 消したあとに再開したときも、番号は続きになる
        assert_eq!(db.add_break_if_resumed(&note.id, 30_000).unwrap().unwrap().round, 3);
    }

    // [TRN-023][NOTE-015]
    #[test]
    fn breaks_are_deleted_with_note() {
        let db = Database::open_in_memory().unwrap();
        let note = db.create_note().unwrap();
        db.add_segment(&note.id, Speaker::Me, 0, 1, "x").unwrap();
        db.add_break_if_resumed(&note.id, 5).unwrap();
        db.delete_note(&note.id).unwrap();
        assert!(db.list_breaks(&note.id).unwrap().is_empty());
    }

    // [TRN-023][MIN-021]
    #[test]
    fn segments_are_split_into_rounds_at_breaks() {
        let segments = [seg(1, 1_000), seg(2, 2_000), seg(3, 10_000), seg(4, 20_500), seg(5, 21_000)];
        assert!(split_rounds(&[], &[]).is_empty());
        let single = split_rounds(&segments, &[]);
        assert_eq!(single.len(), 1, "区切りがなければ 1 回分");
        assert_eq!((single[0].number, single[0].started_at, single[0].segments.len()), (1, 1_000, 5));

        let rounds = split_rounds(&segments, &[brk(2, 3, 20_000), brk(1, 2, 9_000)]);
        let shape: Vec<_> = rounds
            .iter()
            .map(|r| (r.number, r.started_at, r.segments.iter().map(|s| s.id).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            shape,
            [(1, 1_000, vec![1, 2]), (2, 9_000, vec![3]), (3, 20_000, vec![4, 5])]
        );
        assert_eq!(round_label(2, "14:30"), "2回目の録音（14:30〜）");
    }

    // [IPC-004]
    #[test]
    fn speaker_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Speaker::Them).unwrap(), "\"them\"");
    }
}
