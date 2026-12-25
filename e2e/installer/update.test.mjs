// 本物のインストーラを使う、インストールと更新の通しのテスト（Windows だけ）。
//
// e2e/installer/build.mjs で作った 2 つのインストーラ（古い版・新しい版。どちらも E2E テスト用のビルド）を使う。
// 1. 古い版を、利用者と同じインストーラで入れる
// 2. 入れたアプリを起動し、アプリ内更新で新しい版（模擬サーバーから配る、本物のインストーラ）に更新する
// 3. アプリが終了 → インストーラが入れ替え → 起動し直す、を確かめる（起動し直したアプリは WebDriver の外で動くので、
//    アプリが作業フォルダに残す起動の記録 launches.log で確かめる）
// 4. もう一度起動して、データが残っていること・新しい版になっていることを、画面で確かめる
// インストーラを起動できない場合は、実行を拒否するフォルダをアプリの一時フォルダにして、ウィンドウとトレイの状態を確かめる
//
// テストは 1 つのインストール先を順に使うので、この順に 1 件ずつ走らせる（node:test は、同じファイルの中では順に走らせる）。

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { after, before } from "node:test";
import { isDeepStrictEqual } from "node:util";
import { appEnvironment, test } from "../lib/app.mjs";
import { createGate } from "../lib/mock-server.mjs";
import { createNote, noteTitles, openSettings, saveSettings, closeSettings, sel, settingsCheck } from "../lib/ui.mjs";
import { chooseMenuItem, clickTrayIcon, closeMenu, openMenu, pressButton, trayIcons, visibleWindows } from "../lib/uia.mjs";
import { createSigningKey, publishFile, signFile, signStatement, testMldsa65Key } from "../lib/update-fixture.mjs";
import { BUILD_INFO } from "./build.mjs";
import {
  autostartCommand,
  createExecuteDeniedFolder,
  fileVersion,
  install,
  installed,
  isAlive,
  kill,
  machineAutostartCommand,
  removeAutostartCommand,
  removeFolder,
  setAutostartCommand,
  nativeHostFiles,
  NATIVE_HOST_KEYS,
  registryDefault,
  rememberEntries,
  shortcuts,
  splitCommand,
  uninstall,
  waitFor,
} from "./windows.mjs";

const build = JSON.parse(fs.readFileSync(BUILD_INFO, "utf8"));
const OLD = build.old.version;
const NEW = build.new.version;
const UPDATE_TIMEOUT = 15 * 60_000;
const bannerError = `${sel.updateBanner} [role="alert"]`;
const TRAY_TOOLTIP = "Kiroscribe（会議の自動検出）";
const TRAY_OPEN = "Kiroscribe を開く";
// 追加の署名の公開鍵は、使い捨ての鍵に差し替える（E2E テスト用のビルドだけが読む）
const updateConfig = () => ({ updateMldsa65Pubkey: testMldsa65Key().publicKey });
// 自動の更新は起動の直後に進むので、WebDriver でつながる前にアプリが終了しないよう、最初の確認を少し遅らせる
const AUTO_UPDATE_OPTIONS = { timeout: UPDATE_TIMEOUT, config: { ...updateConfig(), timing: { updateFirstCheckMs: 10_000 } } };
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** アプリに作業フォルダを伝える引数。インストーラが起動し直したアプリにも引き継がれる（環境変数は引き継がれないことがある） */
const dirArg = (ctx) => `--kiroscribe-e2e-dir=${ctx.work.dir}`;

const sameFile = (a, b) => path.resolve(a).toLowerCase() === path.resolve(b).toLowerCase();

let keysDir;
let untrusted;
/** テストが始まったあとに、アプリのローカルデータの場所に増えたものを消す */
let cleanLocalData;
before(async () => {
  keysDir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-installer-keys-"));
  untrusted = createSigningKey(keysDir, "untrusted");
  // 前の実行の残りがあれば消してから始める
  await uninstall();
  cleanLocalData = rememberEntries(path.join(process.env.LOCALAPPDATA, "dev.kiroscribe.desktop"));
});
after(async () => {
  await uninstall().catch((error) => console.warn(`後片付けのアンインストールに失敗しました: ${error.message}`));
  fs.rmSync(keysDir, { recursive: true, force: true });
  cleanLocalData?.();
});

