import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { crc32, deflateRawSync } from "node:zlib";
import { dirname, join } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { checkBrowserExtension, chromiumIdFromKey, readZip, reportExtensionCheck, SIGNED_XPI } from "./check-browser-extension.mjs";
import { UsageError } from "./lib/cli.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

const KEY = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA1uI8Jb1bQPwVniAyDhDpRq9oaw7iQtjYf3j4mOUlPOh844OUQMQVMzoIESX8/Py4ygShi3NoKd916IZ6HdjU8dM10tl7xt0UMfckotTmBx/+xTPRfcwDsnwQvYkcGSV4WG5tBjfk311n6Fru+9aehuWk5/xjQEMVKg31j6N8IYXpepJIXAFz7GmXorZnkvOkC2hpxFbzmx0OKEos4ApHnsYF48RhNbvUZftRrNggS47SnV+JAcx7AH40JBYbmap8/aualzzX97Zc7aQGHtBEUMoNgUEH4I5MJoFVBGvvpFTF2Ke4/kl0RTldzTvIcBhfyzCJNLGkogtGYVKmB0T1sQIDAQAB";
const SOURCE_FILES = ["manifest.json", "content-main.js", "content-isolated.js", "service-worker.js"];
const dirs = [];

afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

test("拡張機能の版と ID がソースと合う", () => {
  const { problems, signed } = checkBrowserExtension(root);
  assert.equal(signed, true);
  assert.deepEqual(problems, []);
  assert.equal(chromiumIdFromKey(KEY), "ldlikfibapfckllmljjnjomcjpjhiilh");
});

test("署名で整形し直した manifest.json は、値が同じなら一致する", () => {
  const present = writeFixture();
  const entries = SOURCE_FILES.map((name) => fileEntry(present, name));
  const manifest = entries.find((entry) => entry.name === "manifest.json");
  const value = JSON.parse(manifest.data.toString("utf8"));
  const reversed = {};
  for (const key of Object.keys(value).reverse()) reversed[key] = value[key];
  manifest.data = Buffer.from(JSON.stringify(reversed, null, 2).replace("browsingActivity", "\\u0062rowsingActivity"));
  writeXpi(present, entries);
  const matched = checkBrowserExtension(present);
  assert.equal(matched.signed, true);
  assert.deepEqual(matched.problems, []);

  const changed = writeFixture();
  const changedEntries = SOURCE_FILES.map((name) => fileEntry(changed, name));
  const changedManifest = changedEntries.find((entry) => entry.name === "manifest.json");
  const changedValue = JSON.parse(changedManifest.data.toString("utf8"));
  changedValue.version = "9.9.9";
  changedManifest.data = Buffer.from(JSON.stringify(changedValue, null, 2));
  writeXpi(changed, changedEntries);
  const mismatch = checkBrowserExtension(changed);
  assert.ok(mismatch.problems.some((problem) => problem.includes("manifest.json")));
});

test("改行が CRLF のソースは、署名した xpi の LF とバイトが違う", () => {
  const dir = writeFixture();
  writeXpi(dir, SOURCE_FILES.map((name) => fileEntry(dir, name)));
  const js = join(dir, "browser-extension", "content-main.js");
  writeFileSync(js, readFileSync(js).toString("utf8").replace(/\n/g, "\r\n"));
  const once = checkBrowserExtension(dir);
  const twice = checkBrowserExtension(dir);
  assert.ok(once.problems.some((problem) => problem.includes("content-main.js")));
  assert.deepEqual(twice.problems, once.problems);
});

test("署名した xpi が無いときは、検査の入口が失敗する", () => {
  assert.throws(() => reportExtensionCheck({ problems: [], signed: false }), /署名した xpi がありません/);
  assert.equal(
    reportExtensionCheck({ problems: [], signed: true }),
    "拡張機能のソースと、署名した xpi は一致しています",
  );
});

