import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { IDLE_STATUS, type RecordingStatus } from "../lib/types";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import { useRecordingElapsed, useRemaining } from "./useRecordingTime";

const start = 1_700_000_000_000;

function recording(noteId: string, elapsedMs: number, runningSince: number | null): RecordingStatus {
  return { noteId, state: runningSince === null ? "paused" : "recording", elapsedMs, runningSince, sources: ["me"] };
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(start);
});

afterEach(() => {
  vi.useRealTimers();
});

function advance(ms: number) {
  act(() => { vi.advanceTimersByTime(ms); });
}

it("[REC-011] 途中で開いた窓に、一時停止前と再開後の録音時間の合計を表示する", () => {
  const { result } = renderHook(() => useRecordingElapsed(recording("a", 60_000, start - 7_500)));
  expect(result.current).toBe(67_500);
  advance(500);
  expect(result.current).toBe(68_000);
});

it("[REC-007] 一時停止の通知が遅れても、本体が停止した時点の録音時間を表示する", () => {
  const { result, rerender } = renderHook((s) => useRecordingElapsed(s), { initialProps: recording("a", 0, start) });
  advance(1_100);
  expect(result.current).toBe(1_000);
  rerender(recording("a", 800, null));
  expect(result.current).toBe(800);
  rerender(recording("a", 800, Date.now()));
  advance(1_000);
  expect(result.current).toBe(1_800);
});

function afterRollback() {
  const hook = renderHook((s) => useRecordingElapsed(s), { initialProps: recording("a", 0, start - 90_000) });
  vi.setSystemTime(start - 600_000);
  advance(500);
  expect(hook.result.current).toBe(90_500);
  return hook;
}

it("[REC-011] 時計が戻った後でも、別のノートでは録音時間を引き継がない", () => {
  const { result, rerender } = afterRollback();
  rerender(recording("b", 0, Date.now()));
  expect(result.current).toBe(0);
});

it("[REC-011] 同じノートでも停止後に録音し直すと 0 から数える", () => {
  const { result, rerender } = afterRollback();
  rerender(IDLE_STATUS);
  rerender(recording("a", 0, Date.now()));
  expect(result.current).toBe(0);
});

it("[REC-007] 時計が戻って本体の起点が変わっても、同じ時間を二重に数えない", () => {
  const { result, rerender } = afterRollback();
  rerender(recording("a", 0, Date.now() - 89_000));
  expect(result.current).toBe(90_500);
  advance(1_000);
  expect(result.current).toBe(91_500);
  rerender(recording("a", 91_500, null));
  expect(result.current).toBe(91_500);
  rerender(recording("a", 91_500, Date.now()));
  advance(500);
  expect(result.current).toBe(92_000);
});

const question = { noteId: "a", deadline: start + 120_000 };

it.each([30_000, 600_000])("[POP-014] 時計が %i ミリ秒戻ってから開いても本体の残り時間を表示する", async (back) => {
  vi.setSystemTime(start + 33_000 - back);
  const backend = { getRecordingCheckRemaining: vi.fn().mockResolvedValue(87_000) };
  const { result } = renderHook(() => useRemaining(backend, question));
  await act(async () => {});
  expect(result.current).toBe(87_000);
  expect(backend.getRecordingCheckRemaining).toHaveBeenCalledWith("a", start + 120_000);
});

it("[POP-014] 表示中に時計が戻っても残り時間を増やさず、0 で止める", async () => {
  const backend = { getRecordingCheckRemaining: async () => 1_500 };
  const { result } = renderHook(() => useRemaining(backend, question));
  await act(async () => {});
  advance(500);
  vi.setSystemTime(start - 30_000);
  advance(500);
  expect(result.current).toBe(500);
  advance(3_000);
  expect(result.current).toBe(0);
});

it("[POP-014] 確認の出し直しでは、前の確認の遅れた応答を使わない", async () => {
  let finish!: (ms: number) => void;
  const backend = {
    getRecordingCheckRemaining: vi.fn()
      .mockReturnValueOnce(new Promise<number>((resolve) => { finish = resolve; }))
      .mockResolvedValueOnce(119_000),
  };
  const { result, rerender } = renderHook((q) => useRemaining(backend, q), { initialProps: question });
  rerender({ ...question, deadline: start + 420_000 });
  await act(async () => finish(50_000));
  expect(result.current).toBe(119_000);
  advance(1_000);
  expect(result.current).toBe(118_000);
});