/** インストール済みの古い版を起動する */
async function launchInstalled(ctx, { args = [] } = {}) {
  const info = installed();
  assert.ok(info?.exe, "アプリがインストールされていません");
  return ctx.launch({ binary: info.exe, args: [...args, dirArg(ctx)] });
}

/** 新しい版のインストーラを、模擬サーバーから更新として配る（signature を省くと、ビルドのときの署名） */
function publishNewVersion(ctx, { signature } = {}) {
  publishFile(ctx.server, {
    version: NEW,
    fileName: path.basename(build.new.installer),
    bytes: fs.readFileSync(build.new.installer),
    signature: signature ?? fs.readFileSync(build.new.signature, "utf8").trim(),
    mldsa65: signStatement(build.new.installer, NEW),
    notes: "- 本物のインストーラでの更新",
  });
}

/** サイドバーの知らせから、手動で更新を始める（確認には「はい」と答える） */
async function startUpdate(ctx, session) {
  ctx.work.answerDialogs({ confirm: true });
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW} があります`, { timeout: 60_000 });
  await session.click(`${sel.updateBanner} button`);
}

/**
 * 更新のためにアプリが終了し、インストーラが新しい版を入れて、アプリを起動し直すまで待つ。
 * 起動し直したアプリの起動の記録を返す
 */
async function waitForUpdatedLaunch(ctx, { oldPid, launchesBefore }) {
  await waitFor(() => !isAlive(oldPid), { timeout: 5 * 60_000, message: `更新のために、古い版のアプリ（pid ${oldPid}）が終了する` });
  await waitFor(() => installed()?.displayVersion === NEW, {
    timeout: 5 * 60_000,
    message: `インストールの情報のバージョンが ${NEW} になる（いまは ${installed()?.displayVersion}）`,
  });
  return waitFor(() => ctx.work.launches().slice(launchesBefore).find((launch) => launch.version === NEW), {
    timeout: 3 * 60_000,
    message: `インストーラが、新しい版（${NEW}）のアプリを起動し直す`,
  });
}

test("[REL-001][REL-010][MTG-045][MTG-184] インストーラで入れると、アプリと機能の一覧・スタートメニューに出て、そのバージョンのアプリが起動する", { config: { registerNativeHost: true } }, async (ctx) => {
  // 管理者の権限を求めない作り（UAC の確認が出ない）: インストーラのマニフェストが asInvoker
  const manifest = /<requestedExecutionLevel\s+level=["']([A-Za-z]+)["']/.exec(fs.readFileSync(build.old.installer).toString("latin1"));
  assert.equal(manifest?.[1], "asInvoker", "インストーラが管理者の権限を求める作りになっている");

  const info = await install(build.old.installer);
  assert.equal(info.displayName, "Kiroscribe");
  assert.equal(info.displayVersion, OLD);
  assert.ok(info.exe && fs.existsSync(info.exe), `実行ファイルがありません: ${info.exe}`);
  assert.ok(sameFile(path.dirname(info.exe), path.join(process.env.LOCALAPPDATA, "Kiroscribe")), `利用者ごとの場所に入っていません: ${info.exe}`);
  assert.equal(fileVersion(info.exe), OLD);
  assert.ok(fs.existsSync(info.uninstaller), `アンインストーラがありません: ${info.uninstaller}`);
  assert.ok(fs.existsSync(shortcuts().startMenu), `スタートメニューのショートカットがありません: ${shortcuts().startMenu}`);
  const hostExe = path.join(info.installLocation, "browser-host", "kiroscribe-meeting-host.exe");
  const extensionManifest = path.join(info.installLocation, "browser-extension", "manifest.json");
  assert.ok(fs.existsSync(hostExe), "同梱のホストがありません");
  assert.ok(fs.statSync(hostExe).size > 0, "同梱のホストが空です");
  assert.ok(fs.existsSync(extensionManifest), "同梱の拡張機能がありません");
  assert.ok(fs.statSync(extensionManifest).size > 0, "同梱の拡張機能が空です");
  const signedXpi = path.join(info.installLocation, "browser-extension", "signed", "kiroscribe-meeting-signals.xpi");
  assert.ok(fs.existsSync(signedXpi), "同梱の署名した xpi がありません");
  assert.ok(fs.statSync(signedXpi).size > 0, "同梱の署名した xpi が空です");

  const session = await launchInstalled(ctx);
  await openSettings(session);
  await session.waitForText(sel.settingsDialog, `Kiroscribe ${OLD}`);
  const launch = ctx.work.launches().at(-1);
  assert.equal(launch.version, OLD);
  assert.ok(sameFile(launch.exe, info.exe), launch.exe);
  await waitFor(() => NATIVE_HOST_KEYS.every((key) => registryDefault(key)), { timeout: 30_000, message: "Native Messaging の 4 つのキーができる" });
  const host = nativeHostFiles();
  assert.ok(fs.existsSync(host.chromium), "Chromium 系のマニフェストがありません");
  assert.ok(fs.existsSync(host.firefox), "Firefox 系のマニフェストがありません");
});

/** 設定画面のチェックを切り替えて保存する */
async function setSettingsCheck(session, text, enabled) {
  await openSettings(session);
  const check = await session.$(settingsCheck(text));
  if ((await check.isSelected()) !== enabled) await check.click();
  await saveSettings(session);
  await closeSettings(session);
}

const LAUNCH_AT_LOGIN = "Windows の起動時に Kiroscribe を起動する";

test("[TRY-009][TRY-008] 設定に合わせて Windows の自動起動に登録・解除し、登録したとおりに起動するとトレイに常駐する", { config: { registerAutostart: true } }, async (ctx) => {
  const info = installed();
  removeAutostartCommand();

  // 起動すると、設定（最初はオン）に合わせて登録する。登録するのは、インストールした実行ファイルと --autostart
  const session = await launchInstalled(ctx);
  const command = await waitFor(() => autostartCommand(), { timeout: 30_000, message: "Windows の自動起動に登録される" });
  // 実行ファイルのパスは引用符で囲む（利用者のフォルダの名前に空白があっても取り違えない）
  assert.equal(command, `"${info.exe}" --autostart`);
  // 管理者として動いていても（CI はそう）、全ユーザー共通の場所には書かない
  assert.equal(machineAutostartCommand(), null, "全ユーザー共通の自動起動（HKLM）に登録した");

  // オフにして保存すると解除し、オンに戻すと登録し直す
  await setSettingsCheck(session, LAUNCH_AT_LOGIN, false);
  await waitFor(() => autostartCommand() === null, { timeout: 30_000, message: "自動起動の登録が消える" });
  await setSettingsCheck(session, LAUNCH_AT_LOGIN, true);
  await waitFor(() => autostartCommand() === command, { timeout: 30_000, message: "自動起動に登録し直される" });
  await ctx.stop();

  // 登録したとおりに起動する（Windows がサインインのときに行うのと同じ。作業フォルダだけは環境変数で渡す）
  const { file, args } = splitCommand(command, info.exe);
  const launchesBefore = ctx.work.launches().length;
  const child = spawn(file, args, { env: appEnvironment(ctx.work), stdio: "ignore", windowsHide: false });
  try {
    const launch = await waitFor(() => ctx.work.launches()[launchesBefore], {
      timeout: 60_000,
      message: "登録したコマンドでアプリが起動する",
    });
    assert.deepEqual(launch.args, ["--autostart"]);
    assert.equal(launch.mainShown, false, "Windows の起動時の自動起動で、ウィンドウを出した");
    assert.equal(launch.version, OLD);
    await new Promise((resolve) => setTimeout(resolve, 2_000));
    assert.ok(isAlive(launch.pid), "自動起動したアプリが、すぐに終了した（トレイに常駐していない）");
    kill(launch.pid);
  } finally {
    child.kill();
  }
});

test("[UPD-010][SEC-010] 本物のインストーラでも、信頼していない鍵で署名された更新は実行せず、入っている版はそのまま", { config: updateConfig() }, async (ctx) => {
  // 新しい版のインストーラに、アプリが信頼していない鍵で署名し直したものを配る
  const copy = path.join(ctx.work.dir, path.basename(build.new.installer));
  fs.copyFileSync(build.new.installer, copy);
  publishNewVersion(ctx, { signature: signFile(untrusted, copy, NEW) });

  const session = await launchInstalled(ctx);
  await startUpdate(ctx, session);
  await session.waitForText(bannerError, "ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました", {
    timeout: 5 * 60_000,
  });
  assert.equal(ctx.server.requestsTo("/update/files/").length, 1);
  assert.equal(ctx.app.isRunning(), true, "署名が合わないのに、アプリが終了した");
  assert.equal(installed()?.displayVersion, OLD, "署名が合わないのに、インストーラが動いた");
  assert.equal(fileVersion(installed().exe), OLD);
  assert.equal(ctx.work.launches().length, 1, "アプリが起動し直した");
});

/**
 * インストーラを起動できない状態を作って body を実行し、後片付けをする。
 * body に渡す launch でアプリを起動すると、アプリの TEMP・TMP はファイルの実行を拒否するフォルダになる。
 * 入っている版が古い版でなくなっていたら、後のテストのために入れ直す
 */
async function withBlockedInstaller(ctx, body) {
  const folder = createExecuteDeniedFolder();
  const launch = async (options) => {
    const { TEMP, TMP } = process.env;
    Object.assign(process.env, { TEMP: folder, TMP: folder });
    try {
      return await launchInstalled(ctx, options);
    } finally {
      Object.assign(process.env, { TEMP, TMP });
    }
  };
  await ctx.withCleanup(() => body(launch), [
    async () => {
      if (ctx.app) await ctx.stop();
    },
    () => removeFolder(folder),
    async () => {
      if (installed()?.displayVersion === OLD) return;
      await uninstall();
      await install(build.old.installer);
    },
  ]);
}

/** デバッグ用のログの記録（古い順） */
function debugEvents(ctx) {
  const logDir = path.join(ctx.work.dataDir, "logs");
  if (!fs.existsSync(logDir)) return [];
  return fs
    .readdirSync(logDir)
    .filter((name) => /^kiroscribe-\d{8}\.log$/.test(name))
    .sort()
    .map((name) => fs.readFileSync(path.join(logDir, name), "utf8"))
    .join("")
    .split("\n")
    .flatMap((line) => {
      try {
        return [JSON.parse(line)];
      } catch {
        return []; // 空の行と、アプリが書いている途中の行
      }
    });
}

/**
 * インストーラの起動の失敗がログに出るまで待ち、記録の内容と順序を確かめる。
 * Windows がアクセス拒否のダイアログを出すと、閉じるまで起動の処理が戻らないので、閉じる
 */
async function waitForInstallFailure(ctx, { pid, auto }) {
  let dialogShown = false;
  await waitFor(
    () => {
      const events = debugEvents(ctx);
      if (events.some((event) => event.event === "update.install_failed")) return true;
      // インストーラの起動は app.exit を書いた後なので、それまではダイアログを探さない
      // （画面を調べる間は、このプロセスの模擬サーバーがダウンロードに応答できない）
      if (!events.some((event) => event.event === "app.exit" && event.fields.reason === "update")) return false;
      const dialog = visibleWindows(pid).find((window) => window.className === "#32770");
      if (dialog) {
        dialogShown = true;
        console.log(`ダイアログを閉じます: ${JSON.stringify(dialog)}`);
        pressButton(pid, "OK");
      }
      return false;
    },
    { timeout: 3 * 60_000, message: "インストーラの起動の失敗がログに出る" },
  ).catch((error) => {
    // ログの項目にはパスなどが入るので、出来事の名前と終了の理由だけを付ける
    const names = debugEvents(ctx).map((event) => (event.event === "app.exit" ? `app.exit(${event.fields.reason})` : event.event));
    error.message +=
      `\nデバッグ用のログの出来事（${names.length} 件。最後の 30 件）: ${names.slice(-30).join(", ") || "なし"}` +
      `\nアプリ（pid ${pid}）: ${isAlive(pid) ? "動いている" : "終了した"}、アクセス拒否のダイアログ: ${dialogShown ? "出た" : "出ない"}`;
    throw error;
  });
  console.log(`アクセス拒否のダイアログ: ${dialogShown ? "出た" : "出ない"}`);

  const events = debugEvents(ctx);
  const log = events.map((event) => JSON.stringify(event)).join("\n");
  const exit = events.findIndex((event) => event.event === "app.exit" && event.fields.reason === "update");
  const failed = events.findIndex((event) => event.event === "update.install_failed");
  assert.ok(exit !== -1 && exit < failed, `app.exit の後に update.install_failed がありません:\n${log}`);
  assert.equal(events[failed].fields.auto, auto, log);
  assert.equal(events[failed].fields.osError, 5, log);
}

/**
 * トレイのアイコンの右クリックのメニューから「Kiroscribe を開く」を選び、メインウィンドウが表示されたら true。
 * 強制終了したアプリのアイコンが通知領域に残ることがあり、そのアイコンはメニューを出さない。
 * また、ほかのアプリのメニューが出ることもある（openMenu が閉じる）ので、「Kiroscribe を開く」があるメニューが出るまで繰り返す
 */
async function openFromTray(ctx, pid) {
  const deadline = Date.now() + 30_000;
  let found = false;
  while (!found && Date.now() < deadline) {
    try {
      if (clickTrayIcon(TRAY_TOOLTIP, "right")) {
        const menu = openMenu(pid);
        found = menu?.some((item) => item.name === TRAY_OPEN) ?? false;
        if (menu && !found) {
          console.warn(`「${TRAY_OPEN}」がないメニューを閉じます（項目は ${menu.length} 件）`);
          closeMenu();
        }
      }
    } catch (error) {
      // 残っていたアイコンは、カーソルを重ねると消えるので、操作の途中で見つからなくなることがある
      console.warn(`トレイのアイコンを操作できませんでした: ${error.message}`);
    }
    if (!found) await sleep(1_000);
  }
  if (!found || !chooseMenuItem(pid, TRAY_OPEN)) return false;
  return waitFor(() => ctx.app.isMainVisible(), { timeout: 15_000, message: "メインウィンドウが表示される" }).then(
    () => true,
    () => false,
  );
}

/** ウィンドウとトレイの結果を比べる。合わないときだけ通知領域を調べて、失敗の文に付ける */
function assertWindowAndTray(actual, expected) {
  if (isDeepStrictEqual(actual, expected)) return;
  let tray;
  try {
    tray = JSON.stringify(trayIcons(TRAY_TOOLTIP));
  } catch (error) {
    tray = `調べられません（${error.message}）`;
  }
  assert.deepEqual(actual, expected, `通知領域: ${tray}`);
}

/** アプリが動き続けていて、入っている版が古い版のままで、起動し直していないことを確かめる */
function assertStillRunningOldVersion(ctx, { pid, launches }) {
  assert.equal(ctx.app.isRunning(), true, "アプリが終了した");
  assert.equal(ctx.work.pid(), pid, "アプリのプロセスが変わった");
  assert.equal(installed()?.displayVersion, OLD);
  assert.equal(fileVersion(installed().exe), OLD);
  assert.equal(ctx.work.launches().length, launches, "アプリが起動し直した");
}

test("[UPD-045] インストーラを起動できないときは、理由を表示してメインウィンドウを出し、タスクトレイから開き直せる", { timeout: UPDATE_TIMEOUT, config: updateConfig() }, async (ctx) => {
  publishNewVersion(ctx);
  // メインウィンドウを閉じるまで、ダウンロードの応答を止めておく
  const download = createGate();
  let downloadRequested = false;
  const serve = ctx.server.server.listeners("request")[0];
  ctx.server.server.off("request", serve).on("request", async (req, res) => {
    if (req.url.startsWith("/update/files/")) {
      downloadRequested = true;
      await download.promise;
    }
    serve(req, res);
  });

  await withBlockedInstaller(ctx, async (launch) => {
    try {
      const session = await launch();
      const pid = ctx.work.pid();
      const launches = ctx.work.launches().length;
      await startUpdate(ctx, session);
      await waitFor(() => downloadRequested, { timeout: 60_000, message: "ダウンロードが始まる" });
      ctx.work.closeWindow("main");
      await session.waitUntil(async () => !(await ctx.app.isMainVisible()), { message: "メインウィンドウが隠れる" });
      download.open();

      await waitForInstallFailure(ctx, { pid, auto: false });
      // 画面の知らせは、アプリが失敗の後の処理を終えてから出る
      const reason = await session.waitForText(bannerError, "更新をインストールできませんでした", { timeout: 60_000 });
      assert.match(reason, /更新をインストールできませんでした: \S/);
      const mainShownAfterFailure = await ctx.app.isMainVisible();

      ctx.work.closeWindow("main");
      await session.waitUntil(async () => !(await ctx.app.isMainVisible()), { message: "メインウィンドウが隠れる" });
      const openedFromTray = await openFromTray(ctx, pid);

      assertStillRunningOldVersion(ctx, { pid, launches });
      assertWindowAndTray({ mainShownAfterFailure, openedFromTray }, { mainShownAfterFailure: true, openedFromTray: true });
    } finally {
      download.open();
    }
  });
});

test("[UPD-030] 自動インストールでインストーラを起動できないときは、ウィンドウを閉じたままにして、タスクトレイから開ける", AUTO_UPDATE_OPTIONS, async (ctx) => {
  await withBlockedInstaller(ctx, async (launch) => {
    // 自動インストールをオンにする（設定画面で）
    let session = await launchInstalled(ctx);
    await setSettingsCheck(session, "新しいバージョンを自動でインストールする", true);
    await ctx.stop();

    publishNewVersion(ctx);
    session = await launch({ args: ["--autostart"] });
    const pid = ctx.work.pid();
    const launches = ctx.work.launches().length;
    assert.equal(await ctx.app.isMainVisible(), false);

    await waitForInstallFailure(ctx, { pid, auto: true });
    await sleep(2_000);
    const mainShownAfterFailure = await ctx.app.isMainVisible();
    const openedFromTray = await openFromTray(ctx, pid);

    assertStillRunningOldVersion(ctx, { pid, launches });
    assertWindowAndTray({ mainShownAfterFailure, openedFromTray }, { mainShownAfterFailure: false, openedFromTray: true });
    await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW} があります`);
    assert.equal(await session.exists(bannerError), false, "自動の更新の失敗を、画面に知らせている");
  });
});

