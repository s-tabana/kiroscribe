import { useCallback, useEffect, useRef, useState } from "react";
import type { Backend } from "../lib/backend";
import { toSummary } from "../lib/notes";
import type { Note, NoteSummary } from "../lib/types";

type Change = (notes: NoteSummary[]) => NoteSummary[];

interface ListState {
  notes: NoteSummary[];
  selectedId: string | null;
}

/** 一覧を取得している間も作成・保存・削除を反映し、応答には同じ変更を順番に適用する。 */
export function useNoteList(backend: Backend, onError: (error: unknown) => void) {
  const [state, setState] = useState<ListState>({ notes: [], selectedId: null });
  const [loading, setLoading] = useState(true);
  const pending = useRef(new Set<Change[]>());

  const reload = useCallback(async () => {
    const changes: Change[] = [];
    const requests = pending.current;
    requests.add(changes);
    try {
      const list = await backend.listNotes();
      if (!requests.has(changes)) return;
      // 今回より先に開始した取得の応答は、これ以降は使わない。
      for (const request of requests) {
        requests.delete(request);
        if (request === changes) break;
      }
      const notes = changes.reduce((current, apply) => apply(current), list);
      setState(({ selectedId }) => ({ notes, selectedId: selectedId ?? notes[0]?.id ?? null }));
      setLoading(false);
    } catch (error) {
      if (!requests.delete(changes)) return;
      onError(error);
      setLoading(false);
    }
  }, [backend, onError]);

  const change = useCallback((apply: Change, deletedId?: string) => {
    for (const changes of pending.current) changes.push(apply);
    setState(({ notes, selectedId }) => {
      const next = apply(notes);
      if (selectedId === deletedId) {
        const index = notes.findIndex((note) => note.id === deletedId);
        selectedId = next[Math.min(index, next.length - 1)]?.id ?? null;
      }
      return { notes: next, selectedId };
    });
  }, []);

  const add = useCallback((note: Note) => {
    const summary = toSummary(note);
    change((list) => list.some((item) => item.id === summary.id) ? list : [summary, ...list]);
  }, [change]);

  const update = useCallback((note: Note) => {
    const summary = toSummary(note);
    change((list) => list.map((item) => item.id === summary.id ? summary : item));
  }, [change]);

  const remove = useCallback((id: string) => {
    change((list) => list.filter((item) => item.id !== id), id);
  }, [change]);

  const select = useCallback((selectedId: string) => {
    setState((current) => ({ ...current, selectedId }));
  }, []);

  useEffect(() => {
    const requests = pending.current;
    const off = backend.onNoteCreated(add);
    void reload();
    return () => {
      off();
      requests.clear();
    };
  }, [backend, add, reload]);

  return { ...state, loading, reload, add, update, remove, select };
}
