import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { deflateRawSync } from "node:zlib";
import { dirname, join } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { checkBrowserExtension, chromiumIdFromKey, readZip, SIGNED_XPI } from "./check-browser-extension.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

const KEY = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA1uI8Jb1bQPwVniAyDhDpRq9oaw7iQtjYf3j4mOUlPOh844OUQMQVMzoIESX8/Py4ygShi3NoKd916IZ6HdjU8dM10tl7xt0UMfckotTmBx/+xTPRfcwDsnwQvYkcGSV4WG5tBjfk311n6Fru+9aehuWk5/xjQEMVKg31j6N8IYXpepJIXAFz7GmXorZnkvOkC2hpxFbzmx0OKEos4ApHnsYF48RhNbvUZftRrNggS47SnV+JAcx7AH40JBYbmap8/aualzzX97Zc7aQGHtBEUMoNgUEH4I5MJoFVBGvvpFTF2Ke4/kl0RTldzTvIcBhfyzCJNLGkogtGYVKmB0T1sQIDAQAB";
const SOURCE_FILES = ["manifest.json", "content-main.js", "content-isolated.js", "service-worker.js"];
const dirs = [];

afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

test("拡張機能の版と ID がソースと合う", () => {
  const { problems } = checkBrowserExtension(root);
  assert.deepEqual(problems, []);
  assert.equal(chromiumIdFromKey(KEY), "ldlikfibapfckllmljjnjomcjpjhiilh");
});

test("署名した xpi の有無は、見本だけで確かめる", () => {
  const absent = writeFixture();
  const without = checkBrowserExtension(absent);
  assert.equal(without.signed, false);
  assert.deepEqual(without.problems, []);

  const present = writeFixture();
  writeXpi(present, SOURCE_FILES.map((name) => fileEntry(present, name)));
  const matched = checkBrowserExtension(present);
  assert.equal(matched.signed, true);
  assert.deepEqual(matched.problems, []);

  const changed = writeFixture();
  const entries = SOURCE_FILES.map((name) => fileEntry(changed, name));
  entries.find((entry) => entry.name === "content-main.js").data = Buffer.from("changed\n");
  writeXpi(changed, entries);
  const mismatch = checkBrowserExtension(changed);
  assert.equal(mismatch.signed, true);
  assert.ok(mismatch.problems.some((problem) => problem.includes("content-main.js")));
});

function writeFixture() {
  const dir = mkdtempSync(join(tmpdir(), "kiroscribe-extension-"));
  dirs.push(dir);
  const extensionDir = join(dir, "browser-extension");
  mkdirSync(extensionDir);
  writeFileSync(join(dir, "package.json"), JSON.stringify({ version: "0.4.3" }));
  writeFileSync(
    join(extensionDir, "manifest.json"),
    JSON.stringify({
      version: "0.4.3",
      key: KEY,
      browser_specific_settings: {
        gecko: {
          id: "meeting-signals@kiroscribe.invalid",
          data_collection_permissions: { required: ["browsingActivity"] },
        },
      },
    }),
  );
  writeFileSync(join(extensionDir, "content-main.js"), "var n = 1;\n");
  writeFileSync(join(extensionDir, "content-isolated.js"), "iso\n");
  writeFileSync(join(extensionDir, "service-worker.js"), "sw\n");
  return dir;
}

function fileEntry(dir, name) {
  return { name, data: readFileSync(join(dir, "browser-extension", name)) };
}

function writeXpi(dir, entries) {
  const xpi = join(dir, SIGNED_XPI);
  mkdirSync(dirname(xpi), { recursive: true });
  writeFileSync(xpi, zip([...entries, { name: "META-INF/mozilla.sf", data: Buffer.from("not-a-key") }]));
}

test("ZIP の中のソースを、署名のファイルを除いて読める", () => {
  const stored = zip([{ name: "manifest.json", data: Buffer.from("{\"version\":\"0.4.3\"}") }, { name: "META-INF/manifest.mf", data: Buffer.from("sig") }]);
  const files = readZip(stored);
  assert.equal(files.get("manifest.json").toString(), "{\"version\":\"0.4.3\"}");
  assert.equal(files.has("META-INF/manifest.mf"), false);

  const deflated = zip([{ name: "content-main.js", data: Buffer.from("var n = 1;\n"), method: 8 }]);
  assert.equal(readZip(deflated).get("content-main.js").toString(), "var n = 1;\n");
});

function zip(entries) {
  const parts = [];
  for (const entry of entries) {
    const name = Buffer.from(entry.name);
    const method = entry.method ?? 0;
    const data = method === 8 ? deflateRawSync(entry.data) : entry.data;
    const header = Buffer.alloc(30);
    header.writeUInt32LE(0x04034b50, 0);
    header.writeUInt16LE(method, 8);
    header.writeUInt32LE(data.length, 18);
    header.writeUInt32LE(entry.data.length, 22);
    header.writeUInt16LE(name.length, 26);
    parts.push(header, name, data);
  }
  return Buffer.concat(parts);
}