it.each(["a", "b"])("[REC-011] 停止後に時計が戻ってもノート %s の次の録音は 0 から数える", (id) => {
  const { result, rerender } = renderHook((s) => useRecordingElapsed(s), { initialProps: recording("a", 0, start) });
  advance(300_000);
  rerender(IDLE_STATUS);
  vi.setSystemTime(Date.now() - 600_000);
  advance(60_000);
  rerender(recording(id, 0, Date.now()));
  expect(result.current).toBe(0);
  advance(1_000);
  expect(result.current).toBe(1_000);
});

it.each([
  ["待機", IDLE_STATUS],
  ["一時停止", recording("a", 30_000, null)],
] as const)("[REC-011] %s中に時計が戻っても新しいノートでは 0 から数える", (_, status) => {
  const { result, rerender } = renderHook((s) => useRecordingElapsed(s), { initialProps: status });
  advance(300_000);
  vi.setSystemTime(Date.now() - 600_000);
  advance(60_000);
  rerender(recording("b", 0, Date.now()));
  expect(result.current).toBe(0);
});

it("[REC-011] 表示の再開時にすぐ更新し、非表示と終了時にタイマーを解除する", () => {
  const status = recording("a", 0, start);
  const { result, rerender, unmount } = renderHook((active) => useRecordingElapsed(status, active), { initialProps: true });
  advance(1_000);
  rerender(false);
  expect(vi.getTimerCount()).toBe(0);
  advance(5_000);
  rerender(true);
  expect(result.current).toBe(6_000);
  unmount();
  expect(vi.getTimerCount()).toBe(0);
});

it.each([
  ["確認が終了済み", async (): Promise<null> => null],
  ["取得に失敗", async () => { throw new Error("取得失敗"); }],
] as const)("[POP-014] %sの場合は残り時間を表示しない", async (_, getRecordingCheckRemaining) => {
  const backend = { getRecordingCheckRemaining };
  const { result } = renderHook(() => useRemaining(backend, question));
  await act(async () => {});
  advance(1_000);
  expect(result.current).toBeNull();
});

it("[POP-014] 確認を出し直すと前の残り時間とタイマーを破棄する", async () => {
  let finish!: (ms: number) => void;
  const backend = {
    getRecordingCheckRemaining: vi.fn()
      .mockResolvedValueOnce(5_000)
      .mockReturnValueOnce(new Promise<number>((resolve) => { finish = resolve; })),
  };
  const { result, rerender } = renderHook((q) => useRemaining(backend, q), { initialProps: question });
  await act(async () => {});
  advance(300);
  rerender({ ...question, deadline: start + 500_000 });
  expect(result.current).toBeNull();
  advance(100);
  await act(async () => finish(120_000));
  advance(250);
  expect(result.current).toBe(120_000);
  advance(250);
  expect(result.current).toBe(119_500);
});

it("[REC-006] 一時停止中は録音時間を更新しない", () => {
  const { rerender } = renderHook((s) => useRecordingElapsed(s), { initialProps: recording("a", 0, start) });
  advance(1_000);
  rerender(recording("a", 1_000, null));
  expect(vi.getTimerCount()).toBe(0);
});

it("[REC-011] 表示中に届いた録音開始の通知では次の更新まで通知の遅れを加えない", () => {
  const { result, rerender } = renderHook((s) => useRecordingElapsed(s, true), { initialProps: IDLE_STATUS });
  advance(250);
  rerender(recording("a", 0, start + 100));
  expect(result.current).toBe(0);
  advance(250);
  expect(result.current).toBe(400);
});

it("[REC-007] 時計が戻った後に一時停止して再開しても、停止中の時間を含めない", () => {
  const { result, rerender } = renderHook((s) => useRecordingElapsed(s), { initialProps: recording("a", 0, start) });
  advance(90_000);
  vi.setSystemTime(Date.now() - 600_000);
  advance(500);
  rerender(recording("a", 90_500, null));
  advance(300_000);
  rerender(recording("a", 90_500, Date.now()));
  expect(result.current).toBe(90_500);
  advance(1_000);
  expect(result.current).toBe(91_500);
});

