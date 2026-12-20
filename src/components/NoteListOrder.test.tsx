import { act, fireEvent, render, renderHook, screen, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { App } from "../App";
import { useNoteList } from "../hooks/useNoteList";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import type { NoteSummary } from "../lib/types";

function delayList(backend: MemoryBackend, startup = false) {
  let respond!: (list: NoteSummary[]) => void;
  const pending = new Promise<NoteSummary[]>((resolve) => { respond = resolve; });
  const get = vi.spyOn(backend, "listNotes").mockReturnValueOnce(pending);
  if (startup) get.mockReturnValueOnce(pending);
  return (list: NoteSummary[]) => act(async () => respond(list));
}

function delayListFailure(backend: MemoryBackend) {
  let fail!: (reason: string) => void;
  vi.spyOn(backend, "listNotes").mockReturnValueOnce(new Promise((_, reject) => { fail = reject; }));
  return (reason: string) => act(async () => fail(reason));
}

function openApp(backend: MemoryBackend) {
  render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  return within(screen.getByRole("navigation", { name: "ノート一覧" }));
}

it.each([false, true])("[NOTE-020][NOTE-004] 起動時に届いた自動録音のノートを先頭に 1 件だけ表示する（応答に含む %s）", async (included) => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const respond = delayList(backend, true);
  const list = openApp(backend);
  await act(async () => {});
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
  const initial = delayList(backend, true);
  const list = openApp(backend);
  await act(async () => {});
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
    expect(screen.getByLabelText("タイトル")).toHaveValue(old[1].title);
  }
  await reload(old);
  expect(list.queryByText(old[0].title)).toBeNull();
  if (action === "変更") expect(list.getByText("変更後の題")).toBeInTheDocument();
  else expect(screen.getByLabelText("タイトル")).toHaveValue(old[1].title);
});

it("[NOTE-020] 起動時の応答が再取得より遅れても、新しい一覧と選択を保つ", async () => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const initial = delayList(backend, true);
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
  { index: 1, created: true, expected: 2 },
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
  await act(async () => deliver());
  const rows = list.getAllByRole("button");
  expect(rows).toHaveLength(2);
  expect(rows[1]).toHaveTextContent("自動作成");
  expect(rows[0]).toHaveTextContent("無題のノート");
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
  let register!: () => void;
  backend.onNoteDeleted = (_, ready) => {
    register = ready!;
    return () => {};
  };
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
  await act(async () => register());
  expect(list.getByText("詳細を開いた会議")).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("詳細を開いた会議");
});

