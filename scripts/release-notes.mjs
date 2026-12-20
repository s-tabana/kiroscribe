#!/usr/bin/env node
// 配布するコミットを main に取り込んだプルリクエストの本文を使う。
// PR の検査では GitHub Actions のイベントファイルから同じ節を読む。

import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { trimBlankLines } from "./lib/notes.mjs";

const HEADING = "リリースノート";
const QUOTE = /^ {0,3}>[ \t]?/;
const FENCE = /^ {0,3}(`{3,}|~{3,})(.*)$/;
const ITEM = /^ {0,3}(?:[-+*]|\d{1,9}[.)])(?:[ \t]+|$)/;
const RULE = /^ {0,3}(?:(?:\*[ \t]*){3,}|(?:_[ \t]*){3,}|(?:-[ \t]*){3,})$/;
const UNDERLINE = /^ {0,3}(?:=+|-+)[ \t]*$/;
const ATX = /^ {0,3}(#{1,6})(?:[ \t]+(.*)|$)/;
const DEFINITION = /^ {0,3}\[.+\]:/;
const HTML = /^ {0,3}<\/?[a-z][\w-]*(?:[ \t]|\/?>|$)/i;

function lineError(index, message) {
  return new UsageError(`${index + 1} 行目: ${message}`);
}

// 同じ長さのバッククォートが閉じるまで、コメントの記号も文字として扱う。
function stripComments(raw, index, comment) {
  let line = "";
  let start = 0;
  let ticks = 0;
  let markerInCode = false;
  for (const { 0: token, index: pos } of raw.matchAll(/`+|<!--|-->/g)) {
    if (comment !== undefined) {
      if (token === "-->") {
        comment = undefined;
        start = pos + token.length;
      }
    } else if (ticks) {
      if (token === "<!--") markerInCode = true;
      if (token[0] === "`" && token.length === ticks) {
        ticks = 0;
        markerInCode = false;
      }
    } else if (token[0] === "`") {
      if (raw[pos - 1] !== "\\") ticks = token.length;
    } else if (token === "<!--") {
      const before = raw.slice(start, pos);
      if (before.endsWith("\\") || before.includes("](") || DEFINITION.test(before)) {
        throw lineError(index, "コメントの記号はコードスパンに入れ、リンク先とは分けてください");
      }
      line += before;
      comment = index;
    }
  }
  if (markerInCode) throw lineError(index, "コメントの記号を含むコードスパンは同じ行で閉じてください");
  if (comment === undefined) line += raw.slice(start);
  return { line, comment };
}

