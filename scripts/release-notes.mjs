#!/usr/bin/env node
// 配布するコミットを main に取り込んだプルリクエストの本文を使う。
// PR の検査では GitHub Actions のイベントファイルから同じ節を読む。

import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";

const HEADING = "リリースノート";
const QUOTE = /^ {0,3}>[ \t]?/;
const FENCE = /^ {0,3}(`{3,}|~{3,})(.*)$/;

// コードとコメントを区別し、本文と同じ行番号で見出しの位置を記録する。
function parseBody(body) {
  const lines = body.replace(/^\uFEFF/, "").split(/\r\n?|\n/);
  const headings = [];
  let fence;
  let comment = false;
  let listIndent;
  let paragraph;
  for (const [index, raw] of lines.entries()) {
    // コード内ではコメントも見出しも解釈しない。
    if (fence) {
      const content = raw.replace(fence.prefix, "");
      if (raw.trim() && !fence.prefix.test(raw)) {
        throw new UsageError("リストや引用の中のコードブロックを閉じてください");
      }
      const marker = FENCE.exec(content);
      if (marker && marker[1].startsWith(fence.mark) && /^[ \t]*$/.test(marker[2])) fence = undefined;
      continue;
    }

    if (!comment && raw.trim()) {
      const indent = raw.match(/^[ \t]*/)[0].replaceAll("\t", "    ").length;
      if (indent < listIndent) listIndent = undefined;
      const item = /^ {0,3}(?:[-+*]|\d{1,9}[.)])[ \t]+/.exec(raw);
      if (item) listIndent = item[0].length;
      const prefix = QUOTE.test(raw) ? QUOTE : new RegExp(`^ {${listIndent ?? 0}}`);
      const content = item ? raw.slice(item[0].length) : raw.replace(prefix, "");
      const marker = FENCE.exec(content);
      if (marker && !(marker[1][0] === "`" && marker[2].includes("`"))) {
        fence = { mark: marker[1], prefix };
        paragraph = undefined;
        continue;
      }
      if (/^(?: {4}|\t)/.test(content) && paragraph === undefined) continue;
    }

    const inComment = comment;
    let line = "";
    let rest = raw;
    while (rest) {
      const token = comment ? "-->" : "<!--";
      const pos = rest.indexOf(token);
      if (!comment) line += pos < 0 ? rest : rest.slice(0, pos);
      if (pos < 0) break;
      comment = !comment;
      rest = rest.slice(pos + token.length);
    }
    if ((inComment && line.trim()) || (comment && line.trim()) ||
        (line !== raw && /^ {0,3}#{1,6}(?:[ \t]|$)/.test(line) && !/^ {0,3}#/.test(raw))) {
      throw new UsageError("複数行のコメントや見出しは、前後の文と行を分けてください");
    }
    lines[index] = line;
    if (!line.trim() || listIndent !== undefined || /^ {0,3}>/.test(line)) {
      paragraph = undefined;
      continue;
    }

    const heading = /^ {0,3}(#{1,6})(?:[ \t]+(.*)|$)/.exec(line);
    if (heading) {
      const title = (heading[2] ?? "").replace(/[ \t]+#+[ \t]*$/, "").trim();
      if (heading[1].length <= 2) {
        headings.push({ index, notes: heading[1] === "##" && title === HEADING });
      }
      paragraph = undefined;
    } else if (/^ {0,3}(?:=+|-+)[ \t]*$/.test(line)) {
      if (paragraph !== undefined) {
        if (line.includes("-") && lines[paragraph].trim() === HEADING && paragraph === index - 1) {
          throw new UsageError("リリースノートの見出しは「## リリースノート」と書いてください");
        }
        headings.push({ index: paragraph, notes: false });
      }
      paragraph = undefined;
    } else {
      paragraph ??= index;
    }
  }
  if (fence) throw new UsageError("リリースノートの範囲を確認するため、コードブロックを閉じてください");
  if (comment) throw new UsageError("PR の本文に閉じていない HTML コメントがあります");
  return { lines, headings };
}

export function extractReleaseNotes(body) {
  const { lines, headings } = parseBody(body ?? "");
  const start = headings.findIndex((heading) => heading.notes);
  if (start < 0) throw new UsageError("PR の本文に「## リリースノート」の節がありません");
  if (headings.slice(start + 1).some((heading) => heading.notes)) {
    throw new UsageError("PR の本文に「## リリースノート」の節が複数あります");
  }
  const notes = lines.slice(headings[start].index + 1, headings[start + 1]?.index).join("\n").trim();
  if (!notes) throw new UsageError("PR の「## リリースノート」の節に本文がありません");
  return notes;
}

export function checkPullRequest(pr, baseVersion, version) {
  if (pr.base.ref === "main" && version !== baseVersion) return extractReleaseNotes(pr.body);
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
    const numbers = merged.map((pr) => `#${pr.number}`).join(", ");
    throw new UsageError(`配布するコミットを main に取り込んだ PR が ${merged.length} 件です。1 件に特定できません ${numbers}`.trim());
  }
  try {
    return extractReleaseNotes(merged[0].body);
  } catch (error) {
    if (!(error instanceof UsageError)) throw error;
    throw new UsageError(`PR #${merged[0].number} のリリースノートを確認してください。${error.message}`);
  }
}

export function writeReleaseNotes(output, env, execute) {
  const notes = releaseNotesForCommit(env, execute);
  mkdirSync(dirname(output), { recursive: true });
  writeFileSync(output, notes);
}

function main(argv) {
  const usage = "node scripts/release-notes.mjs --check-pr | --preview | --output <ファイル>";
  const options = readOptions(argv, { "check-pr": { flag: true }, preview: { flag: true }, output: {} }, usage);
  if (options.preview) {
    console.log(extractReleaseNotes(readFileSync(0, "utf8")));
    return;
  }
  if (options["check-pr"]) {
    const { pull_request: pr } = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, "utf8"));
    if (pr.base.ref !== "main") return;
    const base = execFileSync("git", ["show", "HEAD^1:package.json"], { encoding: "utf8" });
    const notes = checkPullRequest(pr, JSON.parse(base).version, JSON.parse(readFileSync("package.json", "utf8")).version);
    if (notes && process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, notes);
    return;
  }
  if (!options.output) throw new UsageError(`引数が足りません: --output\n使い方: ${usage}`);
  writeReleaseNotes(options.output, process.env);
}

if (isMain(import.meta.url)) await run(main);
