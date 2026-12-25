// アプリ内更新: 新しい版の知らせ、ダウンロード、署名の確認。
// 配布元は模擬サーバー、署名はテストのたびに作る使い捨ての鍵（e2e/lib/update-fixture.mjs）。

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { after, before } from "node:test";
import { ROOT, test } from "../lib/app.mjs";
import { closeSettings, openSettings, saveSettings, sel, settingsCheck } from "../lib/ui.mjs";
import { createGate } from "../lib/mock-server.mjs";
import { createSigningKey, publishUpdate, testMldsa65Key } from "../lib/update-fixture.mjs";
import { byText } from "../lib/webdriver.mjs";

const NEW_VERSION = "99.0.0";
const bannerError = `${sel.updateBanner} [role="alert"]`;

let keysDir;
/** アプリが信頼する鍵と、信頼しない別の鍵 */
let trusted;
let untrusted;
before(() => {
  keysDir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-e2e-keys-"));
  trusted = createSigningKey(keysDir, "trusted");
  untrusted = createSigningKey(keysDir, "untrusted");
});
after(() => fs.rmSync(keysDir, { recursive: true, force: true }));

const AUTO_UPDATE = "新しいバージョンを自動でインストールする";
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** アプリが信頼する公開鍵を、アプリの設定（config.json）に足す */
function trustKey(ctx, key) {
  ctx.work.configure({
    ...JSON.parse(fs.readFileSync(ctx.work.file("config.json"), "utf8")),
    updatePubkey: key.pubkey,
    updateMldsa65Pubkey: testMldsa65Key().publicKey,
  });
}

/** 設定画面で「新しいバージョンを自動でインストールする」を切り替えて保存する */
async function setAutoUpdate(session, enabled) {
  await openSettings(session);
  const check = await session.$(settingsCheck(AUTO_UPDATE));
  if ((await check.isSelected()) !== enabled) await check.click();
  await saveSettings(session);
  await closeSettings(session);
}

const downloads = (ctx) => ctx.server.requestsTo("/update/files/").length;

/** デバッグ用のログの出来事（古い順） */
function debugEvents(ctx) {
  const logDir = path.join(ctx.work.dataDir, "logs");
  return fs
    .readdirSync(logDir)
    .filter((name) => /^kiroscribe-\d{8}\.log$/.test(name))
    .sort()
    // 改行で終わっていない最後の行は、アプリが書いている途中のことがあるので読まない
    .flatMap((name) => fs.readFileSync(path.join(logDir, name), "utf8").split("\n").slice(0, -1))
    .map((line) => JSON.parse(line));
}

