// 前の公開版の上に、今回の版のインストーラを重ねて入れるテスト（Windows だけ）。
//
// - 前の公開版は、GitHub の latest.json が指す版のインストーラ（製品のビルド。プレリリースは含まれない）。
// - 今回の版は、e2e/installer/build.mjs で作った新しい版のインストーラ（E2E テスト用のビルド）。
//
// 製品のビルドは WebDriver でつながらないので、起動はウィンドウの有無で確かめ、ノートと設定はアプリを止めてから
// データベースに直接入れる。E2E テスト用のビルドはデータを作業フォルダに置くので、重ねて入れたあとに
// データベースを作業フォルダへ写し、画面で確かめる。
//
// 製品のデータの場所（%APPDATA%\<識別子>）を使うので、テストの前からある PC では触らずに飛ばす（CI では失敗にする）。

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { after, before } from "node:test";
import { test } from "../lib/app.mjs";
import { noteTitles, openNote, openSettings, sel, settingsCheck } from "../lib/ui.mjs";
import { visibleWindows } from "../lib/uia.mjs";
import { BUILD_INFO } from "./build.mjs";
import { fileVersion, install, isAlive, kill, uninstall, waitFor } from "./windows.mjs";

const build = JSON.parse(fs.readFileSync(BUILD_INFO, "utf8"));
const NEW = build.new.version;

const LATEST_JSON = "https://github.com/s-tabana/kiroscribe/releases/latest/download/latest.json";
const IDENTIFIER = "dev.kiroscribe.desktop";
const DB_FILE = "kiroscribe.db";
const PRODUCT_DATA_DIR = path.join(process.env.APPDATA, IDENTIFIER);
const PRODUCT_LOCAL_DIR = path.join(process.env.LOCALAPPDATA, IDENTIFIER);
const PRODUCT_DB = path.join(PRODUCT_DATA_DIR, DB_FILE);

const NOTE = {
  id: randomUUID(),
  title: "前の公開版で書いたメモ",
  user_notes: "重ねて入れたあとも残っているはず",
  created_at: Date.now(),
  updated_at: Date.now(),
};
/** 既定（オン）と違う値にする。ほかの項目は、アプリが既定値で補う */
const SETTINGS = JSON.stringify({ autoRecordMeetings: false });

const hasProductData = fs.existsSync(PRODUCT_DATA_DIR);
const hadLocalDir = fs.existsSync(PRODUCT_LOCAL_DIR);
/** テストが作り、終わりに消すフォルダ */
const createdDirs = [];

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

before(async () => {
  // 前の実行の残りがあれば消してから始める
  await uninstall();
});
after(async () => {
  await uninstall().catch((error) => console.warn(`後片付けのアンインストールに失敗しました: ${error.message}`));
  // WebView2 のプロセスは少し遅れて終わるので、消せるまで試し直す
  for (const dir of createdDirs) fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 500 });
});

/** 公開のリリースのファイルを取得する。通信の失敗と HTTP 5xx のときだけ、2 秒おいて試し直す（合わせて 3 回まで） */
async function download(url) {
  let failure;
  for (let attempt = 1; attempt <= 3; attempt++) {
    if (attempt > 1) await sleep(2_000);
    let response;
    try {
      response = await fetch(url, { signal: AbortSignal.timeout(120_000) });
      if (response.ok) return Buffer.from(await response.arrayBuffer());
    } catch (error) {
      failure = error;
      continue;
    }
    failure = new Error(`HTTP ${response.status}`);
    if (response.status < 500) break;
  }
  throw new Error(`${url} を取得できません: ${failure.cause?.message ?? failure.message}`, { cause: failure });
}

/** 前の公開版（製品のビルド）を起動し、データベースができてメインウィンドウが出たら止める */
async function startAndStopPublished(exe) {
  const env = { ...process.env };
  delete env.KIROSCRIBE_E2E_DIR;
  const child = spawn(exe, [], { env, stdio: "ignore" });
  let spawnError;
  child.once("error", (error) => (spawnError = error));
  let seen = [];
  try {
    await waitFor(
      () => {
        if (spawnError) throw spawnError;
        assert.equal(child.exitCode, null, "前の公開版のアプリが終了した");
        if (!fs.existsSync(PRODUCT_DB)) return false;
        try {
          seen = visibleWindows(child.pid);
        } catch (error) {
          seen = error.message; // ウィンドウの部品がそろう途中では読めないことがあるので、次の回に読み直す
          return false;
        }
        // 起動の失敗のダイアログ（#32770）も題名が同じなので、除く
        return seen.some((window) => window.name === "Kiroscribe" && window.className !== "#32770");
      },
      { timeout: 90_000, interval: 1_000, message: "前の公開版のメインウィンドウが出て、データベースができる" },
    );
  } catch (error) {
    error.message += `\n見えているウィンドウ: ${JSON.stringify(seen)}`;
    throw error;
  } finally {
    if (child.pid) {
      kill(child.pid);
      await waitFor(() => !isAlive(child.pid), { timeout: 30_000, message: "前の公開版のアプリが終了する" });
      // ウェブビューのプロセスは少し遅れて終わる（app.mjs の stop と同じ）
      await sleep(1_500);
    }
  }
}