test("署名した xpi の有無と中身の違いは、見本で確かめる", () => {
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

test("data descriptor の xpi でも、ソースと照合できる", () => {
  const present = writeFixture();
  const entries = SOURCE_FILES.map((name) => ({ ...fileEntry(present, name), method: 8 }));
  writeXpi(present, entries, { dataDescriptor: true });
  const xpi = readFileSync(join(present, SIGNED_XPI));
  assert.equal(xpi.readUInt16LE(6) & 0x08, 0x08);
  assert.equal(xpi.readUInt32LE(18), 0);
  assert.equal(xpi.readUInt32LE(22), 0);
  const matched = checkBrowserExtension(present);
  assert.equal(matched.signed, true);
  assert.deepEqual(matched.problems, []);

  const changed = writeFixture();
  const changedEntries = SOURCE_FILES.map((name) => ({ ...fileEntry(changed, name), method: 8 }));
  changedEntries.find((entry) => entry.name === "content-main.js").data = Buffer.from("changed\n");
  writeXpi(changed, changedEntries, { dataDescriptor: true });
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

function writeXpi(dir, entries, options) {
  const xpi = join(dir, SIGNED_XPI);
  mkdirSync(dirname(xpi), { recursive: true });
  writeFileSync(xpi, zip([...entries, { name: "META-INF/mozilla.sf", data: Buffer.from("not-a-key") }], options));
}

test("ZIP の中のソースを、署名のファイルを除いて読める", () => {
  const stored = zip([{ name: "manifest.json", data: Buffer.from("{\"version\":\"0.4.3\"}") }, { name: "META-INF/manifest.mf", data: Buffer.from("sig") }]);
  const files = readZip(stored);
  assert.equal(files.get("manifest.json").toString(), "{\"version\":\"0.4.3\"}");
  assert.equal(files.has("META-INF/manifest.mf"), false);
  assert.equal(stored.readUInt16LE(6) & 0x08, 0);
  assert.ok(stored.readUInt32LE(18) > 0);

  const deflated = zip([{ name: "content-main.js", data: Buffer.from("var n = 1;\n"), method: 8 }]);
  assert.equal(deflated.readUInt16LE(6) & 0x08, 0);
  assert.equal(readZip(deflated).get("content-main.js").toString(), "var n = 1;\n");
});

test("data descriptor の ZIP は、ローカルヘッダの大きさが 0 でも読める", () => {
  const data = Buffer.from("var n = 1;\n");
  const deflated = zip(
    [
      { name: "content-main.js", data, method: 8 },
      { name: "META-INF/mozilla.sf", data: Buffer.from("sig") },
    ],
    { dataDescriptor: true },
  );
  assert.equal(deflated.readUInt16LE(6) & 0x08, 0x08);
  assert.equal(deflated.readUInt32LE(18), 0);
  assert.equal(deflated.readUInt32LE(22), 0);
  assert.ok(deflated.includes(Buffer.from([0x50, 0x4b, 0x07, 0x08])));
  const files = readZip(deflated);
  assert.equal(files.get("content-main.js").toString(), "var n = 1;\n");
  assert.equal(files.has("META-INF/mozilla.sf"), false);

  const stored = zip([{ name: "manifest.json", data: Buffer.from("{\"a\":1}") }], { dataDescriptor: true });
  assert.equal(stored.readUInt32LE(18), 0);
  assert.equal(readZip(stored).get("manifest.json").toString(), "{\"a\":1}");
});

test("中央ディレクトリの無い ZIP は、検査のエラーにする", () => {
  const headerOnly = Buffer.alloc(30);
  headerOnly.writeUInt32LE(0x04034b50, 0);
  assert.throws(() => readZip(headerOnly), UsageError);
});

// 中央ディレクトリと終わりの記録まで書く。
// dataDescriptor では、ローカルヘッダの CRC と大きさを 0 にし、フラグ 0x8 を立て、データの直後に data descriptor を置く。
function zip(entries, options = {}) {
  const dataDescriptor = options.dataDescriptor === true;
  const locals = [];
  const centralParts = [];
  let offset = 0;
  for (const entry of entries) {
    const name = Buffer.from(entry.name);
    const method = entry.method ?? 0;
    const stored = method === 8 ? deflateRawSync(entry.data) : entry.data;
    const checksum = crc32(entry.data);
    const flags = dataDescriptor ? 0x0008 : 0;
    const header = Buffer.alloc(30);
    header.writeUInt32LE(0x04034b50, 0);
    header.writeUInt16LE(20, 4);
    header.writeUInt16LE(flags, 6);
    header.writeUInt16LE(method, 8);
    if (!dataDescriptor) {
      header.writeUInt32LE(checksum, 14);
      header.writeUInt32LE(stored.length, 18);
      header.writeUInt32LE(entry.data.length, 22);
    }
    header.writeUInt16LE(name.length, 26);
    const chunks = [header, name, stored];
    if (dataDescriptor) {
      const descriptor = Buffer.alloc(16);
      descriptor.writeUInt32LE(0x08074b50, 0);
      descriptor.writeUInt32LE(checksum, 4);
      descriptor.writeUInt32LE(stored.length, 8);
      descriptor.writeUInt32LE(entry.data.length, 12);
      chunks.push(descriptor);
    }
    const local = Buffer.concat(chunks);
    locals.push(local);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(flags, 8);
    central.writeUInt16LE(method, 10);
    central.writeUInt32LE(checksum, 16);
    central.writeUInt32LE(stored.length, 20);
    central.writeUInt32LE(entry.data.length, 24);
    central.writeUInt16LE(name.length, 28);
    central.writeUInt32LE(offset, 42);
    centralParts.push(central, name);
    offset += local.length;
  }
  const centralDirectory = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(centralDirectory.length, 12);
  eocd.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, centralDirectory, eocd]);
}