/** サイドバーの知らせから更新を始める（確認には「はい」と答える） */
async function startUpdate(ctx, session) {
  ctx.work.answerDialogs({ confirm: true });
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`, { timeout: 30_000 });
  await session.click(`${sel.updateBanner} button`);
}

test("[UPD-004][UPD-007][UPD-015][UPD-020] 新しい版があると知らせが出て、［更新］でダウンロードと署名の確認まで進む", async (ctx) => {
  const update = publishUpdate(ctx.server, ctx.work.dir, { version: NEW_VERSION, signedBy: trusted, notes: "- 新しい機能" });
  trustKey(ctx, trusted);
  const session = await ctx.launch();

  // 起動の少しあとに自動で確認して、知らせを出す（確認するだけで、ダウンロードはまだしない）
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`, { timeout: 30_000 });
  assert.equal(ctx.server.requestsTo("/update/files/").length, 0);

  // 設定画面にも出て、変更点を読める
  await openSettings(session);
  await session.waitForText(sel.settingsDialog, `新しいバージョン ${NEW_VERSION} があります`);
  await session.click(`${sel.settingsDialog} details summary`);
  await session.waitForText(`${sel.settingsDialog} details`, "新しい機能");
  await session.click(`xpath://div[@aria-labelledby="settings-title"]//footer//button[normalize-space(.)="閉じる"]`);
  await session.waitGone(sel.settingsDialog);

  // 確認で「いいえ」なら何もしない
  ctx.work.answerDialogs({ confirm: false });
  await session.click(`${sel.updateBanner} button`);
  await session.waitUntil(() => ctx.work.dialogs().length === 1, { message: "更新の確認が出る" });
  assert.match(ctx.work.dialogs()[0].message, new RegExp(`Kiroscribe ${NEW_VERSION.replaceAll(".", "\\.")} に更新します`));
  assert.equal(ctx.work.dialogs()[0].kind, "info");
  assert.equal(ctx.server.requestsTo("/update/files/").length, 0);

  // 「はい」→ ダウンロードして、署名を確かめる。
  // このテストの更新ファイルは本物のインストーラではないので、署名の確認を通ったあと、インストールの段階で止まる
  // （署名が合わないときのメッセージ（下のテスト）とは別のメッセージになる）
  await startUpdate(ctx, session);
  const error = await session.waitForText(bannerError, "更新をインストールできませんでした", { timeout: 60_000 });
  assert.ok(!error.includes("署名"), error);
  assert.equal(ctx.app.isRunning(), true);
  // 中止したあとも、同じ更新をもう一度試せる
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`);
  const downloads = ctx.server.requestsTo("/update/files/");
  assert.equal(downloads.length, 1);
  assert.equal(downloads[0].path, `/update/files/${update.fileName}`);
});

test("[UPD-010][SEC-010] 信頼していない鍵で署名された更新は、ダウンロードしても適用しない", async (ctx) => {
  publishUpdate(ctx.server, ctx.work.dir, { version: NEW_VERSION, signedBy: untrusted });
  trustKey(ctx, trusted);
  const session = await ctx.launch();

  await startUpdate(ctx, session);
  await session.waitForText(bannerError, "ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました", {
    timeout: 60_000,
  });
  assert.equal(ctx.server.requestsTo("/update/files/").length, 1);
  assert.equal(ctx.app.isRunning(), true, "署名が合わないのにアプリが終了した");
  // 画面はそのまま使える
  await session.click(sel.newNote);
  await session.$(sel.title);
});

test("[UPD-006][UPD-042][SET-011] 更新を手動で確認できる: 最新なら「最新のバージョンです」、配布元に届かなければ理由が出る", async (ctx) => {
  const current = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8")).version;
  publishUpdate(ctx.server, ctx.work.dir, { version: current, signedBy: trusted });
  trustKey(ctx, trusted);
  const session = await ctx.launch();

  await openSettings(session);
  await session.waitForText(sel.settingsDialog, `Kiroscribe ${current}`);
  await session.click(byText("button", "更新を確認"));
  await session.waitForText(`${sel.settingsDialog} .about-status`, "最新のバージョンです");
  assert.equal(await session.exists(sel.updateBanner), false);

  // 配布元にリリースがない（404）
  ctx.server.update.manifest = null;
  await session.click(byText("button", "更新を確認"));
  await session.waitForText(`${sel.settingsDialog} .about-status`, "更新の情報を取得できませんでした");
});

test("[UPD-006][SET-074] モデルの一覧の取得の前後で［更新を確認］の位置が変わらず、取得が終わる前後のどちらに押しても確かめられる", async (ctx) => {
  const current = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8")).version;
  publishUpdate(ctx.server, ctx.work.dir, { version: current, signedBy: trusted });
  trustKey(ctx, trusted);
  const gate = createGate();
  ctx.server.modelsHold = gate.promise;
  const session = await ctx.launch();
  const checks = () => ctx.server.requestsTo("/update/latest.json").length;
  // 起動時の自動の確認を、押した操作による確認と数え分ける
  await session.waitUntil(() => checks() === 1, { message: "起動時の更新の確認が届く", timeout: 30_000 });

  await openSettings(session);
  const loading = 'xpath://p[normalize-space(.)="モデルの一覧を取得しています。"]';
  await session.waitUntil(async () => (await session.findAll(loading)).length === 3, {
    message: "文字起こし・議事録・会議の相棒の欄に、取得中の知らせが出る",
  });
  // モデルの一覧のほかに、開いた後で内容が変わる表示が出そろってから位置を測る
  await session.waitForText(sel.settingsDialog, `Kiroscribe ${current}`);
  await session.waitForText(sel.settingsDialog, "マイクの使用");
  await session.$(`${sel.settingsDialog} .index-status`);
  const button = `[...document.querySelectorAll(${JSON.stringify(`${sel.settingsDialog} button`)})]
    .find((e) => e.textContent.trim() === "更新を確認")`;
  /** スクロールの量によらない、本文の中の［更新を確認］の上端の位置 */
  const position = () => session.execute(`
    const button = ${button};
    return button.getBoundingClientRect().top + button.closest(".modal-body").scrollTop;
  `);
  const before = await position();
  const point = await session.execute(`
    const button = ${button};
    button.scrollIntoView({ block: "center" });
    const rect = button.getBoundingClientRect();
    return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
  `);
  const pressAndConfirm = async (count) => {
    await session.clickAt(point.x, point.y);
    await session.waitUntil(() => checks() === count, { message: "押した操作で更新を確認する" });
    await session.waitForText(`${sel.settingsDialog} .about-status`, "最新のバージョンです");
  };

  await pressAndConfirm(2);

  gate.open();
  await session.waitGone(loading);
  assert.equal(await position(), before);
  // 取得の終了の前に決めた座標を、終了の後に押す
  await pressAndConfirm(3);
});

test("[UPD-021][UPD-022][UPD-023][UPD-053][UPD-026][UPD-055] 自動インストールをオンにすると、ダウンロードして署名を確かめておき、ウィンドウを表示している間は待つ。［今すぐ更新］で進み、オフにすると待つのをやめる", async (ctx) => {
  publishUpdate(ctx.server, ctx.work.dir, { version: NEW_VERSION, signedBy: trusted });
  trustKey(ctx, trusted);
  const session = await ctx.launch();

  // 最初はオフ: 知らせるだけで、ダウンロードしない
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`, { timeout: 30_000 });
  await sleep(1_000);
  assert.equal(downloads(ctx), 0, "自動インストールがオフなのに、ダウンロードしている");

  // オンにして保存すると、利用者の操作なしでダウンロードして、署名を確かめておく
  await setAutoUpdate(session, true);
  const ready = await session.waitForText(sel.updateBanner, "準備ができました", { timeout: 60_000 });
  assert.match(ready.replace(/\s+/g, ""), new RegExp(`新しいバージョン${NEW_VERSION.replaceAll(".", "\\.")}の準備ができました。ウィンドウを閉じると更新します`));
  await session.$(`xpath://section[@aria-label="アプリの更新"]//button[normalize-space(.)="今すぐ更新"]`);
  assert.equal(downloads(ctx), 1);
  await openSettings(session);
  await session.waitForText(`${sel.settingsDialog} .about-status`, "の準備ができました。ウィンドウを閉じると更新します");
  await session.$(`xpath://div[@aria-labelledby="settings-title"]//button[normalize-space(.)="今すぐ更新"]`);
  await closeSettings(session);

  // メインウィンドウを表示している間は、自動では入れない（アプリは動き続け、準備ができたままになる）
  await sleep(2_000);
  assert.equal(ctx.app.isRunning(), true);
  assert.ok((await session.text(sel.updateBanner)).includes("準備ができました"));
  assert.equal(await session.exists(bannerError), false);

  // オフに戻すと、待つのをやめて、知らせるだけの表示に戻る
  await setAutoUpdate(session, false);
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`);
  await session.$(`xpath://section[@aria-label="アプリの更新"]//button[normalize-space(.)="更新"]`);
  // もう一度オンにすると、ダウンロードからやり直す
  await setAutoUpdate(session, true);
  await session.waitForText(sel.updateBanner, "準備ができました", { timeout: 60_000 });
  assert.equal(downloads(ctx), 2, "オフにしたときに、ダウンロード済みのファイルを捨てていない");

  // ［今すぐ更新］: 確認のあと、ダウンロードし直さずにインストールへ進む
  // （このテストの更新ファイルは本物のインストーラではないので、インストールの段階で止まる）
  ctx.work.answerDialogs({ confirm: true });
  await session.click(`xpath://section[@aria-label="アプリの更新"]//button[normalize-space(.)="今すぐ更新"]`);
  const error = await session.waitForText(bannerError, "更新をインストールできませんでした", { timeout: 60_000 });
  assert.ok(!error.includes("署名"), error);
  assert.equal(
    ctx.work.dialogs().at(-1).message,
    `Kiroscribe ${NEW_VERSION} に更新します。\nアプリを終了し、新しいバージョンで起動し直します。`,
  );
  assert.equal(downloads(ctx), 2, "［今すぐ更新］で、ダウンロードし直している");
  assert.equal(ctx.app.isRunning(), true);
});

