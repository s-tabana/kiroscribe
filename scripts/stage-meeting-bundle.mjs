#!/usr/bin/env node
// インストーラに入れるホストの実行ファイルを、src-tauri/resources/meeting/ に置く。
// 拡張機能のフォルダは、tauri.conf.json が browser-extension/ を直接同梱する。

import { copyFileSync, existsSync, mkdirSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { UsageError, isMain, run } from "./lib/cli.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");

export function stageMeetingBundle({ root = ROOT, hostExe, dest } = {}) {
  const source = hostExe ?? defaultHostExe(root);
  if (!existsSync(source)) {
    throw new UsageError("ホストの実行ファイルがありません。先に cargo build -p kiroscribe-meeting-host --release を実行してください");
  }
  const info = statSync(source);
  if (!info.isFile() || info.size === 0) {
    throw new UsageError("ホストの実行ファイルが空です。cargo build -p kiroscribe-meeting-host --release をやり直してください");
  }
  const hostOut = dest ?? join(root, "src-tauri", "resources", "meeting", "browser-host", "kiroscribe-meeting-host.exe");
  mkdirSync(dirname(hostOut), { recursive: true });
  copyFileSync(source, hostOut);
  return hostOut;
}

function defaultHostExe(root) {
  const release = join(root, "target", "release");
  const windows = join(release, "kiroscribe-meeting-host.exe");
  if (existsSync(windows)) return windows;
  return join(release, "kiroscribe-meeting-host");
}

if (isMain(import.meta.url)) {
  run(() => {
    stageMeetingBundle();
  });
}
