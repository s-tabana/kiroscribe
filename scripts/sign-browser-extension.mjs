#!/usr/bin/env node
// addons.mozilla.org で「自分で配る」（unlisted）の署名を受け、xpi を同梱の場所へ置く。
// 鍵は環境変数 WEB_EXT_API_KEY と WEB_EXT_API_SECRET から渡す。引数・出力・ログには出さない。

import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { UsageError, isMain, run } from "./lib/cli.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const SOURCE = join(ROOT, "browser-extension");
const DEST = join(SOURCE, "signed", "kiroscribe-meeting-signals.xpi");

export function scrub(text, secrets) {
  let out = text;
  for (const secret of secrets) {
    if (typeof secret === "string" && secret.length >= 4) out = out.split(secret).join("***");
  }
  return out;
}

export function signingEnvironment(env) {
  const key = env.WEB_EXT_API_KEY ?? "";
  const secret = env.WEB_EXT_API_SECRET ?? "";
  if (key.length === 0 || secret.length === 0) {
    throw new UsageError(
      "署名には環境変数 WEB_EXT_API_KEY（JWT の issuer）と WEB_EXT_API_SECRET（JWT の secret）が要ります。値はリポジトリに置かず、コマンドの引数にも書かないでください",
    );
  }
  return { key, secret };
}

function findWebExt() {
  const local = join(ROOT, "node_modules", ".bin", "web-ext");
  if (existsSync(local)) return local;
  return "web-ext";
}

export function signBrowserExtension(env = process.env) {
  const { key, secret } = signingEnvironment(env);
  const artifacts = mkdtempSync(join(tmpdir(), "kiroscribe-sign-"));
  const childEnv = { ...env, WEB_EXT_API_KEY: key, WEB_EXT_API_SECRET: secret };
  const args = [
    "sign",
    "--channel=unlisted",
    `--source-dir=${SOURCE}`,
    `--artifacts-dir=${artifacts}`,
    "--ignore-files=signed/**",
    "--no-config-discovery",
  ];
  return new Promise((resolve, reject) => {
    const child = spawn(findWebExt(), args, { cwd: ROOT, env: childEnv, shell: false });
    let output = "";
    const keep = (chunk) => {
      output += scrub(chunk.toString(), [key, secret]);
    };
    child.stdout.on("data", keep);
    child.stderr.on("data", keep);
    child.on("error", (error) => {
      rmSync(artifacts, { recursive: true, force: true });
      reject(new UsageError(error.code === "ENOENT" ? "web-ext がありません。Node.js の LTS で npm install --global web-ext を実行してください" : "web-ext を起動できませんでした"));
    });
    child.on("close", (code) => {
      try {
        if (code !== 0) throw new UsageError(`web-ext sign が終了コード ${code} で終わりました\n${output}`);
        const xpi = readdirSync(artifacts).find((name) => name.endsWith(".xpi"));
        if (!xpi) throw new UsageError("署名した xpi がありません");
        mkdirSync(dirname(DEST), { recursive: true });
        const tmp = `${DEST}.tmp`;
        try {
          writeFileSync(tmp, readFileSync(join(artifacts, xpi)));
          renameSync(tmp, DEST);
        } finally {
          rmSync(tmp, { force: true });
        }
        resolve("browser-extension/signed/kiroscribe-meeting-signals.xpi");
      } catch (error) {
        reject(error instanceof UsageError ? error : new UsageError("署名した xpi を置けませんでした"));
      } finally {
        rmSync(artifacts, { recursive: true, force: true });
      }
    });
  });
}

if (isMain(import.meta.url)) {
  run(async () => {
    const dest = await signBrowserExtension();
    console.log(`署名した xpi を置きました: ${dest}`);
  });
}