test("[UPD-012][UPD-013][UPD-029] ［更新］で、インストーラが新しい版を入れてアプリを起動し直し、ウィンドウを出す。データはそのまま残る", { timeout: UPDATE_TIMEOUT, config: updateConfig() }, async (ctx) => {
  const info = installed();
  // 利用者がデスクトップのショートカットを消していても、更新で作り直さない
  fs.rmSync(shortcuts().desktop, { force: true });

  // ノートを作っておく
  let session = await launchInstalled(ctx);
  await createNote(session, { title: "更新の前に書いたメモ", memo: "更新のあとも残っているはず" });
  await ctx.stop();

  // Windows の起動時の自動起動と同じく、ウィンドウを出さずに起動し、トレイから開いたのと同じようにウィンドウを出す
  // （もう一度起動すると、動いているほうのウィンドウが出る）
  publishNewVersion(ctx);
  const launchesBefore = ctx.work.launches().length;
  session = await launchInstalled(ctx, { args: ["--autostart"] });
  assert.equal(await ctx.app.isMainVisible(), false);
  await ctx.launchSecondInstance({ binary: info.exe, args: [dirArg(ctx)] });
  await session.waitUntil(() => ctx.app.isMainVisible(), { message: "メインウィンドウが表示される" });

  const oldPid = ctx.work.pid();
  await startUpdate(ctx, session);
  const relaunched = await waitForUpdatedLaunch(ctx, { oldPid, launchesBefore: launchesBefore + 1 });

  // 同じ場所の実行ファイルが入れ替わり、同じ引数で起動し直して、自動起動の引数が付いていても、
  // 更新できたことが分かるようウィンドウを出している
  assert.equal(fileVersion(info.exe), NEW);
  assert.ok(sameFile(relaunched.exe, info.exe), `別の場所のアプリが起動しました: ${relaunched.exe}`);
  assert.ok(relaunched.args.includes(dirArg(ctx)), `更新前の引数が引き継がれていません: ${JSON.stringify(relaunched.args)}`);
  assert.ok(relaunched.args.includes("--autostart"), `更新前の引数が引き継がれていません: ${JSON.stringify(relaunched.args)}`);
  assert.equal(relaunched.mainShown, true, "ボタンを押して更新したあとに、ウィンドウを出していない");
  assert.equal(ctx.server.requestsTo("/update/files/").length, 1);
  assert.equal(installed()?.installLocation, info.installLocation);
  assert.ok(fs.existsSync(shortcuts().startMenu), "更新で、スタートメニューのショートカットが消えた");
  assert.equal(fs.existsSync(shortcuts().desktop), false, "利用者が消したデスクトップのショートカットを、更新で作り直した");

  // 起動し直したアプリを止めて、もう一度起動する: 更新前のデータが残っていて、新しい版になっている
  await ctx.stop();
  session = await launchInstalled(ctx);
  assert.ok((await noteTitles(session)).includes("更新の前に書いたメモ"), "更新の前に書いたノートがない");
  await openSettings(session);
  await session.waitForText(sel.settingsDialog, `Kiroscribe ${NEW}`);
  // 配布元の最新版と同じになったので、更新の知らせは出ない
  await closeSettings(session);
  assert.equal(await session.exists(sel.updateBanner), false, "更新したのに、まだ更新の知らせが出ている");
});