it("[NOTE-020][NOTE-009] 重なった両方の取得に作成と題の変更を順に反映する", async () => {
  const backend = createMemoryBackend({ seed: true });
  const old = await backend.listNotes();
  const first = delayList(backend, true);
  const list = openApp(backend);
  await act(async () => {});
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

it("[NOTE-020] 起動時の取得と非同期の登録後の取得を両方行う", async () => {
  const backend = createMemoryBackend({ seed: true });
  const get = vi.spyOn(backend, "listNotes");
  const list = openApp(backend);
  expect(get).toHaveBeenCalledOnce();
  await act(async () => {});
  expect(get).toHaveBeenCalledTimes(2);
  expect(list.getAllByRole("button")).toHaveLength(3);
});

it.each(["削除失敗", "取得失敗", "登録完了"])("[NOTE-014] 中央のノートが一覧から消えたら次を開く（%s）", async (mode) => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const [first, middle, last] = await backend.listNotes();
  let register!: () => void;
  backend.onNoteDeleted = (_, ready) => {
    register = ready!;
    return () => {};
  };
  const list = openApp(backend);
  await screen.findByDisplayValue(first.title);
  await act(async () => list.getByText(middle.title).click());
  await backend.deleteNote(middle.id);
  let fail!: () => void;
  const pending = new Promise<never>((_, reject) => { fail = () => reject("処理に失敗しました"); });
  if (mode === "削除失敗") {
    backend.deleteNote = () => pending;
    await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  }
  if (mode === "取得失敗") {
    const respond = delayList(backend);
    act(register);
    vi.spyOn(backend, "listNotes").mockReturnValueOnce(pending).mockRejectedValueOnce("処理に失敗しました");
    act(() => backend.requestOpenNote({ noteId: middle.id, enhance: false }));
    await respond([first, last]);
  } else {
    await act(async () => register());
  }
  expect(list.queryByText(middle.title)).toBeNull();
  if (mode !== "登録完了") {
    expect(screen.getByLabelText("タイトル")).toHaveValue(middle.title);
    await act(async () => fail());
    expect(screen.getByRole("alert")).toHaveTextContent("処理に失敗しました");
  }
  expect(screen.getByLabelText("タイトル")).toHaveValue(last.title);
});

it("[NOTE-020] 録音バーで開いたノートを作成通知より前の一覧で切り替えない", async () => {
  const backend = createMemoryBackend({ seed: true });
  await backend.setApiKey("openai", "sk-test");
  const old = await backend.listNotes();
  let deliver!: () => void;
  const subscribe = backend.onNoteCreated;
  backend.onNoteCreated = (cb, ready) => subscribe((note) => { deliver = () => cb(note); }, ready);
  const list = openApp(backend);
  await screen.findByDisplayValue(old[0].title);
  const first = delayList(backend);
  act(() => backend.requestOpenNote({ noteId: old[0].id, enhance: false }));
  const note = backend.simulateMeetingNote("始まった会議");
  await act(async () => { await backend.startRecording(note.id); });
  const second = delayList(backend);
  await act(async () => screen.getByRole("button", { name: "そのノートを開く" }).click());
  await first(old);
  expect(screen.getByLabelText("タイトル")).toHaveValue(note.title);
  expect(backend.listNotes).toHaveBeenCalledTimes(2);
  await act(async () => deliver());
  await second(await backend.listNotes());
  expect(list.getAllByText(note.title)).toHaveLength(1);
  expect(screen.getByLabelText("タイトル")).toHaveValue(note.title);
});

it("[NOTE-009] 更新日時が同じ保存の応答では一覧を上書きしない", async () => {
  const backend = createMemoryBackend({ seed: true });
  const [first] = await backend.listNotes();
  const note = await backend.getNote(first.id);
  const list = openApp(backend);
  await screen.findByDisplayValue(first.title);
  vi.spyOn(backend, "updateNote").mockResolvedValue({ ...note, title: "古い題" });
  fireEvent.change(screen.getByLabelText("タイトル"), { target: { value: "編集した題" } });
  await act(async () => { fireEvent.blur(screen.getByLabelText("自分のメモ")); });
  expect(backend.updateNote).toHaveBeenCalledOnce();
  expect(list.getByText(first.title)).toBeInTheDocument();
});

it("[NOTE-020] 一覧を閉じた後に作成が完了してもノートを開かない", async () => {
  const backend = createMemoryBackend();
  const report = vi.fn();
  const { result, unmount } = renderHook(() => useNoteList(backend, report));
  const created = result.current.create();
  unmount();
  expect(await created).toBeNull();
});

it("[NOTE-020] 登録後の取得が一度失敗しても、登録前の作成を反映する", async () => {
  const backend = createMemoryBackend();
  let register!: () => void;
  backend.onNoteCreated = (_, ready) => {
    register = ready!;
    return () => {};
  };
  const list = openApp(backend);
  await screen.findByText("最初の会議ノートを作りましょう");
  backend.simulateMeetingNote("登録中の会議");
  vi.spyOn(backend, "listNotes").mockRejectedValueOnce("一覧を読み込めません");
  await act(async () => register());
  expect(list.getByText("登録中の会議")).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("登録中の会議");
  expect(screen.queryByRole("alert")).toBeNull();
});

it("[NOTE-004] 取得中の作成と応答のノートが同時刻なら本体の順を確認する", async () => {
  const backend = createMemoryBackend({ now: () => 1_700_000_000_000 });
  backend.simulateMeetingNote("先の会議");
  const old = await backend.listNotes();
  const respond = delayList(backend, true);
  const list = openApp(backend);
  await act(async () => {});
  act(() => { backend.simulateMeetingNote("後の会議"); });
  await respond(old);
  expect(backend.listNotes).toHaveBeenCalledTimes(3);
  const rows = list.getAllByRole("button");
  expect(rows[0]).toHaveTextContent("後の会議");
  expect(rows[1]).toHaveTextContent("先の会議");
});

it("[NOTE-014] 削除を確認した時点で直下にあるノートを開く", async () => {
  let now = 1_700_000_000_000;
  const backend = createMemoryBackend({ now: () => now });
  backend.simulateMeetingNote("先の会議");
  now += 1000;
  backend.simulateMeetingNote("削除対象");
  let confirm!: () => void;
  backend.confirm = () => new Promise((resolve) => { confirm = () => resolve(true); });
  openApp(backend);
  await screen.findByDisplayValue("削除対象");
  fireEvent.click(screen.getByRole("button", { name: "ノートを削除" }));
  now -= 500;
  act(() => { backend.simulateMeetingNote("確認時の次の会議"); });
  await act(async () => confirm());
  expect(screen.getByLabelText("タイトル")).toHaveValue("確認時の次の会議");
});

it("[NOTE-014] 直下のノートも消えていれば、削除確認時の直上のノートを開く", async () => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const [first, middle, last] = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(first.title);
  await act(async () => list.getByText(middle.title).click());
  let finish!: () => void;
  const remove = backend.deleteNote;
  vi.spyOn(backend, "deleteNote").mockImplementationOnce(async (id) => {
    await remove(id);
    await new Promise<void>((resolve) => { finish = resolve; });
  });
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  await act(async () => backend.simulateMeetingNoteDeletion(last.id));
  act(() => { backend.simulateMeetingNote("後から届いた会議"); });
  await act(async () => finish());
  expect(screen.getByLabelText("タイトル")).toHaveValue(first.title);
});

