import { useEffect, useMemo, useState } from "react";
import type { Backend } from "../lib/backend";
import type { CompanionBadge, CompanionLive, CompanionResult } from "../lib/types";

/** ノートに保存した結果と、現在の録音で届いたバッジを発言ごとに合わせる。 */
export function useCompanion(backend: Backend, noteId: string) {
  const [results, setResults] = useState<CompanionResult[]>([]);
  const [live, setLive] = useState<CompanionLive | null>(null);

  useEffect(() => {
    let active = true;
    const apply = (next: CompanionLive) => {
      if (!active) return;
      setLive((previous) => previous && previous.revision >= next.revision ? previous : next);
      if (next.noteId !== noteId) return;
      const found = next.badges.flatMap((badge) => badge.state === "found" ? [badge.result] : []);
      if (found.length > 0) {
        setResults((previous) => mergeResults(previous, found));
      }
    };
    const unsubscribe = backend.onCompanionUpdated(apply, () => {
      void backend.getCompanionState(noteId).then((loaded) => {
        if (!active) return;
        setResults((previous) => mergeResults(previous, loaded.results));
        if (loaded.live) apply(loaded.live);
      }).catch(() => undefined);
    });
    return () => {
      active = false;
      unsubscribe();
    };
  }, [backend, noteId]);

  const badges = useMemo(() => {
    const items = new Map<number, CompanionBadge>();
    if (live?.noteId === noteId) {
      for (const badge of live.badges) items.set(badge.segmentId, badge);
    }
    for (const result of results) items.set(result.segmentId, { segmentId: result.segmentId, state: "found", result });
    return items;
  }, [results, live, noteId]);

  return { badges, live };
}

function mergeResults(previous: CompanionResult[], added: CompanionResult[]): CompanionResult[] {
  const ids = new Set(previous.map((result) => result.segmentId));
  const newResults = added.filter((result) => !ids.has(result.segmentId));
  return newResults.length > 0 ? [...previous, ...newResults] : previous;
}
