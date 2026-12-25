// 会議の相棒の設定: オンとオフ、送るものと費用の表示、探すフォルダの追加と「中身を送らない」、資料の索引。

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { test } from "../lib/app.mjs";
import {
  barButton,
  closeSettings,
  createNote,
  openNote,
  openSettings,
  openTranscript,
  pressBarButton,
  saveSettings,
  sel,
  settingsCheck,
} from "../lib/ui.mjs";

const SECTION = '//div[@role="dialog"][@aria-labelledby="settings-title"]//section[@aria-labelledby="companion-title"]';
const companion = settingsCheck("録音中に、聞かれたことに答える資料を探す（会議の相棒）");
const button = (text) => `xpath:${SECTION}//button[normalize-space(.)="${text}"]`;
const indexStatus = `xpath:${SECTION}//p[contains(@class, "index-status")]`;
const row = (folder) => `xpath:${SECTION}//li[.//span[normalize-space(.)="${folder}"]]`;
const noContent = (folder) => `${row(folder)}//label[span[normalize-space(.)="中身を送らない"]]/input`;

test(
  "[CMP-036][CMP-077][IDX-001][IDX-037][IDX-034][IDX-011][IDX-103] 相棒は初期値でオン。フォルダを足すとその場で保存して索引に入れ、作り直せる。オフにして保存すると索引を空にする",
  async (ctx) => {
    const folder = path.join(ctx.work.dir, "共有資料");
    fs.mkdirSync(path.join(folder, "経理"), { recursive: true });
    fs.writeFileSync(path.join(folder, "経理", "経費精算の手順.txt"), "申請は月末まで");
    fs.writeFileSync(path.join(folder, "議事録.md"), "# 定例\n予算はＡ案");
    fs.writeFileSync(path.join(folder, "ツール.exe"), "入れない種類");
    const session = await ctx.launch();

    await openSettings(session);
    assert.equal(await (await session.$(companion)).isSelected(), true, "相棒は初期値でオン");
    const sends = await session.text(`xpath:${SECTION}//dl[@aria-label="会議の相棒が PC の外に送るもの"]`);
    assert.match(sends, /Anthropic（Claude）/);
    assert.match(sends, /1 時間の会議で最大 約 0\.03 ドル/);
    await session.waitForText(indexStatus, "索引に入っています: 0 件");

    // フォルダを選ぶダイアログ（本体が出す）で選んだフォルダを足す。「設定を保存」は押さない
    ctx.work.answerDialogs({ folderPath: folder });
    await session.click(button("フォルダを追加…"));
    await session.waitForText(row(folder), "2 件");
    await session.waitForText(indexStatus, "索引に入っています: 2 件");
    assert.ok(
      ctx.work.dialogs().some((dialog) => dialog.type === "folder" && dialog.answer === folder),
      "フォルダを選ぶダイアログを出した",
    );
    assert.equal(await (await session.$(noContent(folder))).isSelected(), false, "「中身を送らない」の初期値はオフ");
    await session.click(noContent(folder));
    await session.waitUntil(async () => (await session.$(noContent(folder))).isSelected(), {
      message: "「中身を送らない」がオンになる",
    });
    assert.ok(fs.existsSync(path.join(ctx.work.dataDir, "search-index.db")), "索引は search-index.db に保存する");

    // 閉じて開き直しても残っている（その場で保存している）
    await closeSettings(session);
    await openSettings(session);
    await session.waitForText(row(folder), "2 件");
    assert.equal(await (await session.$(noContent(folder))).isSelected(), true);

    // 作り直す
    fs.writeFileSync(path.join(folder, "出張.txt"), "宿泊の上限");
    await session.click(button("索引を作り直す"));
    await session.waitForText(row(folder), "3 件");
    await session.waitForText(indexStatus, "索引に入っています: 3 件");

    // 相棒をオフにして保存すると、索引を空にする。フォルダの一覧は残り、作り直しは押せない
    await session.click(companion);
    await saveSettings(session);
    await session.waitForText(indexStatus, "会議の相棒がオフのため、索引は作っていません");
    await session.waitForText(row(folder), "0 件");
    // 「オフ」と表示するのは、索引のファイルを消し終えてから
    for (const suffix of ["", "-wal", "-shm"]) {
      assert.equal(fs.existsSync(path.join(ctx.work.dataDir, `search-index.db${suffix}`)), false, `search-index.db${suffix} を消す`);
    }
    assert.equal(await (await session.$(button("索引を作り直す"))).isEnabled(), false);
    assert.equal(await (await session.$(sel.settingsDialog)).isDisplayed(), true);
  },
);

