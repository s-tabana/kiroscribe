import assert from "node:assert/strict";
import { test } from "node:test";
import { UsageError } from "./lib/cli.mjs";
import { scrub, signingEnvironment } from "./sign-browser-extension.mjs";

test("署名の鍵が無いときは、値を出さずに止まる", () => {
  assert.throws(() => signingEnvironment({}), UsageError);
  const secret = "jwt-secret-value";
  const text = scrub(`失敗: ${secret} と issuer`, ["issuer-value", secret]);
  assert.equal(text.includes(secret), false);
  assert.equal(text.includes("***"), true);
});