it("[NOTE-020] 一覧にあるノートも録音バーから開くと読み直す", async () => {
  const backend = createMemoryBackend({ seed: true });
  await backend.setApiKey("openai", "sk-test");
  const [first, other] = await backend.listNotes();
  await backend.startRecording(other.id);
  const list = openApp(backend);
  await screen.findByDisplayValue(first.title);
  await backend.updateNote(other.id, { title: "自動録音の新しい題" });
  await act(async () => screen.getByRole("button", { name: "そのノートを開く" }).click());
  expect(list.getByText("自動録音の新しい題")).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("自動録音の新しい題");
});

it("[NOTE-020] 一覧にないノートを選んだ後に選択前の応答が届いても選択を保つ", async () => {
  const backend = createMemoryBackend({ seed: true });
  const report = vi.fn();
  const { result } = renderHook(() => useNoteList(backend, report));
  await act(async () => {});
  const old = result.current.notes;
  const respond = delayList(backend);
  void result.current.reload();
  const created = await backend.createNote();
  act(() => result.current.select(created.id));
  await respond(old);
  expect(result.current.selectedId).toBe(created.id);
  expect(result.current.notes[0].id).toBe(created.id);
});

it("[NOTE-014] 登録前に上から 3 件目が消えたら 4 件目を開く", async () => {
  let now = 1_700_000_000_000;
  const backend = createMemoryBackend({ now: () => now++ });
  for (const title of ["次の会議", "削除対象", "上の会議", "先頭の会議"]) {
    backend.simulateMeetingNote(title);
  }
  const old = await backend.listNotes();
  let register!: () => void;
  backend.onNoteDeleted = (_, ready) => {
    register = ready!;
    return () => {};
  };
  const list = openApp(backend);
  await screen.findByDisplayValue("先頭の会議");
  await act(async () => list.getByText("削除対象").click());
  await backend.deleteNote(old[2].id);
  await act(async () => register());
  expect(screen.getByLabelText("タイトル")).toHaveValue("次の会議");
});

