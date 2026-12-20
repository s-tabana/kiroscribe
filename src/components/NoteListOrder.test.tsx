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
