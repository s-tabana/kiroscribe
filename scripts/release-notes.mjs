#!/usr/bin/env node
// 配布するコミットを main に取り込んだプルリクエストの本文を使う。
// PR の検査では GitHub Actions のイベントファイルから同じ節を読む。

import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";

const HEADING = "リリースノート";

export function extractReleaseNotes(body) {
  const lines = (body ?? "").split(/\r?\n/);
  let start;
  let end;
  let fence;
  for (const [index, line] of lines.entries()) {
    // 閉じる記号は開始と同じ種類で、開始以上の長さが必要。
    const marker = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if (fence) {
      if (marker && marker[1].startsWith(fence) && !marker[2].trim()) fence = undefined;
      continue;
    }
    if (marker && !(marker[1][0] === "`" && marker[2].includes("`"))) {
      fence = marker[1];
      continue;
    }
    const heading = /^ {0,3}##[ \t]+(.*)$/.exec(line);
    if (!heading) continue;
    if (start !== undefined) {
      end = index;
      break;
    }
    if (heading[1].trim() === HEADING) start = index + 1;
  }
  if (start === undefined) throw new UsageError("PR の本文に「## リリースノート」の節がありません");
  const notes = lines.slice(start, end).join("\n").trim();
  if (!notes) throw new UsageError("PR の「## リリースノート」の節に本文がありません");
  return notes;
}

export function checkPullRequest(pr, baseVersion, version) {
  if (pr.base.ref === "main" && version !== baseVersion) extractReleaseNotes(pr.body);
}

export function releaseNotesForCommit({ GITHUB_REPOSITORY: repo, GITHUB_SHA: sha }, execute = execFileSync) {
  const pages = JSON.parse(execute(
    "gh", ["api", `repos/${repo}/commits/${sha}/pulls`, "--paginate", "--slurp"],
    { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 },
  ));
  const merged = pages.flat().filter((pr) =>
    pr.base.repo.full_name === repo && pr.base.ref === "main" && pr.merged_at && pr.merge_commit_sha === sha
  );
  if (merged.length !== 1) {
    throw new UsageError(`配布するコミットを main に取り込んだ PR が ${merged.length} 件です。1 件に特定できません`);
  }
  return extractReleaseNotes(merged[0].body);
}

export function writeReleaseNotes(output, env, execute) {
  const notes = releaseNotesForCommit(env, execute);
  mkdirSync(dirname(output), { recursive: true });
  writeFileSync(output, notes);
}

function main(argv) {
  const usage = "node scripts/release-notes.mjs --check-pr | --output <ファイル>";
  const options = readOptions(argv, { "check-pr": { flag: true }, output: {} }, usage);
  if (options["check-pr"]) {
    const { pull_request: pr } = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, "utf8"));
    const base = execFileSync("git", ["show", `${pr.base.sha}:package.json`], { encoding: "utf8" });
    checkPullRequest(pr, JSON.parse(base).version, JSON.parse(readFileSync("package.json", "utf8")).version);
    return;
  }
  if (!options.output) throw new UsageError(`引数が足りません: --output\n使い方: ${usage}`);
  writeReleaseNotes(options.output, process.env);
}

if (isMain(import.meta.url)) await run(main);
