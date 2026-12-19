import assert from "node:assert/strict";
import { test } from "node:test";
import { runStep } from "./windows-input.mjs";

test("マウス操作が時間切れになった段階と両方の出力を失敗の表示に残す", () => {
  const script = `
    console.log("sample output");
    console.error("LEFTDOWN");
    console.error("Drag 3/20");
    setInterval(() => {}, 1000);
  `;
  assert.throws(
    () => runStep(process.execPath, ["-e", script], process.env, 2000),
    (error) => {
      assert.match(error.message, /ETIMEDOUT/);
      assert.match(error.message, /LEFTDOWN\s+Drag 3\/20/);
      assert.match(error.message, /sample output/);
      return true;
    },
  );
});

test("処理の段階を記録しても、成功時の標準出力は JSON として読める", () => {
  const output = runStep(process.execPath, ["-e", 'console.error("GetWindowRect"); console.log("[10,20]")'], process.env, 5000);
  assert.deepEqual(JSON.parse(output), [10, 20]);
});
