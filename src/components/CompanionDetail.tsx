import { useEffect, useRef, useState } from "react";
import { errorMessage, useBackend } from "../lib/backend";
import { COMPANION_ACTIONS, companionCopyText, companionSourceLabel } from "../lib/companion";
import type { CompanionResult } from "../lib/types";

interface Props {
  noteId: string;
  result: CompanionResult;
  onClose(): void;
  onOpenNote(id: string): void;
  onAppend(segmentId: number): Promise<void>;
  appending: boolean;
}

export function CompanionDetail({ noteId, result, onClose, onOpenNote, onAppend, appending }: Props) {
  const backend = useBackend();
  const [copyStatus, setCopyStatus] = useState("");
  const [feedback, setFeedback] = useState("");
  const [working, setWorking] = useState(false);
  const copyTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const mounted = useRef(true);
  const actions = COMPANION_ACTIONS[result.source];

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      clearTimeout(copyTimer.current);
    };
  }, []);

  const copy = async () => {
    let message = "コピーしました";
    try {
      await backend.copyText(companionCopyText(result));
    } catch {
      message = "コピーできませんでした";
    }
    if (!mounted.current) return;
    clearTimeout(copyTimer.current);
    setCopyStatus(message);
    copyTimer.current = setTimeout(() => setCopyStatus(""), 3_000);
  };

  const act = async (action: () => Promise<void>) => {
    setWorking(true);
    setFeedback("");
    try {
      await action();
    } catch (err) {
      setFeedback(errorMessage(err));
    } finally {
      setWorking(false);
    }
  };

  const open = () => act(async () => {
    if (result.source === "folder") {
      await backend.openCompanionFile(noteId, result.segmentId);
    } else if (result.source === "browser") {
      await backend.openCompanionPage(noteId, result.segmentId);
    } else {
      const id = await backend.openCompanionNote(noteId, result.segmentId);
      if (mounted.current) onOpenNote(id);
    }
  });

  const append = () => act(async () => {
    await onAppend(result.segmentId);
    setFeedback("メモに追記しました");
  });

  return (
    <article className="note-view companion-detail" aria-label="相棒が見つけた情報">
      <div className="companion-actions">
        <button type="button" className="button" onClick={onClose} autoFocus>ノートに戻る</button>
        <span className="companion-detail-label">相棒が見つけた情報</span>
      </div>
      <h1>{result.title}</h1>
      <p className="companion-detail-label">{companionSourceLabel(result)}</p>
      <p className="companion-text">{result.location}</p>
      <h2>きっかけの発言</h2>
      <p className="companion-text">{result.utterance}</p>
      {result.excerpt && (
        <>
          <h2>該当する箇所</h2>
          {result.part && <p className="companion-detail-label">{result.part}</p>}
          <p className="companion-text"><Excerpt excerpt={result.excerpt} passage={result.passage} /></p>
        </>
      )}
      {result.clues.length > 0 && (
        <>
          <h2>見つけた手がかり</h2>
          <p className="companion-text">{result.clues.join("、")}</p>
        </>
      )}
      <div className="companion-actions">
        <button type="button" className="button" onClick={() => void copy()}>{actions.copy}</button>
        <button type="button" className="button" onClick={() => void open()} disabled={working}>{actions.open}</button>
        <button type="button" className="button" onClick={() => void append()} disabled={working || appending}>メモに追記</button>
      </div>
      {copyStatus && <p role="status">{copyStatus}</p>}
      {feedback && <p role="status">{feedback}</p>}
    </article>
  );
}

function Excerpt({ excerpt, passage }: { excerpt: string; passage: string | null }) {
  const start = passage ? excerpt.indexOf(passage) : -1;
  if (!passage || start === -1) return excerpt;
  return <>{excerpt.slice(0, start)}<mark>{passage}</mark>{excerpt.slice(start + passage.length)}</>;
}