test("[IDX-016][IDX-120][IDX-121] 「Kiroscribe の過去のノート」は初期値でオン。送るものを表示し、「設定を保存」で保存する", async (ctx) => {
  const notes = settingsCheck("Kiroscribe の過去のノート");
  let session = await ctx.launch();
  await openSettings(session);
  assert.equal(await (await session.$(notes)).isSelected(), true, "初期値はオン");
  const sends = await session.text(`xpath:${SECTION}//dl[@aria-label="会議の相棒が PC の外に送るもの"]`);
  assert.match(sends, /過去のノートで見つかったノートの題名・作成日時と抜粋/);
  await session.click(notes);
  // 確認のダイアログは出さない
  assert.equal(ctx.work.dialogs().length, 0);
  await saveSettings(session);
  await closeSettings(session);

  session = await ctx.relaunch();
  await openSettings(session);
  assert.equal(await (await session.$(notes)).isSelected(), false, "起動し直しても残る");
});

test("[CMP-021][CMP-022][CMP-027][CMP-029][CMP-034][DAT-001][SEC-011][IPC-005] 録音中の発言の後に相棒の提案が出て、ノートを開き直しても残る", async (ctx) => {
  const question = "経費精算の手順を教えてください。";
  const past = "経費精算の手順";
  const passage = "申請は月末まで。";
  const selection = Promise.withResolvers();
  ctx.server.openai.text = (n) => n === 1 ? question : `模擬の文字起こし ${n}。`;
  ctx.server.anthropic.reply = (body) => body.max_tokens === 2_000
    ? { json: { requested: true, target: "経費精算", terms: ["経費精算", "申請", "手順"], period: "なし" } }
    : { json: { choice: 1, passage, clues: ["経費精算"] }, hold: selection.promise };

  let session = await ctx.launch();
  await createNote(session, { title: past, memo: passage });
  await createNote(session, { title: "相棒の動作確認", memo: "編集中のメモ" });
  await pressBarButton(session, "録音を開始");
  await session.waitForText(sel.recordingBar, "相棒 聞き取り中");
  try {
    await session.waitForText(".companion-searching", "調べています：経費精算", { timeout: 30_000 });
  } finally {
    selection.resolve();
  }
  const badge = ".transcript-list button.companion-found";
  await session.waitForText(badge, past);
  assert.equal(await session.execute(`
    return document.querySelector('.companion-found').previousElementSibling.querySelector('p:last-child').textContent;
  `), question);
  await session.waitForText(sel.recordingBar, "1 件");

  await session.click(badge);
  const detail = 'article[aria-label="相棒が見つけた情報"]';
  await session.waitForText(detail, "Kiroscribe の過去のノート");
  await session.waitForText(`${detail} mark`, passage);
  assert.equal(await (await session.$(badge)).attribute("aria-pressed"), "true");
  const back = 'xpath://article[@aria-label="相棒が見つけた情報"]//button[normalize-space(.)="ノートに戻る"]';
  await session.click(back);
  await session.waitGone(detail);
  assert.equal(await (await session.$(sel.memo)).value(), "編集中のメモ");

  await session.click(badge);
  await session.click('xpath://article[@aria-label="相棒が見つけた情報"]//button[normalize-space(.)="ノートを開く"]');
  await session.waitUntil(async () => (await (await session.$(sel.title)).value()) === past, { message: "資料のノートを開く" });
  await session.waitForText(sel.recordingBar, "別のノートで録音中");
  await session.waitForText(sel.recordingBar, "相棒 聞き取り中");
  await session.click(barButton("そのノートを開く"));
  await openTranscript(session);
  await session.waitForText(badge, past);
  await pressBarButton(session, "停止");
  await session.$(barButton("録音を再開"), { timeout: 30_000 });
  assert.equal(await session.exists(".companion-searching"), false);

  session = await ctx.relaunch();
  await openNote(session, "相棒の動作確認");
  await openTranscript(session);
  await session.click(badge);
  await session.waitForText(detail, question);
  assert.equal(ctx.server.messages.length, 2, "ノートを開き直しても API を再度呼ばない");
});