it("[NOTE-020] 起動時の取得が先に失敗しても登録後の取得だけで回復する", async () => {
  const backend = createMemoryBackend({ seed: true });
  const notes = await backend.listNotes();
  const fail = delayListFailure(backend);
  const respond = delayList(backend);
  const list = openApp(backend);
  await act(async () => {});
  await fail("起動時の取得失敗");
  expect(backend.listNotes).toHaveBeenCalledTimes(2);
  await respond(notes);
  expect(list.getByText(notes[0].title)).toBeInTheDocument();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("[NOTE-020] 起動時の再試行中は空の案内もエラーも表示しない", async () => {
  const backend = createMemoryBackend({ seed: true });
  const notes = await backend.listNotes();
  backend.onNoteDeleted = () => () => {};
  const fail = delayListFailure(backend);
  const respond = delayList(backend);
  const list = openApp(backend);
  await fail("起動時の取得失敗");
  expect(backend.listNotes).toHaveBeenCalledTimes(2);
  expect(screen.queryByText("最初の会議ノートを作りましょう")).toBeNull();
  expect(screen.queryByRole("alert")).toBeNull();
  await respond(notes);
  expect(list.getByText(notes[0].title)).toBeInTheDocument();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("[NOTE-020] 起動時と登録後の取得が失敗したら再試行の失敗だけを知らせる", async () => {
  const backend = createMemoryBackend();
  const first = delayListFailure(backend);
  const second = delayListFailure(backend);
  const retry = delayListFailure(backend);
  openApp(backend);
  await act(async () => {});
  await first("起動時の取得失敗");
  expect(screen.queryByRole("alert")).toBeNull();
  expect(screen.queryByText("最初の会議ノートを作りましょう")).toBeNull();
  await second("登録後の取得失敗");
  expect(screen.queryByRole("alert")).toBeNull();
  expect(screen.queryByText("最初の会議ノートを作りましょう")).toBeNull();
  await retry("再試行の失敗");
  expect(backend.listNotes).toHaveBeenCalledTimes(3);
  expect(screen.getByRole("alert")).toHaveTextContent("再試行の失敗");
  expect(screen.getByText("最初の会議ノートを作りましょう")).toBeInTheDocument();
});

it("[NOTE-020] 再試行の失敗後も先に始めた取得を待ち、成功したら知らせを出さない", async () => {
  const backend = createMemoryBackend({ seed: true });
  const notes = await backend.listNotes();
  const first = delayList(backend);
  const second = delayListFailure(backend);
  const retry = delayListFailure(backend);
  const list = openApp(backend);
  await act(async () => {});
  await second("登録後の取得失敗");
  await retry("再試行の失敗");
  expect(screen.queryByRole("alert")).toBeNull();
  expect(screen.queryByText("最初の会議ノートを作りましょう")).toBeNull();
  await first(notes);
  expect(list.getByText(notes[0].title)).toBeInTheDocument();
  expect(screen.queryByRole("alert")).toBeNull();
});

function reloadTwice(backend: MemoryBackend, noteId: string) {
  const first = delayList(backend);
  const second = delayList(backend);
  act(() => {
    backend.requestOpenNote({ noteId, enhance: false });
    backend.requestOpenNote({ noteId, enhance: false });
  });
  return [first, second];
}

async function openMissingNote(index: number, deleted = false) {
  let now = 1_700_000_000_000;
  const backend = createMemoryBackend({ now: () => now++, confirm: () => true });
  for (const title of ["末尾の会議", "中央の会議", "先頭の会議"]) backend.simulateMeetingNote(title);
  const notes = await backend.listNotes();
  const target = notes[index];
  const list = openApp(backend);
  await screen.findByDisplayValue(notes[0].title);
  await act(async () => list.getByText(target.title).click());
  if (deleted) await backend.deleteNote(target.id);
  const remaining = notes.filter((note) => note.id !== target.id);
  const [first, second] = reloadTwice(backend, target.id);
  await first(remaining);
  expect(list.queryByText(target.title)).toBeNull();
  expect(screen.getByLabelText("タイトル")).toHaveValue(target.title);
  return { backend, notes, target, remaining, second };
}

const positions = [
  ["中央", 1, 2],
  ["末尾", 2, 1],
] as const;

it.each(positions)("[NOTE-014] 再取得中に一覧から消えた%sのノートを削除するとすぐに隣を開く", async (_, index, next) => {
  const { backend, notes, remaining, second } = await openMissingNote(index);
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(screen.getByLabelText("タイトル")).toHaveValue(notes[next].title);
  expect(await backend.listNotes()).toEqual(remaining);
  expect(screen.queryByRole("alert")).toBeNull();
  await second(remaining);
  expect(screen.getByLabelText("タイトル")).toHaveValue(notes[next].title);
  expect(screen.queryByRole("alert")).toBeNull();
});

it.each(positions)("[NOTE-014] 一覧から消えた%sのノートを開き直して削除すると隣を開く", async (_, index, next) => {
  const { backend, notes, target, remaining, second } = await openMissingNote(index);
  const last = delayList(backend);
  await act(async () => backend.requestOpenNote({ noteId: target.id, enhance: false }));
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(screen.getByLabelText("タイトル")).toHaveValue(notes[next].title);
  await second(remaining);
  await last(remaining);
  expect(screen.getByLabelText("タイトル")).toHaveValue(notes[next].title);
});

it("[NOTE-014] 別のノートを選んだ後は一覧から消える前の並びを使わない", async () => {
  const { backend, notes, target, remaining, second } = await openMissingNote(1);
  const list = within(screen.getByRole("navigation", { name: "ノート一覧" }));
  await act(async () => list.getByText(notes[0].title).click());
  const last = delayList(backend);
  await act(async () => backend.requestOpenNote({ noteId: target.id, enhance: false }));
  expect(screen.getByLabelText("タイトル")).toHaveValue(target.title);
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(screen.getByLabelText("タイトル")).toHaveValue(remaining[0].title);
  await second(remaining);
  await last(remaining);
  expect(screen.getByLabelText("タイトル")).toHaveValue(remaining[0].title);
});

it.each(positions)("[NOTE-014] 本体からも消えた%sのノートは削除失敗後の取得で隣を開く", async (_, index, next) => {
  const { backend, notes, target, remaining, second } = await openMissingNote(index, true);
  const refresh = delayList(backend);
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(screen.getByRole("alert")).toHaveTextContent("ノートが見つかりません");
  expect(screen.getByLabelText("タイトル")).toHaveValue(target.title);
  await second(remaining);
  expect(screen.getByLabelText("タイトル")).toHaveValue(target.title);
  await refresh(remaining);
  expect(screen.getByLabelText("タイトル")).toHaveValue(notes[next].title);
  expect(screen.getByRole("alert")).toHaveTextContent("ノートが見つかりません");
});

it("[NOTE-014] 録音バーから開いた一覧外のノートは削除を拒否されても開いたままにする", async () => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  await backend.setApiKey("openai", "sk-test");
  const old = await backend.listNotes();
  const list = openApp(backend);
  await screen.findByDisplayValue(old[0].title);
  const first = delayList(backend);
  act(() => backend.requestOpenNote({ noteId: old[0].id, enhance: false }));
  const note = await backend.createNote();
  await backend.updateNote(note.id, { title: "録音中の会議" });
  const notes = await backend.listNotes();
  await act(async () => { await backend.startRecording(note.id); });
  const second = delayList(backend);
  await act(async () => screen.getByRole("button", { name: "そのノートを開く" }).click());
  await first(old);
  expect(list.queryByText("録音中の会議")).toBeNull();
  const refresh = delayList(backend);
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(screen.getByRole("alert")).toHaveTextContent("録音中のノートは削除できません");
  expect(screen.getByLabelText("タイトル")).toHaveValue("録音中の会議");
  await second(old);
  await refresh(notes);
  expect(list.getByText("録音中の会議")).toBeInTheDocument();
  expect(screen.getByLabelText("タイトル")).toHaveValue("録音中の会議");
});

it("[NOTE-014] 削除に失敗したノートが後で一覧から消えたら次を開く", async () => {
  const backend = createMemoryBackend({ seed: true, confirm: () => true });
  const [first, second] = await backend.listNotes();
  vi.spyOn(backend, "deleteNote").mockRejectedValueOnce("削除できません");
  openApp(backend);
  await screen.findByDisplayValue(first.title);
  await act(async () => screen.getByRole("button", { name: "ノートを削除" }).click());
  expect(screen.getByRole("alert")).toHaveTextContent("削除できません");
  expect(screen.getByLabelText("タイトル")).toHaveValue(first.title);
  await backend.deleteNote(first.id);
  await act(async () => backend.requestOpenNote({ noteId: first.id, enhance: false }));
  expect(screen.getByLabelText("タイトル")).toHaveValue(second.title);
});

it("[NOTE-014] 再取得中に前後のノートが消えて新しい会議が加わっても、元の並びで 2 件下を開く", async () => {
  let now = 1_700_000_000_000;
  const backend = createMemoryBackend({ now: () => now++ });
  for (const title of ["残る会議", "直下", "削除対象", "直上", "先頭の会議"]) backend.simulateMeetingNote(title);
  const [first, above, target, below, last] = await backend.listNotes();
  openApp(backend);
  await screen.findByDisplayValue(first.title);
  const [respond, finish] = reloadTwice(backend, target.id);
  for (const note of [above, target, below]) await backend.deleteNote(note.id);
  await respond([first, last]);
  expect(screen.getByLabelText("タイトル")).toHaveValue(target.title);
  act(() => { backend.simulateMeetingNote("新しい会議"); });
  await finish([first, last]);
  expect(screen.getByLabelText("タイトル")).toHaveValue(last.title);
});

it("[NOTE-020] 登録後の再試行中に起動時の空の一覧が届いても案内を出さない", async () => {
  const backend = createMemoryBackend();
  let register!: () => void;
  backend.onNoteCreated = (_, ready) => {
    register = ready!;
    return () => {};
  };
  const initial = delayList(backend);
  openApp(backend);
  backend.simulateMeetingNote("登録前の会議");
  const notes = await backend.listNotes();
  const fail = delayListFailure(backend);
  const retry = delayList(backend);
  await act(async () => register());
  await fail("登録後の取得失敗");
  await initial([]);
  expect(screen.queryByText("最初の会議ノートを作りましょう")).toBeNull();
  expect(screen.queryByRole("alert")).toBeNull();
  await retry(notes);
  expect(screen.getByLabelText("タイトル")).toHaveValue("登録前の会議");
});

it("[NOTE-020] 登録後の再試行も失敗した後に起動時の取得が失敗したら再試行せずに知らせる", async () => {
  const backend = createMemoryBackend();
  const initial = delayListFailure(backend);
  const registered = delayListFailure(backend);
  const retry = delayListFailure(backend);
  openApp(backend);
  await act(async () => {});
  await registered("登録後の取得失敗");
  expect(screen.queryByRole("alert")).toBeNull();
  await retry("再試行の失敗");
  expect(screen.queryByRole("alert")).toBeNull();
  expect(screen.queryByText("最初の会議ノートを作りましょう")).toBeNull();
  await initial("起動時の取得失敗");
  expect(backend.listNotes).toHaveBeenCalledTimes(3);
  expect(screen.getByRole("alert")).toHaveTextContent("起動時の取得失敗");
  expect(screen.getByText("最初の会議ノートを作りましょう")).toBeInTheDocument();
});

it.each([true, false])("[NOTE-020] 起動時の読み込みが終わるまで一覧に空の案内を出さない（ノートあり %s）", async (seed) => {
  const backend = createMemoryBackend({ seed });
  const notes = await backend.listNotes();
  backend.onNoteDeleted = () => () => {};
  const fail = delayListFailure(backend);
  const retry = delayList(backend);
  const list = openApp(backend);
  expect(list.queryByText("まだノートがありません")).toBeNull();
  await fail("起動時の取得失敗");
  expect(list.queryByText("まだノートがありません")).toBeNull();
  await retry(notes);
  if (seed) expect(list.getByText(notes[0].title)).toBeInTheDocument();
  else expect(list.getByText("まだノートがありません")).toBeInTheDocument();
});

it("[NOTE-020] 登録後の取得を待つ間も届いた一覧を表示し、検索できる", async () => {
  const backend = createMemoryBackend({ seed: true });
  const notes = await backend.listNotes();
  const initial = delayList(backend);
  const registered = delayList(backend);
  const list = openApp(backend);
  await act(async () => {});
  await initial(notes);
  expect(list.getByText(notes[0].title)).toBeInTheDocument();
  fireEvent.change(screen.getByLabelText("ノートを検索"), { target: { value: "該当なし" } });
  expect(list.getByText("一致するノートがありません")).toBeInTheDocument();
  await registered(notes);
  expect(list.getByText("一致するノートがありません")).toBeInTheDocument();
});
