// 会議の自動検出を、製品と同じ仕組み（Windows が記録するマイクの使用状況と、拡張機能の信号のファイル）で確かめる
// （Windows だけ。デスクトップの会議は、CI の仮想のオーディオケーブルを使う。e2e/lib/audio-device.mjs）。
//
// ほかのテストは meeting.txt で会議中かどうかを決めるが、ここでは検出を模擬せず（config の realMeetingDetection）、
// - デスクトップの会議アプリ: マイクを開いたまま待つだけのプログラム（crates/core/examples/hold_mic.rs）を
//   「Zoom.exe」「Discord.exe」の名前で動かす
// - ブラウザの会議: 同梱のホストに、拡張機能と同じ形の通知を Native Messaging の形で渡す
// ことで、アプリがそれを読んで録音を始め・止めることを確かめる。
// 実際のサービス（Zoom などそのもの）がいつマイクを使うかは、ここでは確かめない（実機チェックリスト）。
// デスクトップの会議は、環境変数 KIROSCRIBE_E2E_REAL_AUDIO=1 のときだけ走る。
// ブラウザの会議は、Windows でホストがあるときに走る。マイクが無いときは模擬の音声で開始と停止を確かめ、
// 本物の音声のジョブでは audio を null にして、デバイスからの録音も一緒に確かめる。

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { ROOT, test } from "../lib/app.mjs";
import { noteTitles, sel } from "../lib/ui.mjs";

const REAL_AUDIO = process.platform === "win32" && process.env.KIROSCRIBE_E2E_REAL_AUDIO === "1";
const skip = !REAL_AUDIO && "仮想のオーディオケーブルを入れた Windows でだけ走る（KIROSCRIBE_E2E_REAL_AUDIO=1）";
const HOLD_MIC = path.join(ROOT, "target", "debug", "examples", "hold_mic.exe");
const HOST = [
  path.join(ROOT, "target", "release", "kiroscribe-meeting-host.exe"),
  path.join(ROOT, "src-tauri", "resources", "meeting", "browser-host", "kiroscribe-meeting-host.exe"),
].find((file) => fs.existsSync(file));
/** 会議が見えなくなってから録音を止めるまでの猶予（このテストでの値。製品では 20 秒） */
const GRACE_MS = 3_000;
const options = {
  skip,
  timeout: 240_000,
  config: { audio: { mic: null, system: null }, realMeetingDetection: true, timing: { meetingEndGraceMs: GRACE_MS } },
};

/** 子プロセスを、その子孫ごと止める（終わるまで待つ） */
function killTree(child) {
  if (child.exitCode !== null) return Promise.resolve();
  return new Promise((resolve) => {
    const taskkill = spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore", windowsHide: true });
    taskkill.once("exit", resolve);
    taskkill.once("error", resolve);
  });
}

/** マイクを使うだけのプログラムを、会議アプリの実行ファイルの名前で動かす */
function startFakeApp(ctx, exeName) {
  assert.ok(fs.existsSync(HOLD_MIC), `${HOLD_MIC} がありません（cargo build -p kiroscribe-core --example hold_mic）`);
  const dir = path.join(ctx.work.dir, "apps", path.parse(exeName).name);
  fs.mkdirSync(dir, { recursive: true });
  const exe = path.join(dir, exeName);
  fs.copyFileSync(HOLD_MIC, exe);
  const log = fs.openSync(ctx.work.file(`${exeName}.log`), "a");
  const child = spawn(exe, ["120"], { stdio: ["ignore", log, log], windowsHide: true });
  fs.closeSync(log);
  return child;
}

/** 調べるための材料: Windows が記録しているマイクの使用状況（ConsentStore）と、マイクを使うプログラムの出力 */
function detectionDiagnostics(ctx) {
  const key = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\microphone";
  const registry = spawnSync("reg", ["query", key, "/s"], { encoding: "utf8", windowsHide: true }).stdout ?? "";
  const logs = fs
    .readdirSync(ctx.work.dir)
    .filter((name) => name.endsWith(".exe.log"))
    .map((name) => `--- ${name} ---\n${fs.readFileSync(ctx.work.file(name), "utf8")}`);
  return `--- マイクの使用状況（${key}） ---\n${registry.split("\n").slice(-60).join("\n")}\n${logs.join("\n")}`;
}