test("[IDX-020][IDX-065][IDX-029][IDX-026] ブラウザの履歴とブックマークは初期値でオフ。オンにしてプロファイルを選ぶと、ブックマークのページが資料になり、ブラウザで開ける", async (ctx) => {
  const url = "http://wiki.example.com/expense?id=1";
  const title = "経費の申請のページ";
  const userData = path.join(ctx.work.dir, "browser", "Google", "Chrome", "User Data");
  fs.mkdirSync(path.join(userData, "Default"), { recursive: true });
  fs.writeFileSync(
    path.join(userData, "Local State"),
    JSON.stringify({ profile: { info_cache: { Default: { name: "架空のプロファイル" } } } }),
  );
  const bookmarks = { version: 1, roots: { other: { type: "folder", name: "other", children: [{ type: "url", name: title, url }] } } };
  fs.writeFileSync(path.join(userData, "Default", "Bookmarks"), JSON.stringify(bookmarks));
  ctx.server.openai.text = (n) => n === 1 ? "経費の申請のページ、どこでしたっけ" : `模擬の文字起こし ${n}。`;
  ctx.server.anthropic.reply = (body) => body.max_tokens === 2_000
    ? { json: { requested: true, target: "経費の申請", terms: ["経費", "申請", "ページ"], period: "なし" } }
    : { json: { choice: 1, passage: title, clues: ["経費"] } };

  const browser = settingsCheck("ブラウザの履歴とブックマーク（Chrome・Edge）");
  const profile = settingsCheck("Chrome: 架空のプロファイル");
  const profiles = `xpath:${SECTION}//div[@role="group"][@aria-labelledby="browser-profiles-title"]`;
  let session = await ctx.launch();
  await openSettings(session);
  assert.equal(await (await session.$(browser)).isSelected(), false, "初期値はオフ");
  assert.equal(await session.exists('[aria-labelledby="browser-profiles-title"]'), false, "オンにするまで一覧を出さない");
  await session.click(browser);
  await session.waitForText(profiles, "探すプロファイルを選んでください。");
  await session.waitForText(profiles, "Edge: 見つかりません");
  assert.equal(await (await session.$(profile)).isSelected(), false, "どのプロファイルも選んでいない");
  await session.click(profile);
  await saveSettings(session);
  await closeSettings(session);

  session = await ctx.relaunch();
  await openSettings(session);
  assert.equal(await (await session.$(profile)).isSelected(), true, "起動し直しても残る");
  await closeSettings(session);

  await createNote(session, { title: "相棒の動作確認" });
  await pressBarButton(session, "録音を開始");
  await session.waitForText(sel.recordingBar, "相棒 聞き取り中");
  await openTranscript(session);
  const badge = ".transcript-list button.companion-found";
  await session.waitForText(badge, title, { timeout: 30_000 });
  await session.waitForText(badge, "ブラウザ（wiki.example.com）");
  await session.click(badge);
  await session.click('xpath://article[@aria-label="相棒が見つけた情報"]//button[normalize-space(.)="ブラウザで開く"]');
  await session.waitUntil(() => ctx.work.openedUrls().length === 1, { message: "既定のブラウザで開く" });
  assert.deepEqual(ctx.work.openedUrls(), [url]);
  await pressBarButton(session, "停止");
  await session.$(barButton("録音を再開"), { timeout: 30_000 });
});
