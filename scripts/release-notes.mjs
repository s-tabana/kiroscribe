#!/usr/bin/env node
// 配布するコミットを main に取り込んだプルリクエストの本文を使う。
// PR の検査では GitHub Actions のイベントファイルから同じ節を読む。

import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { trimBlankLines } from "./lib/notes.mjs";

const markdown = await Promise.all([import("micromark"), import("micromark-extension-gfm")])
  .catch(() => undefined);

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

function parseMarkdown(source, inlineHtml) {
  const [{ parse, postprocess, preprocess }, { gfm }] = requireMarkdown();
  // 成立しない脚注や行内コメントの候補ごとに、解析済みの範囲を再走査しない。
  const disable = [];
  if (!source.includes("[^")) disable.push("gfmPotentialFootnoteCall");
  if (!inlineHtml) disable.push("htmlText");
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

function lineStart(source, offset) {
  return source.lastIndexOf("\n", offset - 1) + 1;
}

// micromark の開始・終了イベントを順に読み、文書直下の見出しだけを記録する。
function parseBody(source) {
  const { events, lazy } = parseMarkdown(source, source.includes("-->"));
  const headings = [];
  const html = [];
  let depth = 0;
  let fence;
  let title;
  let container;
  let adjacentHtml;
  const missingBlank = new Map();
  let paragraph;
  let invalidTable;
  for (const [action, token] of events) {
    if (action === "exit") {
      if (token === title) title = undefined;
      depth--;
      continue;
    }
    const { type, start, end } = token;
    if (type === "paragraph") paragraph = token;
    if (type === "table" && paragraph?.end.line === start.line - 1 && !invalidTable) {
      // 列数の異なる表が連続すると、後続の下線が段落全体の見出しになる場合がある。
      const lines = source.slice(paragraph.start.offset, paragraph.end.offset).split("\n");
      const row = lines.findIndex((line) => line.includes("|") &&
        /^\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?$/.test(line.trim()));
      if (row >= 0) invalidTable = { offset: start.offset, line: paragraph.start.line + row };
    }
    if (adjacentHtml && start.line > adjacentHtml.end.line &&
        !["linePrefix", "listItemIndent", "lineEnding", "lineEndingBlank"].includes(type)) {
      if (start.line === adjacentHtml.end.line + 1) {
        missingBlank.set(adjacentHtml, "後");
      } else if (type === "htmlFlow" && /^[ \t]+<!--/.test(source.slice(lineStart(source, start.offset), end.offset))) {
        // リストに属するコメントが、文書直下では字下げしたコードになる場合がある。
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
  return { headings, html, fence, missingBlank, invalidTable, events };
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

// 空白やコメントの削除で分割位置が変わる文字列は、書式の比較に含めない。
const ignoredTokens = new Set([
  "data", "whitespace", "linePrefix", "lineSuffix", "lineEnding", "lineEndingBlank",
  "listItemIndent", "listItemPrefixWhitespace", "htmlTextData", "htmlFlowData", "content",
]);

function* structure(events, start, end, replacements) {
  for (const [action, token] of events) {
    if (token.start.offset < start) continue;
    if (token.start.offset >= end) break;
    const type = replacements?.get(token)?.type ?? token.type;
    if (!type || ignoredTokens.has(type)) continue;
    const level = type === "atxHeadingSequence" ? token.end.offset - token.start.offset : undefined;
    yield { action, type, level, line: action === "enter" ? token.start.line : token.end.line };
  }
}

function checkStructure(events, start, end, replacements, notes) {
  // コメントがなくなった後も、行内の HTML タグを同じ条件で解析する。
  const output = structure(parseMarkdown(notes, true).events, 0, notes.length);
  const comments = [...replacements.values()];
  const message = "コメントは単独の行に書き、前後に空行を入れてください";
  for (const expected of structure(events, start, end, replacements)) {
    const actual = output.next().value;
    if (actual?.type !== expected.type || actual.action !== expected.action || actual.level !== expected.level) {
      const comment = comments.findLast((c) => c.line <= expected.line) ?? comments[0];
      throw lineError(comment.line, message);
    }
  }
  if (!output.next().done) throw lineError(comments.at(-1).line, message);
}

export function extractReleaseNotes(body) {
  const source = (body ?? "").replace(/^\uFEFF/, "").replace(/\r\n?/g, "\n");
  const { headings, html, fence, missingBlank, invalidTable, events } = parseBody(source);
  const { start, end } = sectionBounds(headings, source);
  if (fence && fence.offset < end) {
    throw lineError(fence.line, "開始記号と同じ種類の記号でコードブロックを閉じてください");
  }
  if (invalidTable && invalidTable.offset < end) {
    throw lineError(invalidTable.line, "表の前に空行を入れ、見出しの行と区切りの行の列の数を合わせてください");
  }
  let cursor = start?.offset ?? end;
  let notes = "";
  const replacements = new Map();
  for (const token of html) {
    const { start: from, end: to } = token;
    if (from.offset >= end) break;
    const fragment = source.slice(from.offset, to.offset);
    if (missingBlank.has(token) && !fragment.startsWith("<!--")) {
      throw lineError(from.line, `HTML のタグの${missingBlank.get(token)}に空行を入れてください`);
    }
    const firstComment = fragment.indexOf("<!--");
    if (firstComment < 0) continue;
    const remaining = fragment.replace(/<!--(?:-?>|[\s\S]*?-->|[\s\S]*$)/g, (comment, index) => {
      if (!comment.endsWith("-->") && to.offset === source.length) {
        const line = from.line + fragment.slice(0, index).split("\n").length - 1;
        throw lineError(line, "閉じていない HTML コメントを「-->」で閉じてください");
      }
      return comment.replace(/[^\n]/g, "");
    });
    if (from.offset < cursor) continue;
    const hasText = remaining.trim() !== "";
    // コメントで始まった HTML ブロックの残りは、書式のない段落として独立させる。
    const type = fragment.trimStart().startsWith("<!--") ? "paragraph" : token.type;
    const line = from.line + fragment.slice(0, firstComment).split("\n").length - 1;
    replacements.set(token, { type: hasText ? type : "", line });
    if (hasText && token.type === "htmlFlow") {
      const begin = lineStart(source, from.offset);
      notes += source.slice(cursor, begin) + "\n" + source.slice(begin, from.offset) + remaining + "\n";
    } else {
      notes += source.slice(cursor, from.offset) + remaining;
    }
    cursor = to.offset;
  }
  if (!start) throw lineError(1, "「## リリースノート」の節がありません。本文に追加してください");
  notes = trimBlankLines((notes + source.slice(cursor, end)).split("\n"));
  if (!notes) throw lineError(start.line, "「## リリースノート」に本文がありません。変更内容を記入してください");
  if (replacements.size) checkStructure(events, start.offset, end, replacements, notes);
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
