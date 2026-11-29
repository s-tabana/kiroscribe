import assert from "node:assert/strict";
import { deflateRawSync } from "node:zlib";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { checkBrowserExtension, chromiumIdFromKey, readZip } from "./check-browser-extension.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

test("拡張機能の版と ID がソースと合う", () => {
  const { problems, signed } = checkBrowserExtension(root);
  assert.deepEqual(problems, []);
  assert.equal(signed, false);
  assert.equal(chromiumIdFromKey("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA1uI8Jb1bQPwVniAyDhDpRq9oaw7iQtjYf3j4mOUlPOh844OUQMQVMzoIESX8/Py4ygShi3NoKd916IZ6HdjU8dM10tl7xt0UMfckotTmBx/+xTPRfcwDsnwQvYkcGSV4WG5tBjfk311n6Fru+9aehuWk5/xjQEMVKg31j6N8IYXpepJIXAFz7GmXorZnkvOkC2hpxFbzmx0OKEos4ApHnsYF48RhNbvUZftRrNggS47SnV+JAcx7AH40JBYbmap8/aualzzX97Zc7aQGHtBEUMoNgUEH4I5MJoFVBGvvpFTF2Ke4/kl0RTldzTvIcBhfyzCJNLGkogtGYVKmB0T1sQIDAQAB"), "ldlikfibapfckllmljjnjomcjpjhiilh");
});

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