// コードとコメントを区別し、本文と同じ行番号で見出しの位置を記録する。
function parseBody(body) {
  const lines = body.replace(/^\uFEFF/, "").split(/\r\n?|\n/);
  const headings = [];
  let fence;
  let comment;
  let htmlEnd;
  let afterBlock = false;
  let listIndent;
  let paragraph;
  for (const [index, raw] of lines.entries()) {
    // コード内ではコメントも見出しも解釈しない。
    if (fence) {
      const content = raw.replace(fence.prefix, "");
      if (raw.trim() && !fence.prefix.test(raw)) {
        throw lineError(index, "リストや引用の中のコードブロックを閉じてください");
      }
      const marker = FENCE.exec(content);
      if (marker && marker[1].startsWith(fence.mark) && /^[ \t]*$/.test(marker[2])) fence = undefined;
      continue;
    }

    if (comment !== undefined && listIndent !== undefined && ATX.test(raw) &&
        raw.search(/\S/) < listIndent) {
      throw lineError(index, "リスト内のコメントは見出しの前に閉じてください");
    }

    if (htmlEnd) {
      if (ATX.test(raw) || UNDERLINE.test(raw) || FENCE.test(raw)) {
        throw lineError(index, "HTML と見出しや区切り線の間に空行を入れてください");
      }
      if (htmlEnd.test(raw)) htmlEnd = undefined;
    }

    if (comment === undefined && raw.trim()) {
      const indent = raw.match(/^[ \t]*/)[0].replaceAll("\t", "    ").length;
      if (indent < listIndent) listIndent = undefined;
      const underline = paragraph !== undefined && UNDERLINE.test(raw);
      const item = RULE.test(raw) || underline ? null : ITEM.exec(raw);
      if (item) listIndent = item[0] === raw ? raw.trimEnd().length + 1 : item[0].length;
      const prefix = QUOTE.test(raw) ? QUOTE : new RegExp(`^ {${listIndent ?? 0}}`);
      const content = item ? raw.slice(item[0].length) : raw.replace(prefix, "");
      const marker = FENCE.exec(content);
      if (marker && !(marker[1][0] === "`" && marker[2].includes("`"))) {
        fence = { mark: marker[1], prefix, index };
        afterBlock = true;
        paragraph = undefined;
        continue;
      }
      if (/^(?: {4}|\t)/.test(content) && paragraph === undefined) {
        afterBlock = true;
        continue;
      }
    }

    const inComment = comment !== undefined;
    const stripped = stripComments(raw, index, comment);
    const line = stripped.line;
    comment = stripped.comment;
    if (((inComment || comment !== undefined) && line.trim()) ||
        (line !== raw && ATX.test(line) && !ATX.test(raw))) {
      throw lineError(index, "複数行のコメントや見出しは、前後の文と行を分けてください");
    }
    lines[index] = line;
    if (!line.trim()) {
      paragraph = undefined;
      afterBlock = false;
      continue;
    }

    // HTML ブロックは空行まで続く。pre などは空行を越えて終了タグまで続く。
    if (!htmlEnd && HTML.test(line) && !/^ {0,3}<\/(pre|script|style|textarea)>/i.test(line)) {
      const tag = /^ {0,3}<(pre|script|style|textarea)\b/i.exec(line)?.[1];
      htmlEnd = tag ? new RegExp(`</${tag}>`, "i") : /^\s*$/;
      if (htmlEnd.test(line)) htmlEnd = undefined;
    }
    // 項目や引用の続きは字下げを省くことがある。空行か見出しまで段落の開始を保留する。
    if (listIndent !== undefined || QUOTE.test(line)) {
      paragraph = undefined;
      afterBlock = true;
      continue;
    }

    const heading = ATX.exec(line);
    if (heading) {
      if (afterBlock && line.startsWith("  ")) {
        throw lineError(index, "リストの続きと区別するため、見出しを行頭に置いてください");
      }
      const title = (heading[2] ?? "").replace(/[ \t]+#+[ \t]*$/, "").trim();
      if (heading[1].length <= 2) {
        headings.push({ index, notes: heading[1] === "##" && title === HEADING });
      }
      paragraph = undefined;
      afterBlock = false;
    } else if (UNDERLINE.test(line)) {
      if (paragraph !== undefined) {
        if (line.includes("-") && lines[paragraph].trim() === HEADING && paragraph === index - 1) {
          throw lineError(paragraph, "リリースノートの見出しは「## リリースノート」と書いてください");
        }
        headings.push({ index: paragraph, notes: false });
      } else if (afterBlock) {
        const previous = lines[index - 1];
        if (!RULE.test(line) || RULE.test(previous) || !(ITEM.test(previous) || QUOTE.test(previous))) {
          throw lineError(index, "区切り線の前に空行を入れてください");
        }
      }
      afterBlock = paragraph === undefined;
      paragraph = undefined;
    } else if (afterBlock || RULE.test(line) || HTML.test(line) || line.includes("|") || DEFINITION.test(line)) {
      paragraph = undefined;
      afterBlock = true;
    } else {
      paragraph ??= index;
    }
  }
  if (fence) throw lineError(fence.index, "リリースノートの範囲を確認するため、コードブロックを閉じてください");
  if (comment !== undefined) throw lineError(comment, "PR の本文に閉じていない HTML コメントがあります");
  return { lines, headings };
}

export function extractReleaseNotes(body) {
  const { lines, headings } = parseBody(body ?? "");
  const start = headings.findIndex((heading) => heading.notes);
  if (start < 0) throw new UsageError("PR の本文に「## リリースノート」の節がありません");
  if (headings.slice(start + 1).some((heading) => heading.notes)) {
    throw new UsageError("PR の本文に「## リリースノート」の節が複数あります");
  }
  const notes = trimBlankLines(lines.slice(headings[start].index + 1, headings[start + 1]?.index));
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
