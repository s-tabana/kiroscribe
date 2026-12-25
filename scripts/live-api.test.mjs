import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const workflow = readFileSync(new URL("../.github/workflows/live-api.yml", import.meta.url), "utf8")
  .replaceAll("\r\n", "\n");

test("[TRN-030] 本物の API のテストは、CI で週に 1 回、すべて流す", () => {
  const crons = [...workflow.matchAll(/^ *- cron: "([^"]*)"$/gm)].map(([, cron]) => cron);
  assert.equal(crons.length, 1);
  // 分と時が 1 つ、日と月は毎回、曜日が 1 つ
  assert.match(crons[0], /^\d+ \d+ \* \* [0-6]$/);
  assert.match(workflow, /^ *run: cargo test .*--test live_api .*-- .*--include-ignored/m);
});
