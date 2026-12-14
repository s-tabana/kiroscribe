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
    if (prev && prev.speaker === segment.speaker && segment.startedAt - prev.endedAt <= maxGapMs && !splitAfter?.(prev.id)) {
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

/** 開始時刻順の発話を、区切りで回ごとに分ける（区切りより前に始まった発話が 1 回目） */
export function splitRounds(segments: Segment[], breaks: TranscriptBreak[]): TranscriptRound[] {
  const ordered = [...breaks].sort((a, b) => a.startedAt - b.startedAt || a.id - b.id);
  const rounds: TranscriptRound[] = [{ start: null, segments: [] }];
  let next = 0;
  for (const segment of segments) {
    while (next < ordered.length && ordered[next].startedAt <= segment.startedAt) {
      rounds.push({ start: ordered[next], segments: [] });
      next += 1;
    }
    rounds[rounds.length - 1].segments.push(segment);
  }
  for (; next < ordered.length; next += 1) rounds.push({ start: ordered[next], segments: [] });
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
            <section key={round.start?.id ?? "first"} className="transcript-round">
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
