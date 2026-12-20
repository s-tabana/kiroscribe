import { useCallback, useEffect, useRef, useState } from "react";
import type { Backend } from "../lib/backend";
import { toSummary } from "../lib/notes";
import type { Note, NoteSummary } from "../lib/types";

type Change = (notes: NoteSummary[]) => NoteSummary[];

function neighbor(notes: NoteSummary[], index: number) {
  return notes[Math.min(Math.max(0, index), notes.length - 1)]?.id ?? null;
}

interface ListState {
  notes: NoteSummary[];
  selectedId: string | null;
}

/** 一覧を取得している間も作成・保存・削除を反映し、応答には同じ変更を順番に適用する。 */
export function useNoteList(backend: Backend, onError: (error: unknown) => void) {
  const [state, setState] = useState<ListState>({ notes: [], selectedId: null });
  const [loading, setLoading] = useState(true);
  const pending = useRef(new Set<Change[]>());

  const reload = useCallback(async (afterRegistration = false) => {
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
      setState(({ notes: previous, selectedId }) => {
        // 登録前の削除には通知が届かないので、読み直した一覧で選び直す。
        if (afterRegistration && selectedId && !notes.some((item) => item.id === selectedId)) {
          const index = previous.findIndex((item) => item.id === selectedId);
          if (index >= 0) selectedId = neighbor(notes, index);
        }
        return { notes, selectedId: selectedId ?? notes[0]?.id ?? null };
      });
      setLoading(false);
    } catch (error) {
      if (!requests.delete(changes)) return;
      onError(error);
      setLoading(false);
    }
  }, [backend, onError]);

  const change = useCallback((apply: Change, deleted?: { id: string; index: number }) => {
    for (const changes of pending.current) changes.push(apply);
    setState(({ notes, selectedId }) => {
      const next = apply(notes);
      if (deleted && selectedId === deleted.id) {
        const index = notes.findIndex((note) => note.id === deleted.id);
        selectedId = neighbor(next, index < 0 ? deleted.index : index);
      }
      return { notes: next, selectedId };
    });
  }, []);

  const add = useCallback((note: Note) => {
    const summary = toSummary(note);
    change((list) => {
      if (list.some((item) => item.id === summary.id)) return list;
      const index = list.findIndex((item) => item.createdAt <= summary.createdAt);
      if (index < 0) return [...list, summary];
      return [...list.slice(0, index), summary, ...list.slice(index)];
    });
    setState((current) => current.selectedId ? current : { ...current, selectedId: note.id });
  }, [change]);

  const update = useCallback((note: Note) => {
    const summary = toSummary(note);
    change((list) => list.map((item) =>
      item.id === summary.id && item.updatedAt < summary.updatedAt ? summary : item,
    ));
  }, [change]);

  const remove = useCallback((id: string, index = 0) => {
    change((list) => list.filter((item) => item.id !== id), { id, index });
  }, [change]);

  const select = useCallback((selectedId: string) => {
    setState((current) => ({ ...current, selectedId }));
  }, []);

  useEffect(() => {
    const requests = pending.current;
    let active = true;
    let registered = 0;
    const ready = () => {
      if (active && ++registered === 2) void reload(true);
    };
    const offCreated = backend.onNoteCreated(add, ready);
    const offDeleted = backend.onNoteDeleted(remove, ready);
    // 両方とも同期的に登録できた場合は、登録後の取得だけでよい。
    if (registered < 2) void reload();
    return () => {
      active = false;
      offCreated();
      offDeleted();
      requests.clear();
    };
  }, [backend, add, remove, reload]);

  return { ...state, loading, reload, add, update, remove, select };
}
