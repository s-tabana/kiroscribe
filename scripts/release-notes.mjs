#!/usr/bin/env node
// 配布するコミットを main に取り込んだプルリクエストの本文を使う。
// PR の検査では GitHub Actions のイベントファイルから同じ節を読む。

import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { trimBlankLines } from "./lib/notes.mjs";

const markdown = await Promise.all([import("micromark"), import("micromark-extension-gfm")])
  .catch((error) => {
    if (error?.code !== "ERR_MODULE_NOT_FOUND") throw error;
  });

function requireMarkdown() {
  if (!markdown) {
    throw new UsageError("micromark を読み込めません。npm install（CI では npm ci --ignore-scripts）を実行してください");
  }
  return markdown;
}

const HEADING = "リリースノート";

function lineError(line, message) {
  return new UsageError(`${line} 行目: ${message}`);
}

function parseMarkdown(source) {
  const [{ parse, postprocess, preprocess }, { gfm }] = requireMarkdown();
  // 成立しない脚注や行内コメントの候補ごとに、解析済みの範囲を再走査しない。
  const disable = [];
  if (!source.includes("[^")) disable.push("gfmPotentialFootnoteCall");
  if (!source.includes("-->")) disable.push("htmlText");
  const parser = parse({ extensions: [gfm(), { disable: { null: disable } }] });
  // 字下げしたコードの次では、段落を中断せずに任意の番号からリストを開始できる。
  // partial を指定し、次の行の中断判定にコードの解析状態を残さない。
  const { flowInitial } = parser.constructs;
  for (const [code, constructs] of Object.entries(flowInitial)) {
    flowInitial[code] = constructs.map((rule) =>
      rule.name === "codeIndented" ? { tokenize: rule.tokenize, partial: true } : rule
    );
  }
  const events = postprocess(parser.document().write(preprocess()(source, "utf8", true)));
  return { events, lazy: parser.lazy };
}

// micromark の開始・終了イベントを順に読み、文書直下の見出しだけを記録する。
function parseBody(source) {
  const { events, lazy } = parseMarkdown(source);
  const headings = [];
  const html = [];
  let depth = 0;
  let fence;
  let title;
  let container;
  let adjacentHtml;
  const missingBlank = new Map();
  let paragraph;
  const invalidTables = [];
  for (const [action, token] of events) {
    if (action === "exit") {
      if (token === title) title = undefined;
      depth--;
      continue;
    }
    const { type, start, end } = token;
    if (type === "paragraph") paragraph = token;
    if (type === "table" && paragraph?.end.line === start.line - 1) {
      // 列数の異なる表が連続すると、後続の下線が段落全体の見出しになる場合がある。
      const headerEnd = source.indexOf("\n", start.offset);
      const lines = source.slice(paragraph.start.offset, headerEnd).split("\n");
      const row = lines.findIndex((line) => line.includes("|") &&
        /^\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?$/.test(line.trim()));
      if (row >= 0) invalidTables.push({ offset: start.offset, line: paragraph.start.line + row });
    }
    if (adjacentHtml && start.line > adjacentHtml.end.line &&
        !["linePrefix", "listItemIndent", "lineEnding", "lineEndingBlank"].includes(type)) {
      if (start.line === adjacentHtml.end.line + 1) {
        missingBlank.set(adjacentHtml, "後");
      } else if (lazy[adjacentHtml.start.line] && depth > 0 && type !== "listItemPrefix") {
        // 字下げした続きが、GitHub では項目の外に出る場合がある。
        missingBlank.set(adjacentHtml, "前");
      }
      adjacentHtml = undefined;
    }
    if (depth === 0 && ["listOrdered", "listUnordered", "blockQuote", "gfmFootnoteDefinition"].includes(type)) {
      container = token;
    }
    // 字下げや引用記号を省いた行は、解析上は直前のリストや引用に含まれる場合がある。
    if (type === "htmlFlow" && container && (
      (depth === 0 && start.line === container.end.line + 1) ||
      (depth >= 1 && lazy[start.line] && start.line <= container.end.line)
    )) {
      adjacentHtml = token;
    }
    if (depth === 0 && (type === "atxHeading" || type === "setextHeading")) {
      headings.push({ type, start, end, title: "" });
    } else if (depth === 1 && type === "atxHeadingSequence") {
      headings.at(-1).level ??= end.offset - start.offset;
    } else if (depth === 1 && (type === "atxHeadingText" || type === "setextHeadingText")) {
      title = token;
    } else if (title && depth === 2) {
      if (type !== "htmlText" || !source.startsWith("<!--", start.offset)) {
        headings.at(-1).title += source.slice(start.offset, end.offset);
      }
    }
    if (type === "htmlFlow" || type === "htmlText") {
      html.push(token);
    } else if (type === "codeFenced" && end.offset === source.length) {
      // 文書末尾に達したブロックでは、開始記号とは別に終了記号が必要。
      fence = start;
    } else if (type === "codeFencedFence" && fence && start.offset !== fence.offset) {
      fence = undefined;
    }
    depth++;
  }
  return { headings, html, fence, missingBlank, invalidTables };
}

