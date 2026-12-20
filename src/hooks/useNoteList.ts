import { useCallback, useEffect, useRef, useState } from "react";
import type { Backend } from "../lib/backend";
import { toSummary } from "../lib/notes";
import type { Note, NoteSummary } from "../lib/types";

type Change = (notes: NoteSummary[], onTie: () => void) => NoteSummary[];
type Deletion = { id: string; original?: NoteSummary[] };

interface ListState {
  notes: NoteSummary[];
  selectedId: string | null;
  beforeRemoval?: NoteSummary[];
}

function neighbor(previous: NoteSummary[], id: string, notes: NoteSummary[]) {
  const index = previous.findIndex((item) => item.id === id);
  if (index >= 0) {
    const remaining = new Set(notes.map((item) => item.id));
    for (let distance = 1; distance < previous.length; distance++) {
      const below = previous[index + distance];
      if (below && remaining.has(below.id)) return below.id;
      const above = previous[index - distance];
      if (above && remaining.has(above.id)) return above.id;
    }
  }
  return notes[0]?.id ?? null;
}

/** 一覧を取得している間も作成・保存・削除を反映し、応答には同じ変更を順番に適用する。 */
export function useNoteList(backend: Backend, onError: (error: unknown) => void) {
  const [state, setState] = useState<ListState>({ notes: [], selectedId: null });
  const [loading, setLoading] = useState(true);
  const pending = useRef(new Set<Change[]>());
  const latestRequest = useRef(0);
  const pendingCreates = useRef(new Set<Set<string>>());
  const deleting = useRef(new Set<string>());

  // 確認ダイアログを開いた後の変更も、次の描画を待たずに参照する。
  const latestState = useRef(state);
  const publish = useCallback((next: ListState) => {
    latestState.current = next;
    setState(next);
  }, []);

  const reconcile = useCallback((notes: NoteSummary[], deletion?: Deletion) => {
    const { selectedId, notes: previous, beforeRemoval } = latestState.current;
    if (!selectedId || notes.some((item) => item.id === selectedId)) {
      publish({ notes, selectedId: selectedId ?? notes[0]?.id ?? null });
      return;
    }
    const deleted = deletion?.id === selectedId;
    // 削除の確認時に一覧から消えていた場合は、選択中のノートを含む並びを使う。
    const order = [deleted ? deletion.original : undefined, beforeRemoval].find(
      (list) => list?.some((item) => item.id === selectedId),
    ) ?? previous;
    // 選択後に始めた取得や削除の結果を待つ間は、消える前の並びを残す。
    if (!deleted && (pending.current.size || deleting.current.has(selectedId))) {
      publish({ notes, selectedId, beforeRemoval: order });
      return;
    }
    publish({ notes, selectedId: neighbor(order, selectedId, notes) });
  }, [publish]);

  const reload = useCallback(async function reload(retry = true) {
    const changes: Change[] = [];
    const requests = pending.current;
    const requestId = ++latestRequest.current;
    requests.add(changes);
    try {
      const list = await backend.listNotes();
      if (!requests.has(changes)) return;
      // 今回より先に開始した取得の応答は、これ以降は使わない。
      for (const request of requests) {
        requests.delete(request);
        if (request === changes) break;
      }
      let tied = false;
      const notes = changes.reduce((items, apply) => apply(items, () => { tied = true; }), list);
      reconcile(notes);
      // 取得中の作成と、届いた一覧の行が同時刻の場合も本体の順を使う。
      if (tied && !requests.size) void reload();
    } catch (error) {
      if (!requests.delete(changes)) return;
      // 登録前の変更や同時刻の作成順を取り逃さないよう、最新の取得だけ一度再試行する。
      if (retry && requestId === latestRequest.current) void reload(false);
      reconcile(latestState.current.notes);
      if (!requests.size) onError(error);
    }
    if (!requests.size) setLoading(false);
  }, [backend, onError, reconcile]);

  const change = useCallback((apply: Change, deletion?: Deletion) => {
    for (const changes of pending.current) changes.push(apply);
    let tied = false;
    const notes = apply(latestState.current.notes, () => { tied = true; });
    if (deletion) reconcile(notes, deletion);
    else publish({ ...latestState.current, notes });
    if (tied) void reload();
  }, [publish, reconcile, reload]);

  const select = useCallback((selectedId: string, refresh = false) => {
    const { notes } = latestState.current;
    if (selectedId !== latestState.current.selectedId) publish({ notes, selectedId });
    // 作成通知より先に開いたノートは、選択前に取得した一覧に含まれないことがある。
    if (refresh || !notes.some((item) => item.id === selectedId)) void reload();
  }, [publish, reload]);

  const add = useCallback((note: Note) => {
    const summary = toSummary(note);
    change((list, onTie) => {
      if (list.some((item) => item.id === summary.id)) return list;
      const index = list.findIndex((item) => item.createdAt <= summary.createdAt);
      if (index < 0) return [...list, summary];
      if (list[index].createdAt === summary.createdAt) onTie();
      return [...list.slice(0, index), summary, ...list.slice(index)];
    });
    if (!latestState.current.selectedId) select(note.id);
  }, [change, select]);

  const update = useCallback((note: Note) => {
    const summary = toSummary(note);
    change((list) => list.map((item) =>
      item.id === summary.id && item.updatedAt < summary.updatedAt ? summary : item,
    ));
  }, [change]);

  const remove = useCallback((id: string, original?: NoteSummary[]) => {
    for (const deleted of pendingCreates.current) deleted.add(id);
    change((list) => list.filter((item) => item.id !== id), { id, original });
  }, [change]);

  const deleteNote = async (id: string) => {
    const original = latestState.current.notes;
    deleting.current.add(id);
    try {
      await backend.deleteNote(id);
    } catch (error) {
      deleting.current.delete(id);
      void reload();
      throw error;
    }
    deleting.current.delete(id);
    remove(id, original);
  };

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

  return { notes: state.notes, selectedId: state.selectedId, loading, reload, create, update, deleteNote, select };
}
