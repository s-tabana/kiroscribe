import { Fragment, useEffect, useLayoutEffect, useRef } from "react";
import { COMPANION_SOURCE_LABEL } from "../lib/companion";
import { SPEAKER_LABEL, type CompanionBadge, type Segment, type Speaker, type TranscriptBreak } from "../lib/types";
import { timeLabel } from "../lib/dates";

interface TranscriptListProps {
  segments: Segment[];
  /** 文字起こしの区切り（同じノートで録音を始め直した位置） */
  breaks: TranscriptBreak[];
  live: boolean;
  sources: Speaker[];
  badges: ReadonlyMap<number, CompanionBadge>;
  selectedResult: number | null;
  onSelectResult(segmentId: number): void;
}

/** 話者が同じで間隔の短い発話はひとまとまりに表示する */
export function groupSegments(segments: Segment[], maxGapMs = 60_000, splitAfter?: (segmentId: number) => boolean): Segment[][] {
  const groups: Segment[][] = [];
  for (const segment of segments) {
    const last = groups[groups.length - 1];
    const prev = last?.[last.length - 1];
    // 区切りの通知が届く前も、録音の回番号が異なる発話を一緒にしない。
    const differentRounds = prev?.round != null && segment.round != null && prev.round !== segment.round;
    if (prev && !differentRounds && prev.speaker === segment.speaker
      && segment.startedAt - prev.endedAt <= maxGapMs && !splitAfter?.(prev.id)) {
      last.push(segment);
    } else {
      groups.push([segment]);
    }
  }
  return groups;
}

/** 「2回目の録音（14:30〜）」の形の見出し */
export function roundLabel(round: number, startedAt: number): string {
  return `${round}回目の録音（${timeLabel(startedAt)}〜）`;
}

export interface TranscriptRound {
  /** 回の始まりの区切り。1 回目（区切りより前）は null */
  start: TranscriptBreak | null;
  segments: Segment[];
}

/** 旧版の区切りだけが連続する範囲は、従来の開始時刻順を保つ。 */
export function splitRounds(segments: Segment[], breaks: TranscriptBreak[]): TranscriptRound[] {
  // 空の回を消して再開すると番号を再利用する。再読み込みと通知の重複は新しい ID を優先する。
  const latest = new Map<number, TranscriptBreak>();
  for (const start of breaks) {
    const previous = latest.get(start.round);
    if (!previous || previous.id < start.id) latest.set(start.round, start);
  }
  const ordered = [...latest.values()].sort((a, b) => a.round - b.round);
  const rounds: TranscriptRound[] = [{ start: null, segments: [] }];
  const legacy: TranscriptBreak[] = [];
  const byTime = (a: Segment | TranscriptBreak, b: Segment | TranscriptBreak) => a.startedAt - b.startedAt || a.id - b.id;
  const appendLegacy = () => {
    for (const start of legacy.sort(byTime)) rounds.push({ start, segments: [] });
    legacy.length = 0;
  };
  for (const start of ordered) {
    if (start.previousSegmentId == null) {
      legacy.push(start);
    } else {
      appendLegacy();
      rounds.push({ start, segments: [] });
    }
  }
  appendLegacy();

  const numbered = new Map(rounds.map((r) => [r.start?.round ?? 1, r]));
  for (const segment of segments) {
    if (segment.round != null) {
      // 区切りがない番号は、表示順にかかわらず直前の番号の回に入れる。
      let target = numbered.get(segment.round);
      if (!target) {
        target = rounds[0];
        for (const round of rounds) {
          const number = round.start?.round ?? 1;
          if (number <= segment.round && number > (target.start?.round ?? 1)) target = round;
        }
      }
      target.segments.push(segment);
      continue;
    }
    let target = rounds[0];
    for (const round of rounds) {
      const start = round.start;
      if (!start) continue;
      if (start.previousSegmentId != null) {
        if (segment.id <= start.previousSegmentId) break;
        target = round;
      } else if (segment.startedAt >= start.startedAt) {
        target = round;
      }
    }
    target.segments.push(segment);
  }
  for (const round of rounds) round.segments.sort(byTime);
  return rounds;
}

function ResultBadge({ badge, selected, onClick }: { badge: CompanionBadge; selected: boolean; onClick(): void }) {
  if (badge.state === "found") {
    return (
      <button type="button" className="companion-badge companion-found" aria-pressed={selected} onClick={onClick}>
        <strong>{badge.result.title}</strong>
        <small>{COMPANION_SOURCE_LABEL[badge.result.source]}{selected && " · 中央に表示中"}</small>
      </button>
    );
  }
  return (
    <p className={`companion-badge companion-${badge.state}`} role="status">
      {badge.state === "searching" && <span className="spinner" aria-hidden="true" />}
      {badge.state === "searching" ? "調べています" : "見つかりませんでした"}：{badge.target}
    </p>
  );
}

/** 会話形式の文字起こし */
export function TranscriptList({ segments, breaks, live, sources, badges, selectedResult, onSelectResult }: TranscriptListProps) {
  const listRef = useRef<HTMLDivElement>(null);
  const stickToBottom = useRef(true);

  // 末尾を見ているときだけ、新しい発話に合わせて自動でスクロールする
  useLayoutEffect(() => {
    const el = listRef.current;
    if (el && stickToBottom.current) el.scrollTop = el.scrollHeight;
  }, [segments.length, badges]);

  useEffect(() => {
    const el = listRef.current;
    if (!el) return;
    const onScroll = () => {
      stickToBottom.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 48;
    };
    el.addEventListener("scroll", onScroll);
    return () => el.removeEventListener("scroll", onScroll);
  }, []);

  // 発話のない回は表示しない。ただし録音中は、始まったばかりの回の見出しを出す
  const rounds = splitRounds(segments, breaks).filter(
    (round, index, all) => round.segments.length > 0 || (live && round.start && index === all.length - 1),
  );

  return (
    <>
      <div className="transcript-list" ref={listRef}>
        {segments.length === 0 ? (
          <p className="transcript-empty">
            {live
              ? "話し始めると、数秒後にここへ表示されます。"
              : "録音を開始すると、会話の文字起こしがここに表示されます。"}
          </p>
        ) : (
          rounds.map((round) => (
            <section key={round.start?.id ?? `round-${round.segments[0]?.round ?? 1}`} className="transcript-round">
              {round.start && (
                <h3 className="transcript-break">{roundLabel(round.start.round, round.start.startedAt)}</h3>
              )}
              {groupSegments(round.segments, undefined, (id) => badges.has(id)).map((group) => {
                const first = group[0];
                const badge = badges.get(group[group.length - 1].id);
                return (
                  <Fragment key={first.id}>
                    <div className={`utterance from-${first.speaker}`}>
                      <div className="utterance-meta">
                        <span>{SPEAKER_LABEL[first.speaker]}</span>
                        <time>{timeLabel(first.startedAt)}</time>
                      </div>
                      <div className="utterance-bubble">
                        {group.map((s) => <p key={s.id}>{s.text}</p>)}
                      </div>
                    </div>
                    {badge && (
                      <ResultBadge badge={badge} selected={selectedResult === badge.segmentId} onClick={() => onSelectResult(badge.segmentId)} />
                    )}
                  </Fragment>
                );
              })}
            </section>
          ))
        )}
      </div>
      {live && !sources.includes("them") && (
        <p className="panel-footnote">相手の声は取り込んでいません（マイクのみ）</p>
      )}
    </>
  );
}