function sectionBounds(headings, source) {
  let start;
  let end = source.length;
  for (const heading of headings) {
    if (heading.level > 2) continue;
    if (start && end === source.length) end = heading.start.offset;
    if (heading.title.trim() !== HEADING) continue;
    if (heading.type === "setextHeading") {
      throw lineError(heading.start.line, "下線形式の見出しを「## リリースノート」に変更してください");
    }
    if (heading.level !== 2) continue;
    if (start) {
      throw lineError(heading.start.line, "「## リリースノート」の節が複数あります。1 つにまとめてください");
    }
    start = heading.end;
  }
  return { start, end };
}

// 引用符付きの属性値を含むタグは、途中でコメントの記号が現れても最後まで読む。
function checkComments(source, html, start, end) {
  const tagOrComment = /<[a-zA-Z](?:[^<>"']|"[^"]*"|'[^']*')*>|<!--(?:-?>|[\s\S]*?-->|[\s\S]*$)/g;
  for (const token of html) {
    if (token.start.offset >= end) break;
    const fragment = source.slice(token.start.offset, token.end.offset);
    if (!fragment.includes("<!--")) continue;
    for (const match of fragment.matchAll(tagOrComment)) {
      if (!match[0].startsWith("<!--")) continue;
      const line = token.start.line + fragment.slice(0, match.index).split("\n").length - 1;
      if (start && token.start.offset >= start.offset) {
        throw lineError(line, "HTML コメントを消すか、「## リリースノート」の節の外に書いてください");
      }
      if (!match[0].endsWith("-->") && token.end.offset === source.length) {
        throw lineError(line, "閉じていない HTML コメントを「-->」で閉じてください");
      }
    }
  }
}

export function extractReleaseNotes(body) {
  const source = (body ?? "").replace(/^\uFEFF/, "").replace(/\r\n?/g, "\n");
  const { headings, html, fence, missingBlank, invalidTables } = parseBody(source);
  const { start, end } = sectionBounds(headings, source);
  if (fence && fence.offset < end) {
    throw lineError(fence.line, "開始記号と同じ種類の記号でコードブロックを閉じてください");
  }
  checkComments(source, html, start, end);
  const invalidTable = invalidTables.find(({ offset }) => start?.offset <= offset && offset < end);
  if (invalidTable) {
    throw lineError(invalidTable.line, "表の前に空行を入れ、見出しの行と区切りの行の列の数を合わせてください");
  }
  for (const [token, side] of missingBlank) {
    if (token.start.offset >= end) break;
    const fragment = source.slice(token.start.offset, token.end.offset);
    if (!fragment.trimStart().startsWith("<!--")) {
      throw lineError(token.start.line, `HTML のタグの${side}に空行を入れてください`);
    }
  }
  if (!start) throw lineError(1, "「## リリースノート」の節がありません。本文に追加してください");
  const notes = trimBlankLines(source.slice(start.offset, end).split("\n"));
  if (!notes) throw lineError(start.line, "「## リリースノート」に本文がありません。変更内容を記入してください");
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
  requireMarkdown();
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
