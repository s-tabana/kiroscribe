import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, test } from "node:test";
import { stageMeetingBundle } from "./stage-meeting-bundle.mjs";

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function tempDir() {
  const dir = mkdtempSync(join(tmpdir(), "kiroscribe-stage-"));
  dirs.push(dir);
  return dir;
}

test("空でないホストだけを、同梱の場所へ写す", () => {
  const dir = tempDir();
  const source = join(dir, "host.exe");
  const dest = join(dir, "out", "kiroscribe-meeting-host.exe");
  writeFileSync(source, "MZ");
  assert.equal(stageMeetingBundle({ hostExe: source, dest }), dest);
  assert.equal(readFileSync(dest).toString(), "MZ");
});

test("空のホストは写さない", () => {
  const dir = tempDir();
  const source = join(dir, "host.exe");
  const dest = join(dir, "out", "kiroscribe-meeting-host.exe");
  writeFileSync(source, "");
  assert.throws(() => stageMeetingBundle({ hostExe: source, dest }), /空です/);
  assert.equal(existsSync(dest), false);
});
