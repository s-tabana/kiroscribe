import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import type { NoteSummary } from "../lib/types";

function delayList(backend: MemoryBackend) {
  let respond!: (list: NoteSummary[]) => void;
  const pending = new Promise<NoteSummary[]>((resolve) => { respond = resolve; });
  vi.spyOn(backend, "listNotes").mockReturnValueOnce(pending);
  return (list: NoteSummary[]) => act(async () => respond(list));
}

function openApp(backend: MemoryBackend) {
  render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  return within(screen.getByRole("navigation", { name: "ノート一覧" }));
}

it.each([false, true])("[NOTE-020][NOTE-004] 起動時に届いた自動録音のノートを先頭に 1 件だけ表示する（応答に含む %s）", async (included) => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const respond = delayList(backend);
  const list = openApp(backend);
  act(() => { backend.simulateMeetingNote("自動録音の会議"); });
  expect(list.getByText("自動録音の会議")).toBeInTheDocument();
  await respond(included ? await backend.listNotes() : old);
  expect(list.getAllByText("自動録音の会議")).toHaveLength(1);
  expect(list.getAllByRole("button")[0]).toHaveTextContent("自動録音の会議");
  expect(list.getByText(old[0].title)).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("自動録音の会議");
});

it.each(["ノートを開く", "相棒の詳細"])("[NOTE-020] %sで選んだノートと再取得中に届いた新規ノートを保つ", async (source) => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const initial = delayList(backend);
  const list = openApp(backend);
  const reload = delayList(backend);
  await act(async () => {
    const noteId = old[1].id;
    if (source === "ノートを開く") backend.requestOpenNote({ noteId, enhance: false });
    else backend.requestOpenCompanionDetail({ noteId, segmentId: 1 });
  });
  act(() => { backend.simulateMeetingNote("次の会議"); });
  await reload(old);
  expect(list.getAllByText("次の会議")).toHaveLength(1);
  await initial(old);
  expect(list.getAllByText("次の会議")).toHaveLength(1);
  expect(screen.getByLabelText("タイトル")).toHaveValue(old[1].title);
});

it.each(["変更", "削除"])("[NOTE-009][NOTE-014] 再取得中にノートを%sしても、古い一覧に戻らない", async (action) => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const old = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(old[0].title);
  const reload = delayList(backend);
  act(() => backend.requestOpenNote({ noteId: old[0].id, enhance: false }));
  if (action === "変更") {
    fireEvent.change(screen.getByLabelText("タイトル"), { target: { value: "変更後の題" } });
    await act(async () => { fireEvent.blur(screen.getByLabelText("自分のメモ")); });
    expect(list.getByText("変更後の題")).toBeInTheDocument();
  } else {
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "ノートを削除" })); });
    expect(list.queryByText(old[0].title)).toBeNull();
  }
  await reload(old);
  expect(list.queryByText(old[0].title)).toBeNull();
  if (action === "変更") expect(list.getByText("変更後の題")).toBeInTheDocument();
  else expect(screen.getByLabelText("タイトル")).toHaveValue(old[1].title);
});

it("[NOTE-020] 起動時の応答が再取得より遅れても、新しい一覧と選択を保つ", async () => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const initial = delayList(backend);
  const list = openApp(backend);
  await backend.updateNote(old[1].id, { title: "更新した会議" });
  await act(async () => backend.requestOpenNote({ noteId: old[1].id, enhance: false }));
  expect(list.getByText("更新した会議")).toBeInTheDocument();
  await initial(old);
  expect(screen.getByLabelText("タイトル")).toHaveValue("更新した会議");
  expect(list.getByText("更新した会議")).toBeInTheDocument();
});

it("[NOTE-014] 削除の完了を待つ間に届いた自動録音のノートと選択を保つ", async () => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const old = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(old[0].title);
  let finish!: () => void;
  const remove = backend.deleteNote;
  vi.spyOn(backend, "deleteNote").mockImplementation(async (id) => {
    await new Promise<void>((resolve) => { finish = resolve; });
    await remove(id);
  });
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: "ノートを削除" })); });
  await act(async () => {
    const note = backend.simulateMeetingNote("削除中に始まった会議");
    backend.requestOpenNote({ noteId: note.id, enhance: false });
  });
  await act(async () => finish());
  expect(list.queryByText(old[0].title)).toBeNull();
  expect(list.getByText("削除中に始まった会議")).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("削除中に始まった会議");
});

