// ブラウザを起動しない、通知の読み方と後始末のテスト。

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { cleanupAll } from "../lib/driver-cleanup.mjs";
import {
  HOST_NAME,
  HOST_SOURCE,
  MEET_HOST,
  ROOM_MARKER,
  ROOT,
  TITLE_MARKER,
  disposeAll,
  encodeFrame,
  parseLog,
  removeWorkDir,
  signalProblems,
  startChromium,
} from "./harness.mjs";

const version = "0.5.1";

function meetingMessages() {
  return [
    { kind: "hello", version },
    { kind: "page-start", tabId: 3, frameId: 0, host: MEET_HOST },
    { kind: "mics", tabId: 3, frameId: 0, host: MEET_HOST, micCount: 1, connectionCount: 0 },
    { kind: "mics", tabId: 3, frameId: 0, host: MEET_HOST, micCount: 0, connectionCount: 0 },
    { kind: "tab-closed", tabId: 3, host: MEET_HOST },
  ];
}

test("改行で終わる通知だけを読み、書きかけの行は残す", () => {
  const text = `${JSON.stringify({ kind: "hello", version })}\n{"kind":"page-start"`;
  const parsed = parseLog(text);
  assert.equal(parsed.messages.length, 1);
  assert.equal(parsed.messages[0].kind, "hello");
  assert.deepEqual(parsed.problems, []);
});

test("hello、page-start、mics の 1 と 0、tab-closed が揃うと問題が無い", () => {
  const problems = signalProblems(meetingMessages(), { version, forbidden: [ROOM_MARKER, TITLE_MARKER] });
  assert.deepEqual(problems, []);
});

test("mics が無い記録は、11/30 の不具合と同じく不合格にする", () => {
  const messages = [
    { kind: "hello", version },
    { kind: "page-start", tabId: 3, frameId: 0, host: MEET_HOST },
  ];
  const problems = signalProblems(messages, { version, forbidden: [ROOM_MARKER, TITLE_MARKER] });
  assert.ok(problems.some((problem) => problem.includes("mics の 1")));
});

test("通知に URL やページの題が入ると不合格にする", () => {
  const messages = meetingMessages();
  messages[1].title = TITLE_MARKER;
  const problems = signalProblems(messages, { version, forbidden: [ROOM_MARKER, TITLE_MARKER] });
  assert.ok(problems.some((problem) => problem.includes("題")));
});

test("ホストの名前は、拡張機能の背景スクリプトと同じである", () => {
  const source = fs.readFileSync(path.join(ROOT, "browser-extension/service-worker.js"), "utf8");
  assert.ok(source.includes(HOST_NAME));
});

test("ホストは、届いた通知を 1 行ずつ書く", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-browser-e2e-"));
  const logPath = path.join(dir, "messages.jsonl");
  const child = spawn(process.execPath, [HOST_SOURCE], {
    env: { ...process.env, KIROSCRIBE_BROWSER_E2E_LOG: logPath },
    stdio: ["pipe", "ignore", "pipe"],
  });
  const stderr = [];
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => stderr.push(chunk));
  try {
    const first = encodeFrame({ kind: "hello", version });
    const second = encodeFrame({ kind: "page-start", tabId: 1, frameId: 0, host: MEET_HOST });
    const bytes = Buffer.concat([first, second]);
    child.stdin.write(bytes.subarray(0, 3));
    child.stdin.write(bytes.subarray(3));
    child.stdin.end();
    const code = await new Promise((resolve) => child.once("exit", resolve));
    assert.equal(code, 0, stderr.join(""));
    const parsed = parseLog(fs.readFileSync(logPath, "utf8"));
    assert.equal(parsed.messages.length, 2);
    assert.equal(parsed.messages[0].kind, "hello");
    assert.equal(parsed.messages[1].kind, "page-start");
  } finally {
    if (child.exitCode === null) child.kill("SIGKILL");
    removeWorkDir(dir);
  }
});

test("作業フォルダは、停止が失敗しても消える", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-browser-e2e-"));
  fs.writeFileSync(path.join(dir, "note.txt"), "x");
  let called = false;
  await disposeAll(dir, [
    async () => {
      called = true;
      throw new Error("停止に失敗しました");
    },
  ]);
  assert.equal(called, true);
  assert.equal(fs.existsSync(dir), false);
});