it("[REC-011] 折りたたみ中に時計が戻っても、広げると本体の録音時間に追いつく", () => {
  const { result, rerender } = renderHook(
    ({ since, active }) => useRecordingElapsed(recording("a", 0, since), active),
    { initialProps: { since: start, active: true } },
  );
  advance(1_800_000);
  rerender({ since: start, active: false });
  advance(120_000);
  vi.setSystemTime(Date.now() - 600_000);
  const since = Date.now() - 1_920_000;
  rerender({ since, active: false });
  advance(1_000);
  rerender({ since, active: true });
  expect(result.current).toBe(1_921_000);
});

it("[REC-011][POP-014] 時計を進めても録音時間と残り時間は実際の経過で更新する", async () => {
  const backend = { getRecordingCheckRemaining: async () => 120_000 };
  const timer = renderHook(() => useRecordingElapsed(recording("a", 0, start)));
  const remaining = renderHook(() => useRemaining(backend, question));
  await act(async () => {});
  vi.setSystemTime(start + 600_000);
  advance(500);
  expect(timer.result.current).toBe(500);
  expect(remaining.result.current).toBe(119_500);
});

it("[POP-014] 画面の時計が止まった後に本体から残り時間を取得する", async () => {
  const backend = { getRecordingCheckRemaining: vi.fn().mockResolvedValueOnce(120_000).mockResolvedValue(55_000) };
  const { result } = renderHook(() => useRemaining(backend, question));
  await act(async () => {});
  await act(async () => { vi.advanceTimersByTime(5_000); });
  expect(result.current).toBe(55_000);
});

it("[REC-011] 画面の時計が止まった後に本体の録音時間に合わせる", async () => {
  const backend = createMemoryBackend();
  const initial = recording("a", 0, start);
  vi.spyOn(backend, "getRecordingStatus").mockResolvedValue(recording("a", 0, start - 60_000));
  const { result } = renderHook(() => useRecordingElapsed(initial), {
    wrapper: ({ children }) => <BackendContext.Provider value={backend}>{children}</BackendContext.Provider>,
  });
  await act(async () => { vi.advanceTimersByTime(5_000); });
  expect(result.current).toBe(65_000);
});

function delayed<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

async function wait(ms = 0) {
  await act(async () => { await vi.advanceTimersByTimeAsync(ms); });
}

function recordingTimer(getStatus: () => Promise<RecordingStatus>) {
  const backend = createMemoryBackend();
  const get = vi.spyOn(backend, "getRecordingStatus").mockImplementation(getStatus);
  const hook = renderHook(
    ({ status, active }) => useRecordingElapsed(status, active),
    {
      initialProps: { status: recording("a", 0, start), active: true },
      wrapper: ({ children }) => <BackendContext.Provider value={backend}>{children}</BackendContext.Provider>,
    },
  );
  return { ...hook, get };
}

it("[REC-011] 補正通知の前に録音時間を再表示しても、すぐに本体から取得する", async () => {
  vi.setSystemTime(start + 660_000);
  const { result } = recordingTimer(async () => recording("a", 0, start + 600_000));
  await wait();
  expect(result.current).toBe(60_000);
});

it("[REC-007] 同期中に時計が進んだら取り直し、一時停止時は本体の値に合わせる", async () => {
  const response = delayed<RecordingStatus>();
  const { result, rerender, get } = recordingTimer(async () => recording("a", 0, start));
  await wait(500);
  get.mockReturnValueOnce(response.promise).mockResolvedValue(recording("a", 0, start + 600_000));
  await wait(4_500);
  vi.setSystemTime(Date.now() + 600_000);
  await act(async () => response.resolve(recording("a", 0, start)));
  expect(get).toHaveBeenCalledTimes(3);
  expect(result.current).toBe(5_000);
  await wait(500);
  rerender({ status: recording("a", 0, Date.now() - 5_000), active: true });
  expect(result.current).toBe(5_500);
  rerender({ status: recording("a", 5_000, null), active: false });
  await wait(60_000);
  expect(result.current).toBe(5_000);
});

it("[REC-011] 時計の変更が続いても、同期ごとに取り直すのは1回までとする", async () => {
  const { get, result } = recordingTimer(async () => {
    vi.setSystemTime(Date.now() + 1_001);
    return recording("a", 0, start);
  });
  await wait(500);
  expect(get).toHaveBeenCalledTimes(2);
  expect(result.current).toBe(500);
  await wait(4_500);
  expect(get).toHaveBeenCalledTimes(4);
  expect(result.current).toBe(5_000);
});

