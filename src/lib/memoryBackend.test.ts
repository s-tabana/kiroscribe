import { describe, expect, it, vi } from "vitest";
import { createStreamController } from "../test/memoryBackendControls";
import { createMemoryBackend, type MemoryBackend } from "./memoryBackend";
import type { UpdateStatus } from "./types";

// 画面のテストが相手にする模擬のバックエンドが、本体（Rust 側）と同じ答えを返すことを確かめる。
// 本体そのもののテストではないので、仕様の ID は付けない（本体の側は、コマンドの層のテストで確かめる）。
describe("模擬のバックエンド: 録音の状態と、本体と同じエラー", () => {
  async function recording() {
    const backend = createMemoryBackend({ seed: true });
    await backend.setApiKey("openai", "sk-test");
    const [first, second] = await backend.listNotes();
    await backend.startRecording(first.id);
    return { backend, first, second };
  }

  it("仕上げ中に開始すると、仕上げ中であることを伝えるエラーになる（同じノートでも）", async () => {
    const { backend, first, second } = await recording();
    const stopping = backend.stopRecording();
    expect((await backend.getRecordingStatus()).state).toBe("finishing");

    const message = "前の録音の文字起こしを仕上げています。少し待ってから開始してください";
    await expect(backend.startRecording(second.id)).rejects.toBe(message);
    await expect(backend.startRecording(first.id)).rejects.toBe(message);

    await stopping;
    expect((await backend.startRecording(second.id)).state).toBe("recording");
  });

  it("別のノートで録音中に開始するとエラーになり、同じノートなら今の状態を返す", async () => {
    const { backend, first, second } = await recording();
    await expect(backend.startRecording(second.id)).rejects.toBe(
      "別のノートで録音中です。先にそちらの録音を停止してください",
    );
    // 録音中かどうかを先に確かめる（存在しないノートでも、同じエラーになる）
    await expect(backend.startRecording("no-such-note")).rejects.toBe(
      "別のノートで録音中です。先にそちらの録音を停止してください",
    );
    const again = await backend.startRecording(first.id);
    expect(again).toEqual(await backend.getRecordingStatus());
    expect(again.state).toBe("recording");
  });

  it("一時停止中の一時停止と、録音中の再開は、エラーにせず状態を変えない", async () => {
    const { backend } = await recording();
    const recordingStatus = await backend.resumeRecording();
    expect(recordingStatus.state).toBe("recording");

    const paused = await backend.pauseRecording();
    expect(paused.state).toBe("paused");
    expect(await backend.pauseRecording()).toEqual(paused);
  });

  it("録音していないとき（仕上げ中を含む）の一時停止・再開は「録音していません」になり、停止はエラーにしない", async () => {
    const { backend } = await recording();
    const stopping = backend.stopRecording();
    await expect(backend.pauseRecording()).rejects.toBe("録音していません");
    await expect(backend.resumeRecording()).rejects.toBe("録音していません");
    await stopping;

    await expect(backend.pauseRecording()).rejects.toBe("録音していません");
    await expect(backend.resumeRecording()).rejects.toBe("録音していません");
    expect((await backend.stopRecording()).state).toBe("idle");
  });

  it("存在しないノートやキーがないときの開始は、本体と同じ文のエラーになる", async () => {
    const backend = createMemoryBackend({ seed: true });
    const [first] = await backend.listNotes();
    await expect(backend.startRecording("no-such-note")).rejects.toBe("ノートが見つかりません: no-such-note");
    await expect(backend.startRecording(first.id)).rejects.toBe(
      "API キーが設定されていません（OpenAI）。設定画面から入力してください",
    );
  });
});

it("模擬の本体でも時計を進めたときに詳しい記録を24時間続ける", async () => {
  vi.useFakeTimers();
  try {
    const backend = createMemoryBackend();
    const day = 86_400_000;
    const until = (await backend.setDebugVerbose(true)).verboseUntil!;
    vi.setSystemTime(Date.now() + day);
    expect((await backend.getDebugLogStatus()).verboseUntil).toBe(until + day);
    vi.advanceTimersByTime(day - 1);
    expect((await backend.getDebugLogStatus()).verboseUntil).toBe(until + day);
    vi.advanceTimersByTime(1);
    expect((await backend.getDebugLogStatus()).verboseUntil).toBeNull();
  } finally {
    vi.useRealTimers();
  }
});

