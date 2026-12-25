import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import type { CompanionBadge, CompanionLive, CompanionResult, Segment } from "../lib/types";
import { CompanionDetail } from "./CompanionDetail";
import { TranscriptList } from "./TranscriptPanel";

const title = "<script>経費精算</script>";
const location = "C:\\共有\\手順.txt";
const phrase = "手順はどこですか？";
const sample: CompanionResult = {
  segmentId: 1,
  source: "folder",
  title,
  location,
  part: null,
  excerpt: '<img src="https://example.invalid/img"> https://example.invalid/manual',
  passage: "https://example.invalid/manual",
  clues: ["手順"],
  utterance: phrase,
};
const badge = (result: CompanionResult): CompanionBadge => ({
  segmentId: result.segmentId, state: "found", result,
});

const detail = () => screen.getByRole("article", { name: "相棒が見つけた情報" });

it("[CMP-021][CMP-022][CMP-023][CMP-024][TRN-018] バッジで同じ話者のまとまりを分け、末尾を読んでいるときだけ追従する", () => {
  const segments: Segment[] = ["前の発言", phrase, "次の発言"].map((text, index) => ({
    id: index, noteId: "note", speaker: "them", text, startedAt: index * 10_000, endedAt: index * 10_000 + 3_000,
  }));
  const onSelect = vi.fn();
  const transcript = (item?: CompanionBadge) => (
    <TranscriptList segments={segments} breaks={[]} live sources={["them"]}
      badges={new Map(item ? [[item.segmentId, item]] : [])} selectedResult={null} onSelectResult={onSelect} />
  );
  const { container, rerender } = render(transcript());
  const list = container.querySelector(".transcript-list") as HTMLDivElement;
  expect(list.querySelectorAll(".utterance")).toHaveLength(1);
  Object.defineProperties(list, {
    clientHeight: { value: 100 },
    scrollHeight: { value: 200, writable: true },
  });
  list.scrollTop = 52;
  fireEvent.scroll(list);
  rerender(transcript({ segmentId: 1, state: "searching", target: "手順" }));
  const searching = screen.getByText("調べています：手順");
  expect(searching.querySelector(".spinner")).toBeInTheDocument();
  expect(searching.previousElementSibling).toHaveTextContent(phrase);
  expect(searching.nextElementSibling).toHaveTextContent("次の発言");
  expect(list.querySelectorAll(".utterance")).toHaveLength(2);
  expect(list.scrollTop).toBe(200);

  list.scrollTop = 10;
  fireEvent.scroll(list);
  rerender(transcript({ segmentId: 1, state: "notFound", target: "手順" }));
  expect(screen.getByText("見つかりませんでした：手順").tagName).toBe("P");
  expect(list.scrollTop).toBe(10);
  rerender(transcript(badge(sample)));
  const found = screen.getByRole("button", { name: /経費精算.*ローカルのフォルダ/ });
  fireEvent.click(found);
  expect(onSelect).toHaveBeenCalledWith(1);
  expect(list.scrollTop).toBe(10);
});