it("[REC-011] 非表示中と再表示後に届く古い応答を破棄し、表示中だけ同期する", async () => {
  const previous = delayed<RecordingStatus>();
  const hidden = delayed<RecordingStatus>();
  const { result, get, rerender, unmount } = recordingTimer(() => previous.promise);
  const status = recording("a", 0, start);
  await wait(500);
  rerender({ status, active: false });
  await wait(9_500);
  expect(get).toHaveBeenCalledTimes(1);
  await act(async () => previous.resolve(recording("a", 0, start - 100_000)));
  expect(result.current).toBe(500);
  get.mockReturnValueOnce(hidden.promise).mockResolvedValue(recording("a", 0, start - 60_000));
  rerender({ status, active: true });
  rerender({ status: recording("b", 0, start), active: true });
  rerender({ status, active: true });
  await wait();
  expect(result.current).toBe(70_000);
  await act(async () => hidden.resolve(recording("a", 0, start - 100_000)));
  expect(result.current).toBe(70_000);
  await wait(5_000);
  get.mockResolvedValue(recording("a", 0, start - 90_000));
  await wait(5_000);
  expect(result.current).toBe(110_000);
  expect(get).toHaveBeenCalledTimes(6);
  unmount();
  expect(vi.getTimerCount()).toBe(0);
});

it("[REC-011] 録音状態の取得が毎回5秒を超えても応答を反映する", async () => {
  const { get, result } = recordingTimer(async () => {
    await new Promise((resolve) => setTimeout(resolve, 5_500));
    return recording("a", 0, start - 60_000);
  });
  await wait(16_000);
  expect(get).toHaveBeenCalledTimes(2);
  expect(result.current).toBe(76_000);
});

it("[POP-014] 再取得の応答が遅れても残り時間を増やさず、次の短縮を反映する", async () => {
  const response = delayed<number>();
  const getRecordingCheckRemaining = vi.fn().mockResolvedValueOnce(120_000)
    .mockReturnValueOnce(response.promise).mockResolvedValue(25_000);
  const backend = { getRecordingCheckRemaining };
  const { result } = renderHook(() => useRemaining(backend, question));
  await wait(9_000);
  expect(result.current).toBe(111_000);
  await act(async () => response.resolve(115_000));
  expect(result.current).toBe(111_000);
  await wait(1_000);
  expect(result.current).toBe(25_000);
});

it("[POP-014] 残り時間の応答に毎回5秒を超えても重複して要求しない", async () => {
  const getRecordingCheckRemaining = vi.fn().mockResolvedValueOnce(120_000).mockImplementation(async () => {
    await new Promise((resolve) => setTimeout(resolve, 5_500));
    return 0;
  });
  const backend = { getRecordingCheckRemaining };
  const { result } = renderHook(() => useRemaining(backend, question));
  await wait(11_000);
  expect(getRecordingCheckRemaining).toHaveBeenCalledTimes(2);
  expect(result.current).toBe(0);
});

it("[POP-014] 初回の取得に失敗しても5秒後に再取得する", async () => {
  const getRecordingCheckRemaining = vi.fn().mockRejectedValueOnce(Error()).mockResolvedValue(115_000);
  const backend = { getRecordingCheckRemaining };
  const { result } = renderHook(() => useRemaining(backend, question));
  await wait(4_999);
  expect(result.current).toBeNull();
  await wait(1);
  expect(result.current).toBe(115_000);
});

it("[POP-014] 初回の応答に1秒かかったら直ちに再取得する", async () => {
  const response = delayed<number>();
  const getRecordingCheckRemaining = vi.fn().mockReturnValueOnce(response.promise).mockResolvedValue(119_000);
  const backend = { getRecordingCheckRemaining };
  const { result } = renderHook(() => useRemaining(backend, question));
  await wait(1_000);
  await act(async () => response.resolve(120_000));
  expect(result.current).toBe(119_000);
});

it("[REC-011] 同期の応答が別の録音または一時停止中なら起点を更新しない", async () => {
  const { get, result } = recordingTimer(async () => recording("b", 0, start - 60_000));
  await wait(500);
  expect(result.current).toBe(500);
  get.mockResolvedValue(recording("a", 80_000, null));
  await wait(4_500);
  expect(result.current).toBe(5_000);
});