it.each([
  { index: 1, created: false, expected: 2 },
  { index: 2, created: false, expected: 1 },
  { index: 1, created: true, expected: 0 },
])("[NOTE-014] 削除の応答より先に一覧から消えても元の位置から選ぶ（位置 $index、追加 $created）", async ({ index, created, expected }) => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const old = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(old[0].title);
  const reload = delayList(backend);
  await act(async () => backend.requestOpenNote({ noteId: old[index].id, enhance: false }));
  let finish!: () => void;
  const remove = backend.deleteNote;
  vi.spyOn(backend, "deleteNote").mockImplementation(async (id) => {
    await remove(id);
    await new Promise<void>((resolve) => { finish = resolve; });
  });
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  await reload(await backend.listNotes());
  expect(list.getAllByRole("button")).toHaveLength(2);
  if (created) act(() => { backend.simulateMeetingNote("次の自動録音"); });
  await act(async () => finish());
  expect(screen.getByLabelText("タイトル")).toHaveValue(old[expected].title);
});

it.each(["空の一覧", "最後の削除後", "別のノートを表示中"])(
  "[NOTE-020] 自動録音が始まったときの選択（%s）", async (mode) => {
    const backend = createMemoryBackend({ confirm: () => true });
    await backend.setApiKey("openai", "sk-test");
    if (mode !== "空の一覧") backend.simulateMeetingNote("既存の会議");
    const list = openApp(backend);
    if (mode !== "空の一覧") await screen.findByDisplayValue("既存の会議");
    if (mode === "最後の削除後") {
      await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
    }
    const keep = mode === "別のノートを表示中";
    if (!keep) await screen.findByText("最初の会議ノートを作りましょう");
    await act(async () => {
      const note = backend.simulateMeetingNote("次の会議");
      await backend.startRecording(note.id);
    });
    expect(list.getAllByText("次の会議")).toHaveLength(1);
    expect(screen.getByLabelText("タイトル")).toHaveValue(keep ? "既存の会議" : "次の会議");
    if (!keep) expect(screen.getByRole("timer")).toHaveTextContent("録音中");
  },
);

it("[NOTE-020] 作成の通知を登録する前のノートも登録後に一度だけ表示する", async () => {
  const backend = createMemoryBackend();
  let register!: () => void;
  const subscribe = backend.onNoteCreated;
  vi.spyOn(backend, "onNoteCreated").mockImplementation((cb, ready) => {
    let off: (() => void) | undefined;
    register = () => {
      off = subscribe(cb);
      ready?.();
    };
    return () => off?.();
  });
  const list = openApp(backend);
  await screen.findByText("最初の会議ノートを作りましょう");
  backend.simulateMeetingNote("登録前の会議");
  await act(async () => register());
  expect(list.getAllByText("登録前の会議")).toHaveLength(1);
  expect(screen.getByLabelText("タイトル")).toHaveValue("登録前の会議");
});

it.each([false, true])("[NOTE-014][IPC-005] 録音開始の失敗で消したノートを除く（一覧の応答が後 %s）", async (late) => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(old[0].title);
  const reload = delayList(backend);
  await act(async () => backend.requestOpenNote({ noteId: old[1].id, enhance: false }));
  if (!late) await reload(old);
  await act(async () => backend.simulateMeetingNoteDeletion(old[1].id));
  if (late) await reload(old);
  expect(list.queryByText(old[1].title)).toBeNull();
  expect(screen.getByLabelText("タイトル")).toHaveValue(old[2].title);
});

it.each([0, 1])("[NOTE-004] 自動作成の通知が手動作成の後に届く（作成時刻の差 %i ミリ秒）", async (gap) => {
  let now = 1_700_000_000_000;
  const backend = createMemoryBackend({ now: () => now });
  let deliver!: () => void;
  const subscribe = backend.onNoteCreated;
  vi.spyOn(backend, "onNoteCreated").mockImplementation((cb, ready) =>
    subscribe((note) => { deliver = () => cb(note); }, ready));
  const list = openApp(backend);
  await screen.findByText("最初の会議ノートを作りましょう");
  backend.simulateMeetingNote("自動作成");
  now += gap;
  await act(async () => { fireEvent.keyDown(window, { key: "n", ctrlKey: true }); });
  act(() => deliver());
  const rows = list.getAllByRole("button");
  expect(rows).toHaveLength(2);
  expect(rows[gap]).toHaveTextContent("自動作成");
  expect(rows[1 - gap]).toHaveTextContent("無題のノート");
  expect(screen.getByLabelText("タイトル")).toHaveValue("");
});