it("[CMP-027][CMP-028][CMP-030][CMP-031][CMP-045][IDX-031][SEC-009] ファイルの詳細を文字として表示し、保存結果の ID で開く", async () => {
  const backend = createMemoryBackend();
  const copy = vi.spyOn(backend, "copyText").mockResolvedValueOnce().mockRejectedValueOnce(new Error("clipboard"));
  const open = vi.spyOn(backend, "openCompanionFile").mockRejectedValue("ファイルが見つかりません（移動または削除された可能性があります）");
  vi.useFakeTimers();
  try {
    render(<BackendContext.Provider value={backend}>
      <CompanionDetail noteId="録音ノート" result={sample} onClose={vi.fn()} onOpenNote={vi.fn()} onAppend={vi.fn()} appending={false} />
    </BackendContext.Provider>);
    const content = within(detail());
    expect(content.getByRole("heading", { name: title })).toBeInTheDocument();
    expect(content.getByText(location)).toBeInTheDocument();
    expect(content.getByText(phrase)).toBeInTheDocument();
    expect(content.getByText("https://example.invalid/manual").tagName).toBe("MARK");
    expect(content.queryByRole("link")).not.toBeInTheDocument();
    expect(detail().querySelector("script,img")).toBeNull();

    const copyButton = content.getByRole("button", { name: "パスをコピー" });
    await act(async () => fireEvent.click(copyButton));
    expect(copy).toHaveBeenCalledWith(location);
    expect(content.getByText("コピーしました")).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(3_000));
    expect(content.queryByText("コピーしました")).not.toBeInTheDocument();
    await act(async () => fireEvent.click(copyButton));
    expect(content.getByText("コピーできませんでした")).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(3_000));
    expect(content.queryByText("コピーできませんでした")).not.toBeInTheDocument();
    await act(async () => fireEvent.click(content.getByRole("button", { name: "ファイルを開く" })));
    expect(open).toHaveBeenCalledWith("録音ノート", 1);
    expect(content.getByRole("status")).toHaveTextContent("ファイルが見つかりません");
  } finally {
    vi.useRealTimers();
  }
});

it("[IDX-032] 過去のノートは要点と場所をコピーし、該当箇所がなければ場所をコピーする", async () => {
  const user = userEvent.setup();
  const backend = createMemoryBackend();
  const copy = vi.spyOn(backend, "copyText");
  const open = vi.spyOn(backend, "openCompanionNote").mockResolvedValue("source-note");
  const onOpenNote = vi.fn();
  const form = (passage: string | null) => (
    <BackendContext.Provider value={backend}>
      <CompanionDetail noteId="録音ノート" result={{
        ...sample, source: "note", passage, excerpt: "支払日は末日", part: "メモ",
        location: "ノート「経理」 2026年11月20日（金） 15:04",
      }} onClose={vi.fn()} onOpenNote={onOpenNote} onAppend={vi.fn()} appending={false} />
    </BackendContext.Provider>
  );
  const { rerender } = render(form("支払日は末日"));
  expect(within(detail()).getByText("Kiroscribe の過去のノート")).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "要点をコピー" }));
  expect(copy).toHaveBeenLastCalledWith("支払日は末日\n（ノート「経理」 2026年11月20日（金） 15:04）");
  rerender(form(null));
  await user.click(screen.getByRole("button", { name: "要点をコピー" }));
  expect(copy).toHaveBeenLastCalledWith("ノート「経理」 2026年11月20日（金） 15:04");
  await user.click(screen.getByRole("button", { name: "ノートを開く" }));
  expect(open).toHaveBeenCalledWith("録音ノート", 1);
  expect(onOpenNote).toHaveBeenCalledWith("source-note");
});