/** 自動インストールをオンにして保存し、アプリを止める（次の起動から、オンで始まる） */
async function enableAutoUpdateAndStop(ctx) {
  const session = await ctx.launch();
  await setAutoUpdate(session, true);
  await ctx.stop();
}

test("[UPD-021][UPD-022][LOG-019] 自動インストールがオンで、ウィンドウを閉じているあいだは、ダウンロードと署名の確認のあと、インストールへ進む", async (ctx) => {
  trustKey(ctx, trusted);
  await enableAutoUpdateAndStop(ctx);
  publishUpdate(ctx.server, ctx.work.dir, { version: NEW_VERSION, signedBy: trusted });

  // ウィンドウを出さずに起動する（タスクトレイに常駐している状態）
  const session = await ctx.launch({ args: ["--autostart"] });
  assert.equal(await ctx.app.isMainVisible(), false);
  await session.waitUntil(() => downloads(ctx) === 1, { timeout: 60_000, message: "利用者の操作なしでダウンロードする" });
  // 署名の確認を通って、インストールへ進む。このテストの更新ファイルは本物のインストーラではないので、
  // インストールの段階で止まる（そのことは、アプリのログにだけ出る）
  await session.waitUntil(() => ctx.work.logs().includes("更新を自動でインストールできませんでした"), {
    timeout: 60_000,
    message: "ウィンドウを閉じているあいだに、インストールへ進む",
  });
  assert.equal(ctx.app.isRunning(), true);
  assert.equal(await ctx.app.isMainVisible(), false, "自動の更新のために、ウィンドウを出している");
  // update.installing は、ダウンロードと開始条件の確認のあと、インストーラを起動する直前に 1 回だけ書く
  await session.waitUntil(() => debugEvents(ctx).some((line) => line.event === "update.install_failed"), {
    message: "インストールの失敗がデバッグ用のログに出る",
  });
  const events = debugEvents(ctx);
  const installing = events.filter((line) => line.event === "update.installing");
  assert.equal(installing.length, 1, JSON.stringify(installing));
  assert.equal(installing[0].fields.auto, true);
  const at = events.indexOf(installing[0]);
  const ready = events.findIndex((line) => line.event === "update.auto_decision" && line.fields.reason === "ready");
  assert.ok(ready >= 0 && ready < at, "開始条件の確認のあとに書く");
  // このあとに続く更新の出来事は、インストーラの起動（Windows では app.exit を書く）と、その失敗だけ
  const next = events.slice(at + 1).find((line) => line.event === "app.exit" || line.event.startsWith("update."));
  assert.ok(["app.exit", "update.install_failed"].includes(next.event), `インストーラを起動する直前に書く: ${next.event}`);

  // ウィンドウを開くと、新しいバージョンの知らせ（「更新」ボタン）は残っていて、失敗の知らせは出ていない
  await ctx.launchSecondInstance();
  await session.waitUntil(() => ctx.app.isMainVisible(), { message: "メインウィンドウが表示される" });
  await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`);
  assert.equal(await session.exists(bannerError), false, "自動の更新の失敗を、画面に知らせている");
  await sleep(1_000);
  assert.equal(downloads(ctx), 1, "失敗したあと、すぐに自動で試し直している");
});

test("[UPD-027][SEC-010] 自動インストールがオンでも、信頼していない鍵で署名された更新は入れず、そのことは画面に知らせない", async (ctx) => {
  trustKey(ctx, trusted);
  await enableAutoUpdateAndStop(ctx);
  publishUpdate(ctx.server, ctx.work.dir, { version: NEW_VERSION, signedBy: untrusted });

  const session = await ctx.launch({ args: ["--autostart"] });
  await session.waitUntil(() => downloads(ctx) === 1, { timeout: 60_000, message: "ダウンロードする" });
  await session.waitUntil(() => ctx.work.logs().includes("更新をダウンロードできませんでした"), {
    timeout: 60_000,
    message: "署名の確認で止まる",
  });
  assert.ok(!ctx.work.logs().includes("更新を自動でインストールできませんでした"), "署名が合わないのに、インストールへ進んでいる");
  assert.equal(ctx.app.isRunning(), true);

  await ctx.launchSecondInstance();
  await session.waitUntil(() => ctx.app.isMainVisible(), { message: "メインウィンドウが表示される" });
  const banner = await session.waitForText(sel.updateBanner, `新しいバージョン ${NEW_VERSION} があります`);
  assert.ok(!banner.includes("準備ができました"), banner);
  assert.equal(await session.exists(bannerError), false, "署名が合わなかったことを、画面に知らせている");
});

test("[UPD-024][UPD-025][IPC-015] 自動で更新したあとは、ウィンドウを出さずに起動し、次にウィンドウを開いたときに 1 回だけ知らせる", async (ctx) => {
  const current = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8")).version;
  /** 「前のバージョンから自動で更新して、起動し直すところ」の状態にする（アプリを止めているあいだに） */
  const markAutoUpdated = () =>
    ctx.work.withDatabase((db) => {
      const marker = JSON.stringify({ from: "0.0.1", to: current, at: Date.now() });
      db.prepare("INSERT OR REPLACE INTO settings (key, value) VALUES ('update.autoRestart', ?)").run(marker);
    });
  /** ウィンドウを開く（もう一度起動すると、動いているほうのウィンドウが出る） */
  const showMain = async (session) => {
    await ctx.launchSecondInstance();
    await session.waitUntil(() => ctx.app.isMainVisible(), { message: "メインウィンドウが表示される" });
  };

  // いちど起動してデータベースを作る
  await ctx.launch();
  await ctx.stop();
  await markAutoUpdated();

  // 自動の更新のあとの起動: ふつうの起動（--autostart なし）でも、ウィンドウを出さない
  let session = await ctx.launch();
  assert.equal(await ctx.app.isMainVisible(), false, "自動の更新のあとなのに、ウィンドウを出している");
  assert.equal(await session.exists(sel.updatedNotice), false);

  // ウィンドウを開くと、更新したことを知らせる
  await showMain(session);
  await session.waitForText(sel.updatedNotice, `バージョン ${current} に更新しました`);
  // ［リリースノート］で、ヘルプがリリースノートのタブで開き、知らせは消える
  await session.click(`${sel.updatedNotice} button.link-button`);
  await session.waitUntil(
    async () => (await session.text(`${sel.helpDialog} [role="tab"][aria-selected="true"]`)).trim() === "リリースノート",
    { message: "ヘルプがリリースノートのタブで開く" },
  );
  await session.click(`${sel.helpDialog} button[aria-label="閉じる"]`);
  await session.waitGone(sel.helpDialog);
  await session.waitGone(sel.updatedNotice);

  // 2 回目以降は表示しない（ウィンドウを閉じて開き直しても、起動し直しても）
  ctx.work.closeWindow("main");
  await session.waitUntil(async () => !(await ctx.app.isMainVisible()), { message: "メインウィンドウが見えなくなる" });
  await showMain(session);
  await sleep(1_000);
  assert.equal(await session.exists(sel.updatedNotice), false, "知らせを 2 回出している");
  session = await ctx.relaunch();
  assert.equal(await ctx.app.isMainVisible(), true, "2 回目の起動は、ふつうにウィンドウを出す");
  await sleep(1_000);
  assert.equal(await session.exists(sel.updatedNotice), false);

  // もう一度、自動で更新したあとの状態にする: 知らせは × でも閉じられる
  await ctx.stop();
  await markAutoUpdated();
  session = await ctx.launch();
  await showMain(session);
  await session.waitForText(sel.updatedNotice, `バージョン ${current} に更新しました`);
  await session.click('button[aria-label="更新の知らせを閉じる"]');
  await session.waitGone(sel.updatedNotice);
});
