import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { errorMessage, useBackend } from "../lib/backend";
import { COMPANION_ACTIONS, companionCopyText, companionSourceLabel } from "../lib/companion";
import { formatElapsed } from "../lib/elapsed";
import type { CompanionResult, CompanionWindowPayload } from "../lib/types";
import { useRecordingElapsed } from "../hooks/useRecordingTime";
import { useRecordingStatus } from "../hooks/useRecordingStatus";
import { ChevronDownIcon, ChevronUpIcon, CloseIcon, LogoMark } from "./icons";

/** コピー結果の表示を残す時間（ミリ秒） */
const COPY_STATUS_MS = 3_000;
/** 帯表示の高さ（論理 px） */
const PILL_HEIGHT_PX = 40;

interface CardStatus {
  segmentId: number;
  text: string;
  kind: "ok" | "error";
}

function HighlightedExcerpt({ excerpt, passage }: { excerpt: string; passage: string | null }) {
  const start = passage ? excerpt.indexOf(passage) : -1;
  if (!passage || start === -1) return <>{excerpt}</>;
  return (
    <>
      {excerpt.slice(0, start)}
      <mark>{passage}</mark>
      {excerpt.slice(start + passage.length)}
    </>
  );
}

/**
 * 録音中だけ画面の右下（会議のポップアップの真上）に出す、会議の相棒専用の小さなウィンドウ。
 */