/** 会議が始まって、ポップアップとノートができ、録音が始まるまで待つ。できたノートのタイトルを返す */
async function waitForMeetingStart(ctx, session, label) {
  try {
    await ctx.app.popup({ timeout: 60_000 });
  } catch (error) {
    error.message += `\n${detectionDiagnostics(ctx)}`;
    throw error;
  }
  const started = await session.waitForText(sel.popup, "自動で録音・文字起こしを始めました");
  assert.ok(started.includes(label), started);
  await ctx.app.main();
  await session.waitUntil(async () => (await noteTitles(session)).some((t) => t.startsWith(`${label} `)), {
    message: `「${label} …」のノートができる`,
  });
  await session.$(`${sel.noteItems} [aria-label="録音中"]`);
  return (await noteTitles(session)).find((t) => t.startsWith(`${label} `));
}

/** 会議が終わって、自動で始めた録音が止まるまで待つ */
async function waitForMeetingEnd(ctx, session) {
  await ctx.app.popup({ timeout: 60_000 });
  await session.waitForText(sel.popup, "録音を停止しました", { timeout: 60_000 });
  await ctx.app.main();
  await session.waitUntil(async () => !(await session.exists(`${sel.noteItems} [aria-label="録音中"]`)), {
    message: "録音中の印が消える",
  });
}

for (const [exeName, label] of [
  ["Zoom.exe", "Zoom"],
  ["Discord.exe", "Discord"],
]) {
  test(`[MTG-055][MTG-020][MTG-060] デスクトップの会議アプリ（${exeName}）がマイクを使い始めると録音を始め、使い終わると止める`, options, async (ctx) => {
    const session = await ctx.launch();
    // メインウィンドウを閉じて（トレイに残して）おく
    ctx.work.closeWindow("main");
    await session.waitUntil(async () => !(await ctx.app.isMainVisible()), { message: "メインウィンドウが隠れる" });

    const app = startFakeApp(ctx, exeName);
    try {
      await waitForMeetingStart(ctx, session, label);
      // 自分自身（録音中の Kiroscribe）がマイクを使っていても、会議の判定には入れない（会議アプリが止まれば終わる）
    } finally {
      await killTree(app);
    }
    await waitForMeetingEnd(ctx, session);
  });
}

/** Native Messaging の 1 件（長さ 4 バイトと JSON）。 */
function nativeMessage(message) {
  const body = Buffer.from(JSON.stringify(message));
  const head = Buffer.alloc(4);
  head.writeUInt32LE(body.length);
  return Buffer.concat([head, body]);
}

test("[MTG-046][MTG-193][MTG-060] ホストに Google Meet のマイクの数を渡すと録音を始め、0 にすると止める", {
  skip: process.platform !== "win32" ? "Windows だけ" : !HOST && "同梱のホストがありません",
  timeout: 240_000,
  // 検出は製品と同じ。録音は、マイクがあるジョブだけ本物のデバイスを使う。
  config: REAL_AUDIO
    ? options.config
    : { realMeetingDetection: true, timing: { meetingEndGraceMs: GRACE_MS } },
}, async (ctx) => {
  const session = await ctx.launch();
  ctx.work.closeWindow("main");
  await session.waitUntil(async () => !(await ctx.app.isMainVisible()), { message: "メインウィンドウが隠れる" });

  const host = spawn(HOST, [], { stdio: ["pipe", "ignore", "pipe"], windowsHide: true });
  const mics = (micCount) => nativeMessage({
    kind: "mics",
    tabId: 1,
    frameId: 0,
    host: "meet.google.com",
    micCount,
    connectionCount: micCount,
  });
  try {
    host.stdin.write(nativeMessage({ kind: "hello", version: "0.4.3" }));
    host.stdin.write(mics(1));
    await waitForMeetingStart(ctx, session, "Google Meet");
    host.stdin.write(mics(0));
  } finally {
    host.stdin.end();
    await killTree(host);
  }
  await waitForMeetingEnd(ctx, session);
});
