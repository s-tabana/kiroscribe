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
        let mut stmt = self
            .conn()
            .prepare("SELECT * FROM ordered_segments WHERE note_id = ?1 ORDER BY sort_round, started_at, id")?;
        let rows = stmt.query_map([note_id], row_to_segment)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// 文字起こしの区切り。文字起こしのあるノートで録音を始め直した位置（回の番号と開始時刻）を表す。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptBreak {
    pub id: i64,
    pub note_id: String,
    /// 何回目の録音か（最初の区切りが 2。1 回目には区切りを付けない）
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

/// 録音の回と開始時刻で並べた発話を分ける。旧版の発話に限り、同じ期間の旧版の区切りを時刻で照合する。
pub fn split_rounds<'a>(segments: &'a [Segment], breaks: &[TranscriptBreak]) -> Vec<Round<'a>> {
    let mut breaks = breaks.to_vec();
    order_breaks(&mut breaks);
    let mut rounds = Vec::with_capacity(breaks.len() + 1);
    let mut start = 0;
    let mut number = 1;
    let mut started_at = segments.first().map_or(0, |s| s.started_at);
    for (i, brk) in breaks.iter().enumerate() {
        let end = match brk.previous_segment_id {
            Some(previous) => {
                start
                    + segments[start..].partition_point(|s| s.round.map_or(s.id <= previous, |round| round < brk.round))
            }
            None => {
                let next = breaks[i + 1..].iter().find_map(|b| b.previous_segment_id);
                start
                    + segments[start..].partition_point(|s| match s.round {
                        Some(round) => round < brk.round,
                        None => next.is_none_or(|id| s.id <= id) && s.started_at < brk.started_at,
                    })
            }
        };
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
    /// 回の番号は、それまでの区切りの数 + 2。文字起こしがなければ何もしない。
    pub fn add_break_if_resumed(&self, note_id: &str, started_at: i64) -> Result<Option<TranscriptBreak>> {
        let mut stmt = self.conn().prepare(
            "INSERT INTO transcript_breaks (note_id, round, started_at, previous_segment_id)
             SELECT ?1, (SELECT count(*) + 2 FROM transcript_breaks WHERE note_id = ?1), ?2, max(id)
             FROM transcript_segments WHERE note_id = ?1 HAVING count(*) > 0
             RETURNING *",
        )?;
        let mut rows = stmt.query_map(params![note_id, started_at], row_to_break)?;
        Ok(rows.next().transpose()?)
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
