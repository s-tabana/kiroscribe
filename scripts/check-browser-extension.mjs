#!/usr/bin/env node
// 拡張機能のソースが、製品の版と ID の決めごとに合っているかを確かめる。
// 署名した xpi があるときは、中のソースが同じであることも確かめる。

import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { inflateRawSync } from "node:zlib";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { UsageError, isMain, run } from "./lib/cli.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const SOURCE_FILES = ["manifest.json", "content-main.js", "content-isolated.js", "service-worker.js"];
export const SIGNED_XPI = "browser-extension/signed/kiroscribe-meeting-signals.xpi";

export function chromiumIdFromKey(key) {
  const der = Buffer.from(key, "base64");
  const digest = createHash("sha256").update(der).digest().subarray(0, 16);
  const alphabet = "abcdefghijklmnop";
  let id = "";
  for (const byte of digest) {
    id += alphabet[byte >> 4] + alphabet[byte & 0x0f];
  }
  return id;
}

/** リポジトリの拡張機能を確かめる。署名した xpi が無ければ signed は false */
export function checkBrowserExtension(root) {
  const problems = [];
  const extensionDir = join(root, "browser-extension");
  const manifestPath = join(extensionDir, "manifest.json");
  let manifest;
  try {
    manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  } catch (error) {
    throw new UsageError(`拡張機能のマニフェストを読めません: ${error.message}`);
  }
  const packageJson = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  if (manifest.version !== packageJson.version) {
    problems.push(`拡張機能の版（${manifest.version}）が package.json（${packageJson.version}）と違います`);
  }
  for (const name of SOURCE_FILES) {
    if (!existsSync(join(extensionDir, name))) problems.push(`${name} がありません`);
  }
  const id = manifest.browser_specific_settings?.gecko?.id;
  if (id !== "meeting-signals@kiroscribe.invalid") {
    problems.push("Firefox 系の拡張機能の ID が決まっていません");
  }
  if (typeof manifest.key !== "string" || manifest.key.length === 0) {
    problems.push("Chromium 系の拡張機能の key がありません");
  } else if (chromiumIdFromKey(manifest.key) !== "ldlikfibapfckllmljjnjomcjpjhiilh") {
    problems.push("Chromium 系の拡張機能の ID が key と合いません");
  }
  const required = manifest.browser_specific_settings?.gecko?.data_collection_permissions?.required;
  if (!Array.isArray(required) || required.length !== 1 || required[0] !== "browsingActivity") {
    problems.push("収集の宣言は browsingActivity だけにしてください");
  }

  const xpiPath = join(root, SIGNED_XPI);
  const signed = existsSync(xpiPath);
  if (signed) {
    const files = readZip(readFileSync(xpiPath));
    for (const name of SOURCE_FILES) {
      const packed = files.get(name);
      if (!packed) {
        problems.push(`署名した xpi に ${name} がありません`);
        continue;
      }
      const source = readFileSync(join(extensionDir, name));
      if (!packed.equals(source)) problems.push(`署名した xpi の ${name} がソースと違います`);
    }
  }
  return { problems, signed };
}

/** 署名以外のファイルを、ZIP のローカルヘッダから読む（ZIP64 は扱わない） */
export function readZip(bytes) {
  const files = new Map();
  let offset = 0;
  while (offset + 30 <= bytes.length) {
    if (bytes.readUInt32LE(offset) !== 0x04034b50) break;
    const method = bytes.readUInt16LE(offset + 8);
    const compressedSize = bytes.readUInt32LE(offset + 18);
    const nameLength = bytes.readUInt16LE(offset + 26);
    const extraLength = bytes.readUInt16LE(offset + 28);
    const nameStart = offset + 30;
    const dataStart = nameStart + nameLength + extraLength;
    const name = bytes.subarray(nameStart, nameStart + nameLength).toString("utf8");
    const compressed = bytes.subarray(dataStart, dataStart + compressedSize);
    let data;
    if (method === 0) data = Buffer.from(compressed);
    else if (method === 8) data = inflateRawSync(compressed);
    else throw new UsageError(`署名した xpi の圧縮（${method}）は読めません`);
    if (!name.startsWith("META-INF/")) files.set(name, data);
    offset = dataStart + compressedSize;
  }
  return files;
}

if (isMain(import.meta.url)) {
  run(() => {
    const root = join(HERE, "..");
    const { problems, signed } = checkBrowserExtension(root);
    if (problems.length > 0) throw new UsageError(problems.join("\n"));
    console.log(signed ? "拡張機能のソースと、署名した xpi は一致しています" : "拡張機能のソースを確かめました。署名した xpi はまだありません");
  });
}
