import { act, fireEvent, renderHook } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { createMemoryBackend } from "../lib/memoryBackend";
import { NO_UPDATE, type UpdateStatus } from "../lib/types";
import { useUpdateActions, useUpdater } from "./useUpdater";

const available = { version: "0.3.0", notes: null, publishedAt: null };

function setup() {
  const backend = createMemoryBackend();
  const events = vi.spyOn(backend, "onUpdateStatus");
  const hook = renderHook(() => {
    const updater = useUpdater(backend);
    return { ...updater, ...useUpdateActions(updater) };
  });
  const notify = events.mock.calls[0][0];
  return { result: hook.result, unmount: hook.unmount, backend, notify };
}

it("[UPD-015][UPD-031] 失敗の通知後に読み直しの応答が届いてもインストール中に戻らない", async () => {
  const { backend, result, notify } = setup();
  const installing: UpdateStatus = { ...NO_UPDATE, available, phase: "installing", revision: 1 };
  act(() => notify(installing));
  expect(result.current.status.phase).toBe("installing");

  let respond!: (status: UpdateStatus) => void;
  const pending = new Promise<UpdateStatus>((resolve) => (respond = resolve));
  const read = vi.spyOn(backend, "getUpdateStatus").mockReturnValueOnce(pending);
  fireEvent.focus(window);
  expect(read).toHaveBeenCalledOnce();
  const failed = { ...NO_UPDATE, available, revision: 2 };
  act(() => notify(failed));
  expect(result.current.status).toEqual(failed);
  await act(async () => respond(installing));
  expect(result.current.status).toEqual(failed);
});

it("[UPD-031] 通知より新しい確認結果を反映し、遅れた通知では戻さない", async () => {
  const { backend, result, notify } = setup();
  const previous = { ...NO_UPDATE, revision: 1 };
  const checked = { ...NO_UPDATE, available, revision: 2 };
  vi.spyOn(backend, "checkForUpdate").mockResolvedValueOnce(checked);
  await act(async () => {
    const checking = result.current.check();
    notify(previous);
    await checking;
  });
  expect(result.current.status).toEqual(checked);
  act(() => notify(previous));
  expect(result.current.status).toEqual(checked);
});

it("[UPD-006][UPD-031] 新しい版の通知後に古い確認結果が届いても最新とは表示しない", async () => {
  const { backend, result, notify } = setup();
  const found = { ...NO_UPDATE, available, revision: 2 };
  vi.spyOn(backend, "checkForUpdate").mockResolvedValueOnce({ ...NO_UPDATE, revision: 1 });
  let checking!: Promise<void>;
  act(() => {
    checking = result.current.check();
    notify(found);
  });
  await act(async () => checking);
  expect(result.current.status).toEqual(found);
  expect(result.current.message).toBeNull();
});

it("[UPD-006][UPD-031] 手動の確認後に自動の確認でも新しい版が見つからなければ最新と表示し続ける", async () => {
  const { backend, result, notify } = setup();
  const automatic = { ...NO_UPDATE, checkedAt: 2_000, revision: 2 };
  vi.spyOn(backend, "checkForUpdate").mockResolvedValueOnce({ ...NO_UPDATE, checkedAt: 1_000, revision: 1 });
  await act(async () => result.current.check());
  expect(result.current.message?.text).toBe("最新のバージョンです");

  act(() => notify(automatic));
  expect(result.current.status).toEqual(automatic);
  expect(result.current.message?.text).toBe("最新のバージョンです");
});

it("[UPD-006][UPD-031] 新しい版がない通知が手動の確認の応答より先に届いても最新と表示する", async () => {
  const { backend, result, notify } = setup();
  const automatic = { ...NO_UPDATE, checkedAt: 2_000, revision: 2 };
  vi.spyOn(backend, "checkForUpdate").mockResolvedValueOnce({ ...NO_UPDATE, checkedAt: 1_000, revision: 1 });
  let checking!: Promise<void>;
  act(() => {
    checking = result.current.check();
    notify(automatic);
  });
  expect(result.current.checking).toBe(true);
  await act(async () => checking);
  expect(result.current.checking).toBe(false);
  expect(result.current.status).toEqual(automatic);
  expect(result.current.message?.text).toBe("最新のバージョンです");
});

it("[UPD-006][UPD-032] 手動の確認に通知と同じ状態が返ると「確認中…」の表示が終わる", async () => {
  const { backend, result, notify } = setup();
  const current = { ...NO_UPDATE, available, revision: 1, checkedAt: 2_000 };
  vi.spyOn(backend, "checkForUpdate").mockResolvedValueOnce(current);
  let checking!: Promise<void>;
  act(() => {
    checking = result.current.check();
    notify(current);
  });
  expect(result.current.checking).toBe(true);
  await act(async () => checking);
  expect(result.current.checking).toBe(false);
  expect(result.current.status).toEqual(current);
  expect(result.current.message).toBeNull();
});

it("[UPD-031] 再起動後は前回より小さい番号の通知も反映する", async () => {
  const first = setup();
  act(() => first.notify({ ...NO_UPDATE, revision: 10 }));
  expect(first.result.current.status.revision).toBe(10);
  first.unmount();

  const second = setup();
  await act(async () => second.backend.simulateUpdate("0.4.0", { announce: true }));
  expect(second.result.current.status).toMatchObject({ revision: 1, available: { version: "0.4.0" } });
});