it("[CMP-029][CMP-069][CMP-070][CMP-071][CMP-033] 詳細を切り替え、下書きを残したまま元の表示へ戻る", async () => {
  const user = userEvent.setup();
  const backend = createMemoryBackend();
  const other = await backend.createNote();
  await backend.updateNote(other.id, { title: "別のノート" });
  const note = await backend.createNote();
  await backend.updateNote(note.id, { title: "録音のノート", enhancedNotes: "議事録の本文" });
  const first = backend.emitSegment(note.id, "me", phrase);
  const second = backend.emitSegment(note.id, "me", "別の質問");
  vi.spyOn(backend, "getCompanionState").mockImplementation(async (id) => ({
    live: null,
    results: id === note.id ? [
      { ...sample, segmentId: first.id }, { ...sample, segmentId: second.id, title: "別の資料" },
    ] : [],
  }));
  const append = vi.spyOn(backend, "appendCompanionResult").mockImplementation(async (id) => {
    const saved = await backend.getNote(id);
    return backend.updateNote(id, { userNotes: `${saved.userNotes}\n- ${title}: ${location}` });
  });
  render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  const notes = screen.getByRole("navigation", { name: "ノート一覧" });
  await user.click(await within(notes).findByText("録音のノート"));
  await user.click(await screen.findByRole("tab", { name: "自分のメモ" }));
  await user.type(screen.getByLabelText("自分のメモ"), "新しい下書き");
  await user.click(screen.getByRole("tab", { name: "議事録" }));
  await user.click(screen.getByRole("button", { name: /文字起こし/ }));
  const firstBadge = await screen.findByRole("button", { name: /経費精算.*ローカルのフォルダ/ });
  await user.click(firstBadge);
  expect(firstBadge).toHaveAttribute("aria-pressed", "true");
  expect(firstBadge).toHaveTextContent("中央に表示中");
  await user.click(screen.getByRole("button", { name: /別の資料/ }));
  expect(within(detail()).getByRole("heading", { name: "別の資料" })).toBeInTheDocument();

  fireEvent.keyDown(window, { key: "Escape", isComposing: true });
  expect(detail()).toBeInTheDocument();
  for (const [button, dialog] of [["設定", "設定"], ["ヘルプ", "ヘルプ"]]) {
    // 1 回の Esc と、押し続けた Esc のどちらでも、閉じるのはダイアログだけ
    for (const keys of ["{Escape}", "{Escape>4/}"]) {
      await user.click(screen.getByRole("button", { name: button }));
      expect(await screen.findByRole("dialog", { name: dialog })).toBeInTheDocument();
      await user.keyboard(keys);
      expect(screen.queryByRole("dialog", { name: dialog })).not.toBeInTheDocument();
      expect(detail()).toBeInTheDocument();
    }
  }
  await user.keyboard("{Escape}");
  expect(screen.getByRole("tab", { name: "議事録" })).toHaveAttribute("aria-selected", "true");

  await user.click(firstBadge);
  await user.click(within(detail()).getByRole("button", { name: "メモに追記" }));
  expect(await within(detail()).findByText("メモに追記しました")).toBeInTheDocument();
  expect(append).toHaveBeenCalledWith(note.id, first.id);
  await user.click(within(detail()).getByRole("button", { name: "ノートに戻る" }));
  await user.click(screen.getByRole("tab", { name: "自分のメモ" }));
  expect(screen.getByLabelText("自分のメモ")).toHaveValue(`新しい下書き\n- ${title}: ${location}`);
  await user.click(firstBadge);
  await user.click(within(notes).getByText("別のノート"));
  await waitFor(() => expect(screen.queryByRole("article", { name: "相棒が見つけた情報" })).not.toBeInTheDocument());
});

it("[CMP-034][CMP-035][CMP-076] 録音バーに相棒の状態と件数を表示し、API キーで止まった場合に設定を開く", async () => {
  const user = userEvent.setup();
  const backend = createMemoryBackend();
  const note = await backend.createNote();
  await backend.setApiKey("openai", "sk-test-openai");
  let update: ((live: CompanionLive) => void) | undefined;
  vi.spyOn(backend, "onCompanionUpdated").mockImplementation((cb, ready) => {
    update = cb;
    if (ready) queueMicrotask(ready);
    return () => {};
  });
  render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  await user.click(await screen.findByRole("button", { name: "録音を開始" }));
  const publish = (revision: number, status: CompanionLive["status"], foundCount = 0) =>
    act(() => update?.({ noteId: note.id, revision, status, foundCount, badges: [] }));
  publish(1, "listening");
  expect(screen.getByText("相棒 聞き取り中")).toHaveTextContent("0 件");
  publish(2, "listening", 1);
  expect(screen.getByText("相棒 聞き取り中")).toHaveTextContent("1 件");
  publish(3, "apiKey", 1);
  await user.click(screen.getByRole("button", { name: "相棒 停止中（API キー）" }));
  expect(await screen.findByRole("dialog", { name: "設定" })).toBeInTheDocument();
  await user.keyboard("{Escape}");
  publish(4, "limit", 1);
  expect(screen.getByText("相棒 停止中（回数の上限）")).toBeInTheDocument();
  publish(5, null);
  publish(4, "limit", 1);
  expect(screen.queryByText(/相棒 (停止中|聞き取り中)/)).not.toBeInTheDocument();
});
