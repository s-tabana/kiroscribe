// 設定の「会議の自動検出」に、信号の源ごとの状態を出す。
// meeting.txt を空で置いて、この機械のマイクや Slack のログで表示が変わらないようにする。

import assert from "node:assert/strict";
import fs from "node:fs";
import { test } from "../lib/app.mjs";
import { closeSettings, openSettings, sel } from "../lib/ui.mjs";

const BROWSERS = ["Chrome", "Edge", "Brave", "Vivaldi", "Opera", "Arc", "Firefox", "Zen"];

test("[MTG-062][MTG-205][MTG-207][MTG-208][MTG-209] 設定の会議の自動検出に、信号の源ごとの状態を表示する", async (ctx) => {
  fs.writeFileSync(ctx.work.file("meeting.txt"), "");
  const session = await ctx.launch();
  await openSettings(session);
  await session.waitForText(sel.settingsDialog, "信号の源");
  const text = await session.text(sel.settingsDialog);
  for (const label of BROWSERS) {
    assert.ok(text.includes(label), `${label} の行がありません`);
  }
  assert.ok(text.includes("未接続"), text);
  assert.ok(text.includes("ログで検出中"), text);
  assert.ok(text.includes("会議の窓は無い"), text);
  assert.ok(text.includes("会議アプリはマイクを使っていません"), text);
  await session.$(`xpath://div[@role="dialog"][@aria-labelledby="settings-title"]//button[normalize-space(.)="拡張機能を入れる"]`);
  await closeSettings(session);
});
