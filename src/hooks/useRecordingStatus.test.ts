import { act, renderHook } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { createMemoryBackend } from "../lib/memoryBackend";
import { IDLE_STATUS, type RecordingStatus } from "../lib/types";
import { useRecordingStatus } from "./useRecordingStatus";

it("[REC-033] 録音中に補正した起点の通知が届いたら、古い起点の応答を使わない", async () => {
  const backend = createMemoryBackend();
  const status: RecordingStatus = {
    ...IDLE_STATUS, state: "recording", noteId: "a", runningSince: 1_700_000_000_000,
  };
  let notify!: (value: RecordingStatus) => void;
  let finish!: (value: RecordingStatus) => void;
  vi.spyOn(backend, "onRecordingStatus").mockImplementation((cb) => {
    notify = cb;
    return () => {};
  });
  vi.spyOn(backend, "getRecordingStatus").mockReturnValue(new Promise((resolve) => { finish = resolve; }));
  const { result } = renderHook(() => useRecordingStatus(backend));
  const corrected = { ...status, runningSince: 1_699_999_400_000 };
  act(() => notify(corrected));
  await act(async () => finish(status));
  expect(result.current).toEqual(corrected);
});

it("[REC-016][REC-033] 登録後の取得を優先し、初回の応答が遅れても一時停止中のままにする", async () => {
  const backend = createMemoryBackend();
  const paused: RecordingStatus = { ...IDLE_STATUS, state: "paused", noteId: "a", elapsedMs: 5_000 };
  let finish!: (value: RecordingStatus) => void;
  vi.spyOn(backend, "getRecordingStatus")
    .mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }))
    .mockResolvedValueOnce(paused);
  const { result } = renderHook(() => useRecordingStatus(backend));
  await act(async () => {});
  expect(result.current).toEqual(paused);
  await act(async () => finish(IDLE_STATUS));
  expect(result.current).toEqual(paused);
});

it("[REC-016] 取得に失敗しても次の通知を反映し、窓を閉じた後は再取得しない", async () => {
  const backend = createMemoryBackend();
  let ready!: () => void;
  let notify!: (value: RecordingStatus) => void;
  const off = vi.fn();
  vi.spyOn(backend, "onRecordingStatus").mockImplementation((cb, onReady) => {
    notify = cb;
    ready = onReady!;
    return off;
  });
  const get = vi.spyOn(backend, "getRecordingStatus").mockRejectedValue(new Error("取得失敗"));
  const { result, unmount } = renderHook(() => useRecordingStatus(backend));
  await act(async () => ready());
  const paused: RecordingStatus = { ...IDLE_STATUS, state: "paused", noteId: "a" };
  act(() => notify(paused));
  expect(result.current).toEqual(paused);
  unmount();
  ready();
  expect(off).toHaveBeenCalledOnce();
  expect(get).toHaveBeenCalledTimes(2);
});