/** アプリを止めているあいだに、製品の場所のデータベースを開いて fn に渡す */
async function withProductDatabase(fn) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(PRODUCT_DB);
  try {
    return fn(db);
  } finally {
    db.close();
  }
}

/** テストが入れたノートと設定を読む */
const readData = (db) => ({
  note: { ...db.prepare("SELECT id, title, user_notes, created_at, updated_at FROM notes WHERE id = ?").get(NOTE.id) },
  settings: db.prepare("SELECT value FROM settings WHERE key = 'app'").get()?.value,
});

test(
  "[REL-009] 前の公開版の上に今回の版のインストーラを重ねて入れると、起動し、ノートと設定が残る",
  { timeout: 10 * 60_000, skip: hasProductData && !process.env.CI && `本物のデータに触れないため飛ばします（${PRODUCT_DATA_DIR} があります）` },
  async (ctx) => {
    assert.equal(hasProductData, false, `テストの前から ${PRODUCT_DATA_DIR} があるので、確かめられません`);
    createdDirs.push(PRODUCT_DATA_DIR);
    if (!hadLocalDir) createdDirs.push(PRODUCT_LOCAL_DIR);

    const latest = JSON.parse((await download(LATEST_JSON)).toString("utf8"));
    const url = latest.platforms["windows-x86_64"].url;
    // 失敗したときの材料（作業フォルダの直下のファイル）に含めないよう、下のフォルダに置く
    const setup = path.join(ctx.work.dir, "previous", path.basename(new URL(url).pathname));
    fs.mkdirSync(path.dirname(setup), { recursive: true });
    fs.writeFileSync(setup, await download(url));
    const previous = await install(setup);
    assert.equal(previous.displayVersion, latest.version);
    console.log(`前の公開版 ${previous.displayVersion} を入れました`);

    await startAndStopPublished(previous.exe);
    await withProductDatabase((db) => {
      db.prepare("INSERT INTO notes (id, title, user_notes, created_at, updated_at) VALUES (?, ?, ?, ?, ?)").run(
        NOTE.id,
        NOTE.title,
        NOTE.user_notes,
        NOTE.created_at,
        NOTE.updated_at,
      );
      db.prepare("INSERT OR REPLACE INTO settings (key, value) VALUES ('app', ?)").run(SETTINGS);
    });

    // 利用者がダウンロードした新しいインストーラを、アンインストールせずにそのまま実行したのと同じ
    const info = await install(build.new.installer);
    assert.equal(info.displayVersion, NEW);
    assert.equal(fileVersion(info.exe), NEW);
    assert.equal(info.installLocation, previous.installLocation);
    assert.deepEqual(await withProductDatabase(readData), { note: NOTE, settings: SETTINGS });

    fs.mkdirSync(ctx.work.dataDir, { recursive: true });
    for (const name of [DB_FILE, `${DB_FILE}-wal`, `${DB_FILE}-shm`]) {
      const source = path.join(PRODUCT_DATA_DIR, name);
      if (fs.existsSync(source)) fs.copyFileSync(source, path.join(ctx.work.dataDir, name));
    }
    const session = await ctx.launch({ binary: info.exe, args: [`--kiroscribe-e2e-dir=${ctx.work.dir}`] });
    await session.waitUntil(async () => (await noteTitles(session)).includes(NOTE.title), {
      message: "前の公開版で書いたノートが一覧に出る",
    });
    await openNote(session, NOTE.title);
    assert.equal(await (await session.$(sel.memo)).value(), NOTE.user_notes);
    await openSettings(session);
    await session.waitForText(sel.settingsDialog, `Kiroscribe ${NEW}`);
    const check = await session.$(settingsCheck("会議を検出したら自動で録音・文字起こしする"));
    assert.equal(await check.isSelected(), false, "変えた設定が、既定に戻っている");
  },
);
