import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { IDLE_STATUS, type RecordingStatus } from "../lib/types";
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
  expect(hook.result.current).toBe(90_000);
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
  expect(result.current).toBe(90_000);
  advance(1_000);
  expect(result.current).toBe(91_000);
  rerender(recording("a", 90_000, null));
  expect(result.current).toBe(91_000);
  rerender(recording("a", 90_000, Date.now()));
  advance(500);
  expect(result.current).toBe(91_500);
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
  expect(result.current).toBe(1_000);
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