it("[NOTE-009][NOTE-007] 議事録より遅い保存の応答を一覧の再取得前後とも反映しない", async () => {
  const backend = createMemoryBackend({ seed: true });
  const [note] = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(note.title);
  const reload = delayList(backend);
  act(() => backend.requestOpenNote({ noteId: note.id, enhance: false }));
  const saved = await backend.getNote(note.id);
  let finish!: () => void;
  vi.spyOn(backend, "updateNote").mockImplementation(async () => {
    await new Promise<void>((resolve) => { finish = resolve; });
    return { ...saved, title: "変更した題", updatedAt: note.updatedAt + 1 };
  });
  let minutes!: () => void;
  vi.spyOn(backend, "enhanceNote").mockImplementation(async () => {
    await new Promise<void>((resolve) => { minutes = resolve; });
    return { ...saved, title: "変更した題", enhancedNotes: "決定した内容", updatedAt: note.updatedAt + 2 };
  });
  await act(async () => screen.getByRole("button", { name: "議事録を作成" }).click());
  vi.useFakeTimers();
  try {
    fireEvent.change(screen.getByLabelText("タイトル"), { target: { value: "変更した題" } });
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
  } finally {
    vi.useRealTimers();
  }
  await act(async () => minutes());
  expect(list.getByText("決定した内容")).toBeInTheDocument();
  await act(async () => finish());
  expect(list.getByText("決定した内容")).toBeInTheDocument();
  await reload([{ ...note, title: "変更した題", preview: "決定した内容", hasEnhanced: true, updatedAt: note.updatedAt + 2 }]);
  expect(list.getByText("決定した内容")).toBeInTheDocument();
});

it("[NOTE-020] 相棒の詳細で読み直した一覧を先の応答の後にも反映する", async () => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const first = delayList(backend);
  const list = openApp(backend);
  const second = delayList(backend);
  await backend.updateNote(old[1].id, { title: "詳細を開いた会議" });
  await act(async () => backend.requestOpenCompanionDetail({ noteId: old[1].id, segmentId: 1 }));
  await first(old);
  expect(list.getByText(old[1].title)).toBeInTheDocument();
  expect(backend.listNotes).toHaveBeenCalledTimes(2);
  await second(await backend.listNotes());
  expect(list.getByText("詳細を開いた会議")).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("詳細を開いた会議");
});

it("[NOTE-020][NOTE-009] 重なった両方の取得に作成と題の変更を順に反映する", async () => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const first = delayList(backend);
  const list = openApp(backend);
  const second = delayList(backend);
  act(() => backend.requestOpenNote({ noteId: old[0].id, enhance: false }));
  await act(async () => { fireEvent.keyDown(window, { key: "n", ctrlKey: true }); });
  fireEvent.change(screen.getByLabelText("タイトル"), { target: { value: "保存した新規ノート" } });
  await act(async () => { fireEvent.blur(screen.getByLabelText("自分のメモ")); });
  for (const respond of [first, second]) {
    await respond(old);
    expect(list.getAllByText("保存した新規ノート")).toHaveLength(1);
  }
});

it("[NOTE-020] 新しい一覧を表示した後に届いた古い失敗は知らせない", async () => {
  const backend = createMemoryBackend({ seed: true });
  const [note] = await backend.listNotes();
  let fail!: (reason: string) => void;
  vi.spyOn(backend, "listNotes").mockReturnValueOnce(new Promise((_, reject) => { fail = reject; }));
  const list = openApp(backend);
  await act(async () => backend.requestOpenNote({ noteId: note.id, enhance: false }));
  expect(list.getByText(note.title)).toBeInTheDocument();
  await act(async () => fail("一覧の取得に失敗しました"));
  expect(screen.queryByRole("alert")).toBeNull();
});

it("[NOTE-020] 削除の通知の登録前に消えたノートは登録後に一覧と選択から外す", async () => {
  const backend = createMemoryBackend({ seed: true });
  const [first, second] = await backend.listNotes();
  let ready: () => void = () => {};
  backend.onNoteDeleted = (_, onReady) => {
    ready = onReady!;
    return () => {};
  };
  const list = openApp(backend);
  await screen.findByDisplayValue(first.title);
  await backend.deleteNote(first.id);
  await act(async () => ready());
  expect(list.queryByText(first.title)).toBeNull();
  expect(screen.getByLabelText("タイトル")).toHaveValue(second.title);
});

it("[NOTE-014] 一覧に先に出たノートを削除したら、作成の応答で復元しない", async () => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const [first] = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(first.title);
  let finish!: () => void;
  const create = backend.createNote;
  vi.spyOn(backend, "createNote").mockImplementation(async () => {
    const note = await create();
    await new Promise<void>((resolve) => { finish = resolve; });
    return note;
  });
  await act(async () => { fireEvent.keyDown(window, { key: "n", ctrlKey: true }); });
  await act(async () => backend.requestOpenNote({ noteId: first.id, enhance: false }));
  await act(async () => list.getAllByRole("button")[0].click());
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(list.getAllByRole("button")).toHaveLength(3);
  await act(async () => finish());
  expect(list.getAllByRole("button")).toHaveLength(3);
  expect(screen.getByLabelText("タイトル")).toHaveValue(first.title);
});

it("[NOTE-014] 削除済みのノートを開く通知が遅れても、読み直した一覧から選ぶ", async () => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const [first, second] = await backend.listNotes();
  openApp(backend);
  await screen.findByDisplayValue(first.title);
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  await act(async () => backend.requestOpenNote({ noteId: first.id, enhance: false }));
  expect(screen.getByLabelText("タイトル")).toHaveValue(second.title);
});
