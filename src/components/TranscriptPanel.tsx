import { useEffect, useLayoutEffect, useRef } from "react";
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

type TranscriptRow =
  | { kind: "heading"; reactKey: string; signature: string; break: TranscriptBreak }
  | { kind: "utterance"; reactKey: string; signature: string; group: Segment[] }
  | { kind: "badge"; reactKey: string; signature: string; badge: CompanionBadge };

function badgeSignature(badge: CompanionBadge): string {
  if (badge.state === "found") {
    return `badge:${badge.segmentId}:found:${badge.result.source}:${JSON.stringify(badge.result.title)}`;
  }
  return `badge:${badge.segmentId}:${badge.state}:${JSON.stringify(badge.target)}`;
}

/** 1 回分の表示行（見出し・発話のまとまり・相棒のバッジ）を並べる */
function buildRoundRows(round: TranscriptRound, badges: ReadonlyMap<number, CompanionBadge>): TranscriptRow[] {
  const rows: TranscriptRow[] = [];
  if (round.start) {
    rows.push({
      kind: "heading",
      reactKey: `break-${round.start.id}`,
      signature: `break:${round.start.id}:${round.start.round}:${round.start.startedAt}`,
      break: round.start,
    });
  }
  for (const group of groupSegments(round.segments, undefined, (id) => badges.has(id))) {
    const first = group[0];
    rows.push({
      kind: "utterance",
      reactKey: `utterance-${first.id}`,
      signature: `utterance:${group.map((s) => s.id).join(",")}`,
      group,
    });
    const badge = badges.get(group[group.length - 1].id);
    if (badge) {
      rows.push({
        kind: "badge",
        reactKey: `badge-${badge.segmentId}`,
        signature: badgeSignature(badge),
        badge,
      });
    }
  }
  return rows;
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

/** 末尾とみなす下端からの距離（px） */
const STICK_TO_BOTTOM_THRESHOLD_PX = 48;

function isNearBottom(el: HTMLElement): boolean {
  return el.scrollHeight - el.scrollTop - el.clientHeight <= STICK_TO_BOTTOM_THRESHOLD_PX;
}

/** 会話形式の文字起こし */
export function TranscriptList({ segments, breaks, live, sources, badges, selectedResult, onSelectResult }: TranscriptListProps) {
  const listRef = useRef<HTMLDivElement>(null);
  const stickToBottom = useRef(true);

  // 発話のない回は表示しない。ただし録音中は、始まったばかりの回の見出しを出す
  const rounds =
    segments.length === 0
      ? []
      : splitRounds(segments, breaks).filter(
          (round, index, all) => round.segments.length > 0 || (live && round.start && index === all.length - 1),
        );
  const displayedRounds = rounds.map((round) => ({
    key: round.start?.id ?? "first",
    rows: buildRoundRows(round, badges),
  }));
  const displayKey = displayedRounds
    .flatMap((round) => round.rows.map((row) => row.signature))
    .join("\n");
  const showMicOnlyNotice = live && !sources.includes("them");

  // 末尾を見ているときだけ、表示行や下部注記の変化に合わせて自動でスクロールする。
  useLayoutEffect(() => {
    const el = listRef.current;
    if (!el || !stickToBottom.current) return;
    el.scrollTop = el.scrollHeight;
  }, [displayKey, showMicOnlyNotice]);

  // 描画のたびに末尾までの距離から追従可否を測り直す。
  useLayoutEffect(() => {
    const el = listRef.current;
    if (el && el.clientHeight > 0) stickToBottom.current = isNearBottom(el);
  });

  useEffect(() => {
    const el = listRef.current;
    if (!el) return;
    const syncStickToBottom = () => {
      stickToBottom.current = isNearBottom(el);
    };
    const onResize = () => {
      if (el.clientHeight > 0) syncStickToBottom();
    };
    el.addEventListener("scroll", syncStickToBottom);
    window.addEventListener("resize", onResize);
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(onResize);
    observer?.observe(el);
    if (el.firstElementChild) observer?.observe(el.firstElementChild);
    return () => {
      el.removeEventListener("scroll", syncStickToBottom);
      window.removeEventListener("resize", onResize);
      observer?.disconnect();
    };
  }, []);

  return (
    <>
      <div className="transcript-list" ref={listRef}>
        <div className="transcript-content">
          {segments.length === 0 ? (
            <p className="transcript-empty">
              {live
                ? "話し始めると、数秒後にここへ表示されます。"
                : "録音を開始すると、会話の文字起こしがここに表示されます。"}
            </p>
          ) : (
            displayedRounds.map((round) => (
              <section key={round.key} className="transcript-round">
                {round.rows.map((row) => {
                  if (row.kind === "heading") {
                    return (
                      <h3 key={row.reactKey} className="transcript-break">
                        {roundLabel(row.break.round, row.break.startedAt)}
                      </h3>
                    );
                  }
                  if (row.kind === "badge") {
                    return (
                      <ResultBadge
                        key={row.reactKey}
                        badge={row.badge}
                        selected={selectedResult === row.badge.segmentId}
                        onClick={() => onSelectResult(row.badge.segmentId)}
                      />
                    );
                  }
                  const first = row.group[0];
                  return (
                    <div key={row.reactKey} className={`utterance from-${first.speaker}`}>
                      <div className="utterance-meta">
                        <span>{SPEAKER_LABEL[first.speaker]}</span>
                        <time>{timeLabel(first.startedAt)}</time>
                      </div>
                      <div className="utterance-bubble">
                        {row.group.map((s) => <p key={s.id}>{s.text}</p>)}
                      </div>
                    </div>
                  );
                })}
              </section>
            ))
          )}
        </div>
      </div>
      {showMicOnlyNotice && (
        <p className="panel-footnote">相手の声は取り込んでいません（マイクのみ）</p>
      )}
    </>
  );
}