it("時計の変更後も、録音状態の取得と操作の応答と通知に同じ起点を使う", async () => {
  vi.useFakeTimers();
  try {
    const backend = createMemoryBackend({ seed: true });
    await backend.setApiKey("openai", "sk-test");
    const [{ id }] = await backend.listNotes();
    const start = Date.now();
    await backend.startRecording(id);
    vi.advanceTimersByTime(5_000);
    vi.setSystemTime(Date.now() + 600_000);
    const notify = vi.fn();
    backend.onRecordingStatus(notify);
    const status = await backend.getRecordingStatus();
    expect(status.runningSince).toBe(start + 600_000);
    expect(await backend.startRecording(id)).toEqual(status);
    expect(await backend.resumeRecording()).toEqual(status);
    expect(notify).toHaveBeenLastCalledWith(status);
    expect((await backend.pauseRecording()).elapsedMs).toBe(5_000);
  } finally {
    vi.useRealTimers();
  }
});

it("時計の変更後も、再表示と次の確認で単調時計の期限を使う", async () => {
  vi.useFakeTimers();
  try {
    const backend = createMemoryBackend();
    const deadline = Date.now() + 120_000;
    const popup = { kind: "confirmEnd" as const, noteId: "a", deadline, app: "Zoom", title: "会議" };
    backend.setPopup(popup);
    vi.advanceTimersByTime(5_000);
    vi.setSystemTime(Date.now() + 600_000);
    backend.setPopup(popup);
    expect(await backend.getRecordingCheckRemaining("a", deadline)).toBe(115_000);
    backend.setPopup({ ...popup, deadline: deadline + 5_000 });
    expect(await backend.getRecordingCheckRemaining("a", deadline + 5_000)).toBe(120_000);
  } finally {
    vi.useRealTimers();
  }
});

it("既定の更新のダウンロードは総量に達し、インストールすると版が上がる", async () => {
  const backend = createMemoryBackend({ version: "0.2.0" });
  const statuses: UpdateStatus[] = [];
  backend.onUpdateStatus((status) => statuses.push(status));
  backend.simulateUpdate("0.3.0", { announce: true });

  await backend.installUpdate();

  // インストール後は downloadedBytes と totalBytes が初めの値に戻るので、ダウンロード中の最後の状態を確かめる
  const last = statuses.filter((status) => status.phase === "downloading").at(-1)!;
  expect(last.totalBytes).toBeGreaterThan(0);
  expect(last.downloadedBytes).toBe(last.totalBytes);
  expect(await backend.getAppVersion()).toBe("0.3.0");
});

describe("模擬のバックエンド: 既定の更新のダウンロード中の中止", () => {
  async function updateWhileDownloading(
    start: (backend: MemoryBackend, noteId: string) => Promise<unknown>,
    options: Parameters<typeof createMemoryBackend>[0] = {},
  ) {
    const backend = createMemoryBackend({ ...options, seed: true, version: "0.2.0" });
    await backend.setApiKey("openai", "sk-test");
    await backend.setApiKey("anthropic", "sk-ant-test");
    const [{ id }] = await backend.listNotes();
    backend.simulateUpdate("0.3.0", { announce: true });
    let started: Promise<unknown> | undefined;
    backend.onUpdateStatus((status) => {
      if (status.phase === "downloading") started ??= start(backend, id);
    });
    const installed = backend.installUpdate();
    return { backend, installed, started: () => started };
  }

  it("録音を始めると中止し、版を変えない", async () => {
    const { backend, installed, started } = await updateWhileDownloading((target, id) => target.startRecording(id));

    await expect(installed).rejects.toBe("録音を停止してから更新してください");
    await started();
    expect(await backend.getAppVersion()).toBe("0.2.0");
  });

  it("AI の作成を始めると中止し、版を変えない", async () => {
    const stream = createStreamController();
    const { backend, installed, started } = await updateWhileDownloading(
      (target, id) => target.sendChatMessage(id, "決定事項は何ですか"),
      { stream: stream.handler },
    );

    await expect(installed).rejects.toBe("AI が議事録や回答を作成しています。終わってから更新してください");
    stream.finish();
    await started();
    expect(await backend.getAppVersion()).toBe("0.2.0");
  });
});
