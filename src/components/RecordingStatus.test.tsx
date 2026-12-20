import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import { IDLE_STATUS, type RecordingStatus } from "../lib/types";
import { CompanionWindow } from "./CompanionWindow";
import { MeetingPopup } from "./MeetingPopup";

afterEach(() => vi.useRealTimers());

it("[REC-016] 停止の応答より先に次の自動録音が始まると、新しい録音を表示する", async () => {
  const backend = createMemoryBackend({ seed: true });
  await backend.setApiKey("openai", "sk-test");
  const [note] = await backend.listNotes();
  await backend.startRecording(note.id);
  let finish!: () => void;
  const stop = backend.stopRecording;
  vi.spyOn(backend, "stopRecording").mockImplementation(async () => {
    const stopped = await stop();
    const next = backend.simulateMeetingNote("次の会議");
    await backend.startRecording(next.id);
    await new Promise<void>((resolve) => { finish = resolve; });
    return stopped;
  });
  render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  fireEvent.click(await screen.findByRole("button", { name: "停止" }));
  await screen.findByText(/別のノートで録音中/);
  await act(async () => finish());
  expect(screen.getByText(/別のノートで録音中/)).toBeInTheDocument();
});

it.each(["本体", "ポップアップ", "相棒の窓"])(
  "[REC-016] %sで登録前の一時停止を反映し、再開の通知より遅い取得の応答を無視する",
  async (view) => {
    vi.useFakeTimers();
    const backend = createMemoryBackend({ seed: true });
    await backend.setApiKey("openai", "sk-test");
    const [note] = await backend.listNotes();
    await backend.startRecording(note.id);
    backend.setPopup({ kind: "recording", noteId: note.id, app: "Zoom", title: note.title });
    backend.setCompanionWindow({
      noteId: note.id, mode: "expanded", revision: 1, hasUnreadNew: false, limitReached: false,
      freshSegmentId: null, searching: null, notFound: [], found: [],
    });
    let register!: () => void;
    const subscribe = backend.onRecordingStatus;
    vi.spyOn(backend, "onRecordingStatus").mockImplementation((cb, ready) => {
      let off: (() => void) | undefined;
      register = () => {
        off = subscribe(cb);
        ready?.();
      };
      return () => off?.();
    });
    const View = view === "本体" ? App : view === "ポップアップ" ? MeetingPopup : CompanionWindow;
    const open = () => render(<BackendContext.Provider value={backend}><View /></BackendContext.Provider>);
    let firstView!: ReturnType<typeof open>;
    await act(async () => { firstView = open(); });
    act(() => { vi.advanceTimersByTime(5_000); });
    await backend.pauseRecording();
    await act(async () => register());
    act(() => { vi.advanceTimersByTime(2_000); });
    expect(screen.getByRole("timer")).toHaveTextContent("0:05");
    if (view === "本体") expect(screen.getByRole("timer")).toHaveTextContent("一時停止中");
    if (view === "ポップアップ") expect(firstView.container.querySelector(".rec-dot")).not.toHaveClass("is-live");
    firstView.unmount();

    let complete!: (status: RecordingStatus) => void;
    await act(async () => { open(); });
    vi.spyOn(backend, "getRecordingStatus").mockReturnValue(new Promise((resolve) => { complete = resolve; }));
    act(() => register());
    await act(async () => { await backend.resumeRecording(); });
    await act(async () => complete(IDLE_STATUS));
    act(() => { vi.advanceTimersByTime(1_000); });
    expect(screen.getByRole("timer")).toHaveTextContent("0:06");
  },
);

it.each([
  ["paused", "別のノートで一時停止中 5:00"],
  ["finishing", "別のノートの文字起こしを仕上げています…"],
] as const)("[REC-013] %s の表示から対象のノートを開ける", async (state, label) => {
  const backend = createMemoryBackend({ seed: true });
  const [note, other] = await backend.listNotes();
  vi.spyOn(backend, "getRecordingStatus").mockResolvedValue({
    ...IDLE_STATUS, noteId: other.id, state, elapsedMs: state === "paused" ? 300_000 : 0,
  });
  const { container } = render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  await screen.findByDisplayValue(note.title);
  expect(screen.getByText(label)).toBeInTheDocument();
  expect(container.querySelector(".recording-bar .rec-dot.is-live")).toBeNull();
  expect(screen.getByLabelText("録音中")).not.toHaveClass("is-live");
  fireEvent.click(screen.getByRole("button", { name: "そのノートを開く" }));
  expect(await screen.findByDisplayValue(other.title)).toBeInTheDocument();
});

it.each([
  ["録音を開始", "一時停止"],
  ["一時停止", "再開"],
  ["再開", "一時停止"],
  ["停止", "録音を開始"],
  ["新しいノートで録音", "一時停止"],
])("[REC-016] %s の応答が通知より早ければ %s を有効にする", async (action, next) => {
  const backend = createMemoryBackend({ seed: true });
  await backend.setApiKey("openai", "sk-test");
  const [note] = await backend.listNotes();
  if (action !== "録音を開始") await backend.startRecording(note.id);
  if (action === "再開") await backend.pauseRecording();
  if (action === "新しいノートで録音") {
    backend.emitSegment(note.id, "me", "前回の発言");
    await backend.stopRecording();
    await backend.updateNote(note.id, { enhancedNotes: "前回の議事録" });
  }
  vi.spyOn(backend, "onRecordingStatus").mockImplementation(() => () => {});
  render(<BackendContext.Provider value={backend}><App /></BackendContext.Provider>);
  if (action === "新しいノートで録音") fireEvent.click(await screen.findByRole("button", { name: "録音を再開" }));
  const button = await screen.findByRole("button", { name: action });
  const stop = vi.spyOn(backend, "stopRecording");
  await act(async () => {
    button.click();
    if (action === "停止") await stop.mock.results[0].value;
  });
  expect(screen.getByRole("button", { name: next })).toBeEnabled();
});