async function mockChromium(t, { pid, failClose = false } = {}) {
  const mkdtemp = fs.mkdtempSync;
  t.mock.method(fs, "mkdtempSync", (prefix) => mkdtemp(path.join(os.tmpdir(), path.basename(prefix))));
  const kill = t.mock.method(process, "kill", () => true);
  let connected = true;
  const browser = { isConnected: t.mock.fn(() => connected) };
  if (pid) browser.process = () => ({ pid });
  const close = t.mock.fn(async () => {
    if (failClose) throw new Error("終了失敗");
    connected = false;
  });
  const launchPersistentContext = t.mock.fn(async () => ({ browser: () => browser, on() {}, close }));
  const session = await startChromium({ launchPersistentContext });
  t.mock.method(globalThis, "setTimeout", (resolve) => queueMicrotask(resolve));
  t.after(cleanupAll);
  await session.open();
  const [, options] = launchPersistentContext.mock.calls[0].arguments;
  return { session, options, kill, close, browser };
}

async function interruptDuringDeletion(t, { session, kill, browser }) {
  const counts = () => [browser.isConnected.mock.callCount(), kill.mock.callCount()];
  let before;
  const remove = fs.rmSync;
  const deletion = t.mock.method(fs, "rmSync", (...args) => {
    before ??= counts();
    cleanupAll();
    remove(...args);
  });
  await session.dispose();
  assert.ok(deletion.mock.callCount() > 0);
  assert.deepEqual(counts(), before, "削除中の中断で停止処理を繰り返しました");
  return before;
}

test("Chromium の信号処理を無効にし、通常終了で閉じた後は中断処理を解除する", async (t) => {
  const chromium = await mockChromium(t);
  const { options, kill, close, browser } = chromium;
  assert.deepEqual(await interruptDuringDeletion(t, chromium), [1, 0]);
  assert.equal(options.handleSIGINT, false);
  assert.equal(options.handleSIGTERM, false);
  assert.equal(options.handleSIGHUP, false);
  assert.equal(close.mock.callCount(), 1);
  assert.equal(browser.isConnected.mock.callCount(), 1);
  assert.equal(browser.isConnected.mock.calls[0].result, false);
  assert.equal(kill.mock.callCount(), 0);
});

test("Chromium の中断処理は接続中のコンテキストを1回だけ閉じる", async (t) => {
  const { session, kill, close, browser } = await mockChromium(t);
  try {
    cleanupAll();
    cleanupAll();
    assert.equal(close.mock.callCount(), 1);
    assert.equal(browser.isConnected.mock.calls[0].result, true);
    assert.equal(browser.isConnected(), false);
  } finally {
    await session.dispose();
  }
  assert.equal(close.mock.callCount(), 1);
  assert.equal(kill.mock.callCount(), 0);
});

test("模擬 PID がある Chromium の終了失敗後、一時フォルダの削除中に中断しても再度停止しない", async (t) => {
  const chromium = await mockChromium(t, { pid: 8301, failClose: true });
  assert.deepEqual(await interruptDuringDeletion(t, chromium), [1, 1]);
  assert.deepEqual(chromium.kill.mock.calls.map((call) => call.arguments), [[8301, "SIGKILL"]]);
});

test("Chromium の終了後も模擬 PID が取得できる場合に信号を送らない", async (t) => {
  const chromium = await mockChromium(t, { pid: 8301 });
  assert.deepEqual(await interruptDuringDeletion(t, chromium), [1, 0]);
  assert.equal(chromium.browser.isConnected.mock.calls[0].result, false);
});

if (process.platform === "linux") {
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    test(`${signal} で Chromium の非同期の終了要求を待ち、同じ信号で終了する`, (t) => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), "interrupt-"));
      t.after(() => removeWorkDir(dir));
      const env = { ...process.env, TEST_DIR: dir, SIGNAL: signal };
      delete env.NODE_TEST_CONTEXT;
      const result = spawnSync(process.execPath, ["--input-type=module", "-e", `
        import fs from "node:fs";
        import path from "node:path";
        import { setImmediate } from "node:timers/promises";
        import { startChromium } from "./harness.mjs";
        const mkdtemp = fs.mkdtempSync;
        fs.mkdtempSync = (prefix) => mkdtemp(path.join(process.env.TEST_DIR, path.basename(prefix)));
        const session = await startChromium({
          launchPersistentContext: async () => ({
            browser: () => ({ isConnected: () => true }),
            on() {},
            async close() {
              fs.writeSync(1, "開始");
              await setImmediate();
              fs.writeSync(1, "終了要求");
              await setImmediate();
              fs.writeSync(1, "応答");
            },
          }),
        });
        await session.open();
        setInterval(() => {}, 1000);
        process.kill(process.pid, process.env.SIGNAL);
      `], { cwd: import.meta.dirname, env, encoding: "utf8", timeout: 5000, killSignal: "SIGKILL" });
      assert.equal(result.signal, signal, result.stderr);
      assert.equal(result.stdout, "開始終了要求応答");
    });
  }
}
