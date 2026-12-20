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
  const pendingCreates = useRef(new Set<Set<string>>());
  const deleting = useRef(new Set<string>());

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
      // 削除中の選択は、削除の応答時にその時点の一覧から決める。
      const awaitingDeletion = new Set(deleting.current);
      const latest = requests.size === 0;
      const notes = changes.reduce((current, apply) => apply(current), list);
      setState(({ notes: previous, selectedId }) => {
        // 登録前の削除や、削除後に届いた「開く」の対象が一覧になければ選び直す。
        if (latest && selectedId && !awaitingDeletion.has(selectedId) && !notes.some((item) => item.id === selectedId)) {
          const index = previous.findIndex((item) => item.id === selectedId);
          selectedId = neighbor(notes, index);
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
    for (const deleted of pendingCreates.current) deleted.add(id);
    change((list) => list.filter((item) => item.id !== id), { id, index });
  }, [change]);

  const deleteNote = async (id: string) => {
    const index = state.notes.findIndex((note) => note.id === id);
    if (index >= 0) deleting.current.add(id);
    try {
      await backend.deleteNote(id);
      remove(id, index);
    } finally {
      deleting.current.delete(id);
    }
  };

  const select = useCallback((selectedId: string) => {
    setState((current) => ({ ...current, selectedId }));
  }, []);

  const create = useCallback(async () => {
    // 作成の応答より先に一覧から削除したノートを、応答で復元しない。
    const deleted = new Set<string>();
    const requests = pendingCreates.current;
    requests.add(deleted);
    try {
      const note = await backend.createNote();
      if (!requests.has(deleted) || deleted.has(note.id)) return null;
      add(note);
      select(note.id);
      return note.id;
    } finally {
      requests.delete(deleted);
    }
  }, [backend, add, select]);

  useEffect(() => {
    const creates = pendingCreates.current;
    const requests = pending.current;
    let active = true;
    let registered = 0;
    const ready = () => {
      if (active && ++registered === 2) void reload();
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
      creates.clear();
    };
  }, [backend, add, remove, reload]);

  return { ...state, loading, reload, create, update, deleteNote, select };
}
