// 拡張機能のソースを web-ext lint にかける。署名した xpi はソースではないので対象にしない。

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { EXTENSION_DIR, ROOT, redact } from "./harness.mjs";

function webExtBin() {
  return path.join(ROOT, "e2e/browser/node_modules/web-ext/bin/web-ext.js");
}

test("web-ext lint が拡張機能のソースを通す", () => {
  const bin = webExtBin();
  if (!fs.existsSync(bin)) throw new Error("web-ext がありません。e2e/browser で npm ci を実行してください");
  const result = spawnSync(
    process.execPath,
    [bin, "lint", "--source-dir", EXTENSION_DIR, "--ignore-files", "signed/**"],
    { cwd: ROOT, encoding: "utf8" },
  );
  if (result.status !== 0) {
    throw new Error(redact(`${result.stdout ?? ""}\n${result.stderr ?? ""}`).slice(-2_000));
  }
});