test("[UPD-024][UPD-025][UPD-029] 自動インストールがオンなら、トレイにいるあいだにインストーラが新しい版を入れ、ウィンドウを出さずに起動し直す", AUTO_UPDATE_OPTIONS, async (ctx) => {
  // 古い版を入れ直す
  await uninstall();
  const info = await install(build.old.installer);
  assert.equal(info.displayVersion, OLD);

  // 自動インストールをオンにする（設定画面で）
  let session = await launchInstalled(ctx);
  await openSettings(session);
  const check = await session.$(settingsCheck("新しいバージョンを自動でインストールする"));
  if (!(await check.isSelected())) await check.click();
  await saveSettings(session);
  await closeSettings(session);
  await ctx.stop();

  // Windows の起動時と同じく、ウィンドウを出さずに（トレイに常駐して）起動する。何も操作しない
  publishNewVersion(ctx);
  const launchesBefore = ctx.work.launches().length;
  session = await launchInstalled(ctx, { args: ["--autostart"] });
  const oldPid = ctx.work.pid();
  assert.equal(await ctx.app.isMainVisible(), false);
  const relaunched = await waitForUpdatedLaunch(ctx, { oldPid, launchesBefore: launchesBefore + 1 });

  assert.equal(fileVersion(info.exe), NEW);
  assert.ok(relaunched.args.includes("--autostart"), JSON.stringify(relaunched.args));
  assert.equal(relaunched.mainShown, false, "自動の更新のあとに、ウィンドウを出した");

  // 次にウィンドウを開いたときに、更新したことを知らせる
  await ctx.stop();
  session = await launchInstalled(ctx);
  await session.waitForText(sel.updatedNotice, `バージョン ${NEW} に更新しました`);
});

