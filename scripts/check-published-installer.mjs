#!/usr/bin/env node
// 同じ版のリリースが公開済みかを、署名と添付の前に確かめる。
//
// 使い方（release.yml が実行する）:
//   node scripts/check-published-installer.mjs --repo <owner/name> --tag v0.4.0 --installer <インストーラ>
//
// 同じ版の通常のリリースが公開済みで、インストーラの SHA-256 が同じなら `published=true` を、
// 公開済みの通常のリリースがなければ（無い・下書き・プレリリース）`published=false` をステップの出力に書く。
// 公開済みでインストーラが違うか無い場合と、状態を取得できない場合は、失敗にする。

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";

const USAGE = "node scripts/check-published-installer.mjs --repo <owner/name> --tag <タグ> --installer <インストーラ>";

const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");

const runGh = (args) => execFileSync("gh", args, { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });

function call(gh, args) {
  try {
    return gh(args);
  } catch (error) {
    throw new UsageError(`リリースの状態を取得できません: ${error.message}`);
  }
}

function parseReleases(text) {
  const isRelease = (release) =>
    typeof release?.tag_name === "string" &&
    typeof release.draft === "boolean" &&
    typeof release.prerelease === "boolean" &&
    Array.isArray(release.assets);
  let pages;
  try {
    pages = JSON.parse(text);
  } catch {
    pages = null;
  }
  if (!Array.isArray(pages) || !pages.every((page) => Array.isArray(page) && page.every(isRelease))) {
    throw new UsageError("リリースの一覧が、想定した形ではありません");
  }
  return pages.flat();
}

/** 公開済みの通常のリリースに、同じインストーラがあれば true。公開済みの通常のリリースがなければ false。 */
export function checkPublishedInstaller({ repo, tag, installer }, { gh = runGh } = {}) {
  // タグを指定した取得は、無い場合と失敗を終了コードで区別できないので、一覧から探す
  const releases = parseReleases(call(gh, ["api", `repos/${repo}/releases`, "--paginate", "--slurp"]));
  const published = releases.find((release) => release.tag_name === tag && !release.draft && !release.prerelease);
  if (!published) return false;

  const name = basename(installer);
  if (!published.assets.some((asset) => asset?.name === name)) {
    throw new UsageError(`公開済みの ${tag} に ${name} がありません。版を上げてリリースしてください`);
  }
  const dir = mkdtempSync(join(tmpdir(), "published-installer-"));
  try {
    call(gh, ["release", "download", tag, "--repo", repo, "--pattern", name, "--dir", dir]);
    if (sha256(join(dir, name)) !== sha256(installer)) {
      throw new UsageError(`公開済みの ${tag} のインストーラが、今回のビルドと違います。版を上げてリリースしてください`);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  return true;
}

export function main(argv, { gh, env = process.env, log = console.log } = {}) {
  const options = readOptions(
    argv,
    { repo: { required: true }, tag: { required: true }, installer: { required: true } },
    USAGE,
  );
  const published = checkPublishedInstaller(options, { gh });
  log(
    published
      ? `${options.tag} は同じインストーラで公開済みです。署名と添付は変えず、公開後の確認だけを行います`
      : `${options.tag} の公開済みの通常のリリースはありません。公開を続けます`,
  );
  if (env.GITHUB_OUTPUT) appendFileSync(env.GITHUB_OUTPUT, `published=${published}\n`);
}

if (isMain(import.meta.url)) await run(main);