export function CompanionWindow() {
  const backend = useBackend();
  const [payload, setPayload] = useState<CompanionWindowPayload | null>(null);
  const [focusedSegmentId, setFocusedSegmentId] = useState<number | null>(null);
  const [dismissedNotFound, setDismissedNotFound] = useState<Set<number>>(() => new Set());
  const [cardStatus, setCardStatus] = useState<CardStatus | null>(null);
  const [working, setWorking] = useState(false);

  const recordingStatus = useRecordingStatus(backend);
  const isExpanded = payload?.mode === "expanded";
  const elapsed = useRecordingElapsed(recordingStatus, isExpanded);

  const mountedRef = useRef(true);
  const lastNoteIdRef = useRef<string | null>(null);
  const lastFreshIdRef = useRef<number | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const notFoundTimersRef = useRef<Map<number, ReturnType<typeof setTimeout>>>(new Map());
  const dismissedNotFoundRef = useRef<Set<number>>(new Set());
  const shellRef = useRef<HTMLDivElement>(null);
  const headRef = useRef<HTMLElement>(null);
  const listInnerRef = useRef<HTMLDivElement>(null);
  const lastSentHeightRef = useRef<number | null>(null);

  const applyPayload = useCallback((next: CompanionWindowPayload | null) => {
    setPayload((current) => {
      if (!next) return null;
      if (current && current.noteId === next.noteId && current.revision > next.revision) {
        return current;
      }
      return next;
    });
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    // 購読開始の前後に状態を取得する。新しい取得や通知があれば古い応答は使わない。
    let active = true;
    let latest = 0;
    const load = () => {
      const request = ++latest;
      void backend.getCompanionWindowState().then((state) => {
        if (active && request === latest) applyPayload(state);
      });
    };
    load();
    const off = backend.onCompanionWindowUpdate(
      (next) => {
        latest++;
        if (active) applyPayload(next);
      },
      () => load(),
    );
    return () => {
      active = false;
      mountedRef.current = false;
      off();
      clearTimeout(copyTimerRef.current);
      for (const timer of notFoundTimersRef.current.values()) clearTimeout(timer);
      notFoundTimersRef.current.clear();
    };
  }, [backend, applyPayload]);

  // ノートが切り替わったら一時表示を初期化し、新着資料が届いたらその資料を大きく表示する
  useEffect(() => {
    if (!payload) return;
    if (lastNoteIdRef.current !== payload.noteId) {
      lastNoteIdRef.current = payload.noteId;
      lastFreshIdRef.current = null;
      setFocusedSegmentId(null);
      setCardStatus(null);
      clearTimeout(copyTimerRef.current);
      for (const timer of notFoundTimersRef.current.values()) clearTimeout(timer);
      notFoundTimersRef.current.clear();
      dismissedNotFoundRef.current.clear();
      setDismissedNotFound(new Set());
    }
    if (payload.freshSegmentId !== null && payload.freshSegmentId !== lastFreshIdRef.current) {
      lastFreshIdRef.current = payload.freshSegmentId;
      setFocusedSegmentId(payload.freshSegmentId);
    }
  }, [payload]);

  // 「見つかりませんでした」は残り時間（最大 10 秒）で自動的に消す
  useEffect(() => {
    if (!payload) {
      for (const timer of notFoundTimersRef.current.values()) clearTimeout(timer);
      notFoundTimersRef.current.clear();
      return;
    }
    const activeIds = new Set(payload.notFound.map((item) => item.segmentId));
    for (const [segmentId, timer] of notFoundTimersRef.current.entries()) {
      if (!activeIds.has(segmentId)) {
        clearTimeout(timer);
        notFoundTimersRef.current.delete(segmentId);
      }
    }
    for (const item of payload.notFound) {
      if (
        dismissedNotFoundRef.current.has(item.segmentId) ||
        notFoundTimersRef.current.has(item.segmentId)
      ) {
        continue;
      }
      const delay = Math.max(0, item.remainingMs);
      const timer = setTimeout(() => {
        notFoundTimersRef.current.delete(item.segmentId);
        dismissedNotFoundRef.current.add(item.segmentId);
        if (!mountedRef.current) return;
        setDismissedNotFound((prev) => {
          if (prev.has(item.segmentId)) return prev;
          const next = new Set(prev);
          next.add(item.segmentId);
          return next;
        });
      }, delay);
      notFoundTimersRef.current.set(item.segmentId, timer);
    }
  }, [payload]);

  const visibleNotFound = useMemo(
    () => (payload ? payload.notFound.filter((item) => !dismissedNotFound.has(item.segmentId)) : []),
    [payload, dismissedNotFound],
  );

  const activeSegmentId = useMemo(() => {
    if (!payload || payload.found.length === 0) return null;
    if (focusedSegmentId !== null && payload.found.some((r) => r.segmentId === focusedSegmentId)) {
      return focusedSegmentId;
    }
    return payload.found[0].segmentId;
  }, [payload, focusedSegmentId]);

  const freshResult = useMemo(() => {
    if (!payload || payload.freshSegmentId === null) return null;
    return payload.found.find((r) => r.segmentId === payload.freshSegmentId) ?? payload.found[0] ?? null;
  }, [payload]);

  const reportExpandedHeight = useCallback(() => {
    if (!payload || payload.mode !== "expanded") {
      lastSentHeightRef.current = PILL_HEIGHT_PX;
      return;
    }
    const shell = shellRef.current;
    const head = headRef.current;
    const listInner = listInnerRef.current;
    if (!shell || !head || !listInner) return;

    const style = window.getComputedStyle(shell);
    const padTop = Number.parseFloat(style.paddingTop) || 8;
    const padBottom = Number.parseFloat(style.paddingBottom) || 10;
    const rowGap = Number.parseFloat(style.rowGap) || 8;
    const borderY =
      (Number.parseFloat(style.borderTopWidth) || 1) + (Number.parseFloat(style.borderBottomWidth) || 1);
    const headH = head.getBoundingClientRect().height;
    const listH = listInner.getBoundingClientRect().height;
    if (headH <= 0 && listH <= 0) return;

    const measured = Math.ceil(headH + rowGap + listH + padTop + padBottom + borderY);
    if (measured <= 0 || measured === lastSentHeightRef.current) return;
    lastSentHeightRef.current = measured;
    void backend.resizeCompanionWindow(measured);
  }, [backend, payload]);

  useLayoutEffect(() => {
    reportExpandedHeight();
  }, [reportExpandedHeight, activeSegmentId, visibleNotFound, cardStatus]);

  useEffect(() => {
    if (!isExpanded || typeof ResizeObserver === "undefined") return;
    const target = listInnerRef.current;
    if (!target) return;
    const observer = new ResizeObserver(() => reportExpandedHeight());
    observer.observe(target);
    return () => observer.disconnect();
  }, [isExpanded, reportExpandedHeight]);

  const expand = async () => {
    const next = await backend.expandCompanionWindow();
    if (mountedRef.current && next) applyPayload(next);
  };

  const collapse = async () => {
    lastSentHeightRef.current = PILL_HEIGHT_PX;
    const next = await backend.collapseCompanionWindow();
    if (mountedRef.current && next) applyPayload(next);
  };

  const close = async () => {
    await backend.closeCompanionWindow();
  };

  const copy = async (result: CompanionResult) => {
    let status: CardStatus = {
      segmentId: result.segmentId,
      text: COMPANION_ACTIONS[result.source].copied,
      kind: "ok",
    };
    try {
      await backend.copyText(companionCopyText(result));
    } catch {
      status = { segmentId: result.segmentId, text: "コピーできませんでした", kind: "error" };
    }
    if (!mountedRef.current) return;
    clearTimeout(copyTimerRef.current);
    setCardStatus(status);
    copyTimerRef.current = setTimeout(() => {
      if (mountedRef.current) {
        setCardStatus((current) => (current?.segmentId === result.segmentId ? null : current));
      }
    }, COPY_STATUS_MS);
  };

  const open = async (result: CompanionResult) => {
    if (!payload) return;
    setWorking(true);
    clearTimeout(copyTimerRef.current);
    setCardStatus((current) => (current?.segmentId === result.segmentId ? null : current));
    try {
      if (result.source === "folder") {
        await backend.openCompanionFile(payload.noteId, result.segmentId);
      } else if (result.source === "browser") {
        await backend.openCompanionPage(payload.noteId, result.segmentId);
      } else {
        await backend.openCompanionNoteInMain(payload.noteId, result.segmentId);
      }
    } catch (err) {
      if (mountedRef.current) {
        setCardStatus({ segmentId: result.segmentId, text: errorMessage(err), kind: "error" });
      }
    } finally {
      if (mountedRef.current) setWorking(false);
    }
  };

  const openDetail = async (result: CompanionResult) => {
    if (!payload) return;
    setWorking(true);
    try {
      await backend.openCompanionDetail(payload.noteId, result.segmentId);
    } catch (err) {
      if (mountedRef.current) {
        setCardStatus({ segmentId: result.segmentId, text: errorMessage(err), kind: "error" });
      }
    } finally {
      if (mountedRef.current) setWorking(false);
    }
  };

  if (!payload) {
    return <div className="cw cw-pill" role="region" aria-label="会議の相棒" />;
  }

  const countLabel = `${payload.found.length} 件`;

  if (payload.mode === "pill") {
    // 帯の表示は、新着、調べています、見つからなかった、聞き取り中（または停止中）の順で優先する
    const showUnreadNew = payload.hasUnreadNew && freshResult !== null;
    const showSearching = !showUnreadNew && Boolean(payload.searching);
    const latestNotFound = !showUnreadNew && !showSearching ? (visibleNotFound[0] ?? null) : null;
    return (
      <div
        className={`cw cw-pill${showUnreadNew ? " is-hasnew" : ""}`}
        role="region"
        aria-label="会議の相棒"
      >
        <button
          type="button"
          className="cw-pill-main"
          onClick={() => void expand()}
          title="クリックして一覧を広げる"
        >
          <LogoMark size={16} />
          {showUnreadNew && freshResult ? (
            <>
              <span className="cw-newlabel">新着</span>
              <span className="cw-pill-msg" title={freshResult.title}>
                {freshResult.title}
              </span>
            </>
          ) : showSearching ? (
            <>
              <span className="spinner" aria-hidden="true" />
              <span className="cw-pill-msg" title={`調べています：${payload.searching}`}>
                調べています：<strong>{payload.searching}</strong>
              </span>
            </>
          ) : latestNotFound ? (
            <span
              className="cw-pill-msg"
              title={`見つかりませんでした：${latestNotFound.target}`}
            >
              見つかりませんでした：{latestNotFound.target}
            </span>
          ) : (
            <span className="cw-pill-title">
              {payload.limitReached ? "相棒 停止中（回数の上限）" : "相棒 聞き取り中"}
            </span>
          )}
        </button>
        <span className="cw-chip">{countLabel}</span>
        <button
          type="button"
          className="icon-button cw-icon-btn"
          onClick={() => void expand()}
          aria-label="広げる"
          title="広げる"
        >
          <ChevronUpIcon size={14} />
        </button>
        <button
          type="button"
          className="icon-button cw-icon-btn"
          onClick={() => void close()}
          aria-label="閉じる"
          title="閉じる（次の資料が見つかるまで隠す）"
        >
          <CloseIcon size={14} />
        </button>
      </div>
    );
  }

  const recordingThis = recordingStatus.noteId === payload.noteId && recordingStatus.state !== "idle";

  return (
    <div className="cw cw-expanded" ref={shellRef} role="region" aria-label="会議の相棒">
      <header className="cw-head" ref={headRef}>
        <LogoMark size={18} />
        <span className="cw-head-title">会議の相棒</span>
        <span className="cw-chip">{countLabel}</span>
        <span className="cw-spacer" />
        {recordingThis && (
          <span className="cw-timer" role="timer">
            <span className="rec-dot" aria-hidden="true" />
            {formatElapsed(elapsed)}
          </span>
        )}
        <button
          type="button"
          className="icon-button cw-icon-btn"
          onClick={() => void collapse()}
          aria-label="折りたたむ"
          title="折りたたむ"
        >
          <ChevronDownIcon size={14} />
        </button>
        <button
          type="button"
          className="icon-button cw-icon-btn"
          onClick={() => void close()}
          aria-label="閉じる"
          title="閉じる（次の資料が見つかるまで隠す）"
        >
          <CloseIcon size={14} />
        </button>
      </header>

      <div className="cw-list">
        <div className="cw-list-inner" ref={listInnerRef}>
          {payload.searching && (
            <div className="cw-row is-searching" role="status">
              <span className="spinner" aria-hidden="true" />
              <span className="cw-row-title">調べています：{payload.searching}</span>
            </div>
          )}

          {visibleNotFound.map((item) => (
            <div key={`nf-${item.segmentId}`} className="cw-row is-notfound" role="status">
              <span className="cw-row-title" title={`見つかりませんでした：${item.target}`}>
                見つかりませんでした：{item.target}
              </span>
              <small>10 秒で消えます</small>
            </div>
          ))}

          {payload.found.length === 0 && !payload.searching && visibleNotFound.length === 0 && (
            <p className="cw-empty">まだ見つかった資料はありません</p>
          )}

          {payload.found.map((result) => {
            const isOpen = result.segmentId === activeSegmentId;
            if (!isOpen) {
              return (
                <button
                  key={result.segmentId}
                  type="button"
                  className="cw-row cw-row-btn"
                  onClick={() => setFocusedSegmentId(result.segmentId)}
                  aria-expanded={false}
                >
                  <span className="cw-row-title" title={result.title}>
                    {result.title}
                  </span>
                  <small>{companionSourceLabel(result)}</small>
                  <span className="cw-row-chev" aria-hidden="true">
                    <ChevronDownIcon size={14} />
                  </span>
                </button>
              );
            }

            const actions = COMPANION_ACTIONS[result.source];
            const isFresh = result.segmentId === payload.freshSegmentId;
            const status = cardStatus?.segmentId === result.segmentId ? cardStatus : null;
            return (
              <article key={result.segmentId} className="cw-card" aria-label={result.title}>
                <div className="cw-card-title">
                  {isFresh && <span className="cw-newlabel">新着</span>}
                  {result.title}
                </div>
                <div className="cw-card-meta" title={result.location}>
                  {companionSourceLabel(result)}
                  <span> · {result.location}</span>
                </div>
                {result.excerpt && (
                  <p className="cw-excerpt">
                    <span>
                      <HighlightedExcerpt excerpt={result.excerpt} passage={result.passage} />
                    </span>
                  </p>
                )}
                {status ? (
                  <div
                    className={`cw-why ${status.kind === "ok" ? "is-ok" : "is-error"}`}
                    role="status"
                    title={status.text}
                  >
                    {status.text}
                  </div>
                ) : (
                  <div className="cw-why" title={`きっかけ：「${result.utterance}」`}>
                    きっかけ：「{result.utterance}」
                  </div>
                )}
                <div className="cw-actions">
                  <button type="button" className="button" onClick={() => void copy(result)}>
                    {actions.copy}
                  </button>
                  <button
                    type="button"
                    className="button"
                    onClick={() => void open(result)}
                    disabled={working}
                  >
                    {actions.open}
                  </button>
                  <button
                    type="button"
                    className="button button-ghost"
                    onClick={() => void openDetail(result)}
                    disabled={working}
                  >
                    詳細
                  </button>
                </div>
              </article>
            );
          })}
        </div>
      </div>
    </div>
  );
}