test("[REL-009] 入っている版の上に新しいインストーラを実行すると、ノートと設定を残したまま新しい版になる", async (ctx) => {
  await uninstall();
  await install(build.old.installer);
  let session = await launchInstalled(ctx);
  await createNote(session, { title: "入れ直す前のメモ" });
  await ctx.stop();

  // 利用者がダウンロードした新しいインストーラを、そのまま実行したのと同じ
  const info = await install(build.new.installer);
  assert.equal(info.displayVersion, NEW);
  assert.equal(fileVersion(info.exe), NEW);
  session = await launchInstalled(ctx);
  assert.ok((await noteTitles(session)).includes("入れ直す前のメモ"), "入れ直す前に書いたノートがない");
  await openSettings(session);
  await session.waitForText(sel.settingsDialog, `Kiroscribe ${NEW}`);
});

test("[REL-011][REL-026][MTG-191][TRY-019] アンインストールすると、アプリ・一覧の情報・ショートカット・自動起動の登録が消え、アプリのデータは残る", { config: { registerNativeHost: true }, timeout: 240_000 }, async (ctx) => {
  const info = installed() ?? (await install(build.old.installer));
  const session = await launchInstalled(ctx);
  await openSettings(session);
  await session.waitForText(sel.settingsDialog, "Kiroscribe");
  await waitFor(() => NATIVE_HOST_KEYS.every((key) => registryDefault(key)), { timeout: 30_000, message: "Native Messaging の登録ができる" });
  await ctx.stop();
  // アプリが自動起動に登録した状態にしておく（TRY-009）
  setAutostartCommand(`${info.exe} --autostart`);
  const host = nativeHostFiles();
  fs.mkdirSync(path.dirname(host.signals), { recursive: true });
  // 本物の信号のファイルがある PC では、書き換えずに、そのファイルが残ることを確かめる
  const hadSignals = fs.existsSync(host.signals);
  if (!hadSignals) fs.writeFileSync(host.signals, "keep\n");
  const signals = fs.readFileSync(host.signals, "utf8");
  // 製品のデータの場所（%APPDATA%\<識別子>）に印を置き、アンインストールで消えないことを確かめる。
  // 本物のデータがある PC では、触らずに確かめを省く
  const dataDir = path.join(process.env.APPDATA, "dev.kiroscribe.desktop");
  const marker = path.join(dataDir, "kiroscribe-e2e-uninstall-check.txt");
  const checkData = !fs.existsSync(dataDir);
  if (checkData) {
    fs.mkdirSync(dataDir, { recursive: true });
    fs.writeFileSync(marker, "アンインストールで消えないこと");
  }
  try {
    await uninstall();
    assert.equal(installed(), null);
    assert.equal(fs.existsSync(info.exe), false, `実行ファイルが残っています: ${info.exe}`);
    assert.equal(fs.existsSync(shortcuts().startMenu), false, "スタートメニューのショートカットが残っています");
    assert.equal(fs.existsSync(shortcuts().desktop), false, "デスクトップのショートカットが残っています");
    assert.equal(autostartCommand(), null, "自動起動の登録が残っています（サインインのたびに、ないアプリを起動しようとする）");
    if (checkData) assert.ok(fs.existsSync(marker), "アンインストールで、アプリのデータが消えた");
    for (const key of NATIVE_HOST_KEYS) assert.equal(registryDefault(key), null, `登録が残っています: ${key}`);
    assert.equal(fs.existsSync(host.root), false, "写したホストが残っています");
    assert.equal(fs.readFileSync(host.signals, "utf8"), signals);
  } finally {
    if (checkData) fs.rmSync(dataDir, { recursive: true, force: true });
    if (!hadSignals) fs.rmSync(host.signals, { force: true });
  }
});
