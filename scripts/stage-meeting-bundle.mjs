#!/usr/bin/env node
// インストーラに入れるホストと拡張機能を、src-tauri/resources/meeting/ に揃える。

import { copyFileSync, existsSync, mkdirSync, rmSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { UsageError, isMain, run } from "./lib/cli.mjs";
import { SIGNED_XPI } from "./check-browser-extension.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");

export function stageMeetingBundle({ root = ROOT, hostExe, dest } = {}) {
  const source = hostExe ?? defaultHostExe(root);
  if (!existsSync(source)) {
    throw new UsageError("ホストの実行ファイルがありません。先に cargo build -p kiroscribe-meeting-host --release を実行してください");
  }
  const out = dest ?? join(root, "src-tauri", "resources", "meeting");
  rmSync(out, { recursive: true, force: true });
  const extensionOut = join(out, "browser-extension");
  const hostOut = join(out, "browser-host");
  mkdirSync(extensionOut, { recursive: true });
  mkdirSync(hostOut, { recursive: true });
  for (const name of ["manifest.json", "content-main.js", "content-isolated.js", "service-worker.js"]) {
    copyFileSync(join(root, "browser-extension", name), join(extensionOut, name));
  }
  const xpi = join(root, SIGNED_XPI);
  if (existsSync(xpi)) {
    mkdirSync(join(extensionOut, "signed"), { recursive: true });
    copyFileSync(xpi, join(extensionOut, "signed", "kiroscribe-meeting-signals.xpi"));
  }
  copyFileSync(source, join(hostOut, "kiroscribe-meeting-host.exe"));
  return out;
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
