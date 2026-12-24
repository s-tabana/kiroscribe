#!/usr/bin/env node
// 仕様一覧（docs/spec/）のすべての項目が、テストか実機チェックリストに結び付いているかを確かめる。
//
// 使い方:
//   node scripts/check-spec-coverage.mjs [--strict] [--root <リポジトリのルート>]
//
// 確かめること:
// - 仕様一覧の項目の行が「- **NOTE-001** ［単体・E2E］ 〜」の形で、ID の重複・形の誤り・知らない種類がないこと
// - 種類に「単体」か「結合」がある項目は、その ID を参照するテストが 1 つ以上あること
// - 種類に「E2E」がある項目は、e2e/ の下のテストからの参照が 1 つ以上あること
// - 種類に「手動」がある項目は、実機チェックリスト（docs/release-checklist.md）に ID が載っていること
// - テストとチェックリストが、仕様一覧にない ID を参照していないこと
// - 〔実装待ち〕の印の付いた項目が、未対応の一覧に載っていること
// - live_api.rs の専用のワークフローで実行するテストがあるときは、live-api.yml の run: の行がそのテストを実行する指定であること
// - 仕様一覧のすべての行が、項目（続きの行を含む）、見出し、ファイルの先頭の紹介の段落、見出し「説明」の節のどれかであること
// - 1 つの項目の文が 3 文までであること。4 文以上の項目は、一覧（docs/spec/long-items.txt）に番号と文の数が載っていること
// - 項目の行と続きの行（コードブロックを除く）で、かっこ（）・かぎかっこ「」・コード（`…`）が行の中で閉じていること
//
// テストは、名前（Rust は直前のコメント）に「[NOTE-001]」と書いて項目に結び付ける。
// 中の ID が見本のテスト（check-spec-coverage.test.mjs・spec-diff.test.mjs）は読まない。
//
// まだテストのない項目は、未対応の一覧（docs/spec/pending.txt）に載っているものだけ見逃す。
// 一覧に載っているのに、もうテストがある項目はエラーにする（一覧から消し忘れている）。
// --strict を付けると一覧を見逃しに使わず、載っている行をすべて不足として数える。
// テストの無い文の一覧（docs/spec/untested.txt）に載っている番号と種類は、--strict でもテストを求めない。
//
// フォルダの場所とテストの置き場所は、lib/spec-config.mjs で決める。

import { appendFileSync, existsSync, readFileSync, readdirSync } from "node:fs";
import { basename, join, relative, sep } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { itemEnd, lexRust, lexScript, withoutComments } from "./lib/source-lexer.mjs";
import { SPEC_CONFIG } from "./lib/spec-config.mjs";

const USAGE = "node scripts/check-spec-coverage.mjs [--strict] [--root <リポジトリのルート>]";

export const SPEC_DIR = SPEC_CONFIG.specDir;
export const PENDING_FILE = SPEC_CONFIG.pendingFile;
export const RETIRED_FILE = SPEC_CONFIG.retiredFile;
export const LONG_ITEMS_FILE = SPEC_CONFIG.longItemsFile;
export const UNTESTED_FILE = SPEC_CONFIG.untestedFile;
export const CHECKLIST_FILE = SPEC_CONFIG.checklistFile;
export const LIVE_API_TEST_FILE = SPEC_CONFIG.liveApi.testFile;
export const LIVE_API_WORKFLOW = SPEC_CONFIG.liveApi.workflow;

/** live_api.rs で、専用のワークフローが実行するテストに付ける属性 */
const LIVE_API_IGNORE = SPEC_CONFIG.liveApi.ignoreAttribute;

/** 1 つの項目に書ける文の数。超える項目は、一覧（long-items.txt）に載っているものだけ見逃す */
export const MAX_SENTENCES = 3;

/** テストの無い文の一覧の種類 */
export const UNTESTED_KINDS = ["単体", "結合", "E2E"];

/** 確かめ方の種類。「未検証」は、テストもチェックリストも求めない（ほかの種類と一緒には書けない） */
export const KINDS = ["単体", "結合", "E2E", "手動", "未検証"];
/**
 * 項目に付けられる印。
 * - 見直し予定: いまの振る舞いを書いてあるが、変えることを考えている
 * - 実装待ち: 決まった振る舞いを書いてあるが、実装がまだ追いついていない（未対応の一覧に載っていること）
 */
export const MARKS = ["見直し予定", "実装待ち"];

/**
 * 未対応の一覧の区分。
 * - test: その ID を参照するテスト（e2e/ の外）が 1 つもない
 * - tauri: 単体のテストはあるが、src-tauri/ の下のテスト（本体のコマンドの層）からの参照がない
 * - e2e: e2e/ の下のテストからの参照がない
 */
export const PENDING_KINDS = ["test", "tauri", "e2e"];

const ID_FORM = /^[A-Z]{3,4}-\d{3}$/;
const ID_IN_BRACKETS = /\[([A-Z]{3,4}-\d{3})\]/g;
const ID_ANYWHERE = /(?<![A-Za-z0-9-])([A-Z]{3,4}-\d{3})(?![0-9])/g;

function idsIn(text, pattern) {
  return [...text.matchAll(pattern)].map((match) => match[1]);
}

// ---- 仕様一覧 ----

/**
 * 仕様一覧のファイル 1 つを読む。項目の行は、行頭が「- **」で始まる行。項目の続きは、次の字下げしていない行の手前まで。
 * 返すのは { items, prose, outside, problems }。
 * - items: [{ id, kinds, marks, text, body: [{ text, line }], file, line }]（text は項目の行の文、body は続きの行）
 * - prose: 番号の要らない行 [{ file, text, line }]（ファイルの先頭の紹介の段落と、見出し「説明」の節）
 * - outside: どれにも入らない行 [{ file, text, line }]
 * - problems: 項目の行の誤りの文
 */
export function parseSpecFile(file, text) {
  const items = [];
  const prose = [];
  const outside = [];
  const problems = [];
  const prefix = basename(file).replace(/\.md$/, "").toUpperCase();
  let item = null; // 続きの行を足す項目
  let explanation = 0; // 「説明」の節の見出しの深さ。節の外は 0
  let intro = "none"; // none → title（題の後）→ paragraph（紹介の段落の中）→ done
  let fence = null; // コードブロックの中なら { marker, lines: 行を足す先 }
  text.split(/\r?\n/).forEach((raw, index) => {
    const entry = { file, text: raw, line: index + 1 };
    if (fence) {
      fence.lines.push(entry);
      if (raw.trim().startsWith(fence.marker)) fence = null;
      return;
    }
    if (raw.startsWith("- **")) {
      intro = "done";
      item = parseItem(file, raw, index + 1, prefix, problems);
      if (item.id) items.push(item);
      return;
    }
    if (item && (raw === "" || /^\s/.test(raw))) {
      if (raw.trim()) item.body.push({ text: raw, line: index + 1 });
      return;
    }
    item = null;
    const heading = /^(#{1,6})\s+(.*?)\s*$/.exec(raw);
    if (heading) {
      const level = heading[1].length;
      if (level <= explanation) explanation = 0;
      if (!explanation && level > 1 && heading[2] === "説明") explanation = level;
      intro = level === 1 && intro === "none" ? "title" : "done";
      return;
    }
    if (raw.trim() === "") {
      if (intro === "paragraph") intro = "done";
      return;
    }
    let lines = outside;
    if (explanation) lines = prose;
    else if ((intro === "title" || intro === "paragraph") && !/^\s*(?:\||[-*+] |\d+\. |```|~~~)/.test(raw)) {
      lines = prose;
      intro = "paragraph";
    } else {
      intro = "done";
    }
    lines.push(entry);
    const marker = /^\s*(```|~~~)/.exec(raw)?.[1];
    if (marker) fence = { marker, lines };
  });
  return { items, prose, outside, problems };
}

/** 項目の行を読む。形が違うときは、ID の無い項目（続きの行だけを引き受ける）を返す */
function parseItem(file, raw, line, prefix, problems) {
  const broken = { id: null, body: [] };
  const where = `${file}:${line}`;
  const match = /^- \*\*([^*]+)\*\* ［([^］]*)］((?:〔[^〕]*〕)*) (\S.*)$/.exec(raw);
  if (!match) {
    problems.push(`${where} 項目の行の形が違います（「- **ID** ［種類］ 文」の形にしてください）: ${raw.slice(0, 40)}`);
    return broken;
  }
  const [, id, kindText, markText, body] = match;
  if (!ID_FORM.test(id)) {
    problems.push(`${where} ID の形が違います: ${id}（「NOTE-001」のように、英大文字 3〜4 字 + ハイフン + 数字 3 桁）`);
    return broken;
  }
  if (id.split("-")[0] !== prefix) {
    problems.push(`${where} ${id} は ${prefix.toLowerCase()}.md の項目ではありません（接頭辞とファイル名をそろえてください）`);
  }
  const kinds = kindText.split("・");
  for (const kind of kinds) {
    if (!KINDS.includes(kind)) problems.push(`${where} ${id} の種類「${kind}」は使えません（${KINDS.join("・")} のどれか）`);
  }
  if (new Set(kinds).size !== kinds.length) problems.push(`${where} ${id} に同じ種類が 2 回書かれています`);
  if (kinds.includes("未検証") && kinds.length > 1) {
    problems.push(`${where} ${id} の「未検証」は、ほかの種類と一緒には書けません`);
  }
  const marks = [...markText.matchAll(/〔([^〕]*)〕/g)].map((mark) => mark[1]);
  for (const mark of marks) {
    if (!MARKS.includes(mark)) problems.push(`${where} ${id} の印「〔${mark}〕」は使えません（〔${MARKS.join("〕〔")}〕）`);
  }
  return { id, kinds, marks, text: body, body: [], file, line };
}

// ---- 文の数え方 ----

/**
 * 文を「。」で区切る。かっこ（）・かぎかっこ「」・コード（`…`）の中の「。」では区切らない。
 * 返すのは { sentences, closed }。closed は「。」で終わる文の数。かっこかコードが閉じていないときは、open: true も返す。
 */
export function splitSentences(text) {
  const sentences = [];
  let code = false;
  let depth = 0;
  let from = 0;
  for (let i = 0; i < text.length; i += 1) {
    const char = text[i];
    if (char === "`") code = !code;
    if (code) continue;
    if (char === "（" || char === "「") depth += 1;
    else if ((char === "）" || char === "」") && depth > 0) depth -= 1;
    else if (char === "。" && depth === 0) {
      sentences.push(text.slice(from, i + 1).trim());
      from = i + 1;
    }
  }
  const closed = sentences.length;
  const rest = text.slice(from).trim();
  if (rest) sentences.push(rest);
  return { sentences, closed, ...((code || depth > 0) && { open: true }) };
}

const BULLET = /^\s*(?:[-*+]|\d+\.)\s+/;
const TABLE_ROW = /^\s*\|/;
const TABLE_SEPARATOR = /^\s*\|[\s|:-]*-[\s|:-]*$/;

/**
 * 項目の文の並びと数。項目の行と続きの行は「。」で区切り、続きの行の箇条書きと表の行は 1 行を 1 文にする。
 * 表の見出しの行と区切りの行は、文にしない。
 */
export function itemSentences(item) {
  const head = splitSentences(item.text);
  const sentences = [...head.sentences];
  let count = head.closed;
  item.body.forEach(({ text }, index) => {
    if (TABLE_ROW.test(text)) {
      if (TABLE_SEPARATOR.test(text) || TABLE_SEPARATOR.test(item.body[index + 1]?.text ?? "")) return;
      sentences.push(text.trim());
      count += 1;
    } else if (BULLET.test(text)) {
      sentences.push(text.replace(BULLET, "").trim());
      count += 1;
    } else {
      const part = splitSentences(text);
      sentences.push(...part.sentences);
      count += part.closed;
    }
  });
  return { sentences, count };
}

/** 項目の行と続きの行のうち、かっこかコードが閉じていない行。コードブロックの中は読まない */
function unclosedLines(item) {
  let fence = null;
  return [{ text: item.text, line: item.line }, ...item.body].filter(({ text }) => {
    const marker = /^\s*(```|~~~)/.exec(text)?.[1];
    if (fence) {
      if (marker === fence) fence = null;
      return false;
    }
    if (marker && !text.trim().slice(marker.length).includes(marker)) {
      fence = marker;
      return false;
    }
    return splitSentences(text).open === true;
  });
}

/** ファイルをまたいだ ID の重複を調べ、ID → 項目の Map にまとめる */
export function collectSpec(parsedFiles) {
  const items = new Map();
  const problems = [];
  for (const parsed of parsedFiles) {
    problems.push(...parsed.problems);
    for (const item of parsed.items) {
      const first = items.get(item.id);
      if (first) {
        problems.push(`${item.file}:${item.line} ${item.id} が重複しています（${first.file}:${first.line} にもあります）`);
      } else {
        items.set(item.id, item);
      }
    }
  }
  return { items, problems };
}

// ---- テストからの参照 ----

/**
 * Rust のソースからテストを拾う。`#[test]`・`#[tokio::test]` の付いた関数ごとに、
 * 直前に続くコメント（`//`・`///`）に書かれた ID を参照として返す。
 * `#[ignore]` 付きで数えるのは、`live_api.rs` で専用のワークフローが実行するテストだけ。
 */
export function scanRust(text, file) {
  const liveApiIgnore = file === LIVE_API_TEST_FILE ? LIVE_API_IGNORE : null;
  const lines = text.split(/\r?\n/);
  const tests = [];
  lines.forEach((line, index) => {
    const fn = /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)/.exec(line);
    if (!fn) return;
    let isTest = false;
    let ignored = false;
    const ids = [];
    for (let i = index - 1; i >= 0; i -= 1) {
      const above = lines[i].trim();
      if (above.startsWith("#[")) {
        if (/^#\[(?:tokio::)?test\b/.test(above)) isTest = true;
        if (/^#\[ignore\b/.test(above) && above !== liveApiIgnore) ignored = true;
      } else if (above.startsWith("//")) {
        ids.unshift(...idsIn(above, ID_IN_BRACKETS));
      } else {
        break;
      }
    }
    if (isTest && !ignored) tests.push({ name: fn[1], line: index + 1, ids });
  });
  return tests;
}

/** 文字列リテラルの終わり（閉じる引用符の位置）を返す。閉じていなければ -1 */
function stringEnd(text, start) {
  const quote = text[start];
  for (let i = start + 1; i < text.length; i += 1) {
    if (text[i] === "\\") i += 1;
    else if (text[i] === quote) return i;
    else if (text[i] === "\n" && quote !== "`") return -1;
  }
  return -1;
}

/** 開きかっこに対応する閉じかっこの位置を返す（文字列の中のかっこは数えない）。なければ -1 */
function closingParen(text, open) {
  let depth = 0;
  for (let i = open; i < text.length; i += 1) {
    const char = text[i];
    if (char === '"' || char === "'" || char === "`") {
      const end = stringEnd(text, i);
      if (end === -1) return -1;
      i = end;
    } else if (char === "(") {
      depth += 1;
    } else if (char === ")") {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

/**
 * JavaScript / TypeScript のテスト（vitest・node:test・E2E）を拾う。`it("名前", …)`・`test("名前", …)` と、
 * `it.each(表)("名前", …)` の形の名前に書かれた ID を参照として返す。`.skip`・`.todo` のテストは数えない。
 */
export function scanScript(text) {
  const tests = [];
  const call = /(?<![\w.$])(?:it|test)((?:\.\w+)*)\s*\(/g;
  for (const match of text.matchAll(call)) {
    const lineStart = text.lastIndexOf("\n", match.index) + 1;
    // コメントにした行は数えない
    if (text.slice(lineStart, match.index).includes("//")) continue;
    const modifiers = match[1].split(".").filter(Boolean);
    let open = match.index + match[0].length - 1;
    let name = null;
    let nameRange = null;
    // `it.each(表)("名前")` のように、名前の前に引数のかっこが挟まる形は 1 つ読み飛ばす
    for (let hop = 0; hop < 2 && name === null; hop += 1) {
      const rest = /^\s*/.exec(text.slice(open + 1))[0].length + open + 1;
      if (['"', "'", "`"].includes(text[rest])) {
        const end = stringEnd(text, rest);
        if (end !== -1) {
          name = text.slice(rest + 1, end);
          nameRange = [rest, end + 1];
        }
        break;
      }
      const close = closingParen(text, open);
      if (close === -1) break;
      const next = /^\s*\(/.exec(text.slice(close + 1));
      if (!next) break;
      open = close + next[0].length;
    }
    if (name === null) continue;
    if (modifiers.some((modifier) => modifier === "skip" || modifier === "todo")) continue;
    const line = text.slice(0, match.index).split("\n").length;
    tests.push({ name, line, ids: idsIn(name, ID_IN_BRACKETS), at: match.index, paren: open, nameRange });
  }
  return tests;
}

// ---- テストの本体 ----

const compact = (text) => text.replace(/\s+/g, "");

/** Rust のテストの本体（属性から関数の閉じかっこか `;` まで。関数の名前は除く）。読めなければ null */
function rustBody(text, test, lexed, lineStarts) {
  let first = test.line - 1;
  const lineAt = (index) => text.slice(lineStarts[index], lineStarts[index + 1] ?? text.length).trim();
  while (first > 0 && /^(?:#\[|\/\/)/.test(lineAt(first - 1))) first -= 1;
  const end = itemEnd(text, lineStarts[test.line - 1], lexed);
  if (end === -1) return null;
  const keyword = /\bfn\s+/.exec(text.slice(lineStarts[test.line - 1]));
  const from = lineStarts[test.line - 1] + keyword.index + keyword[0].length;
  return compact(
    withoutComments(text, lineStarts[first], from, lexed.comments) +
      withoutComments(text, from + test.name.length, end + 1, lexed.comments),
  );
}

/** JavaScript・TypeScript のテストの本体（`it(` から閉じかっこまで。名前の文字列は除く）。読めなければ null */
function scriptBody(text, test, { pairs, comments }) {
  const end = pairs.get(test.paren);
  // 閉じかっこの後が文の区切りでなければ、かっこの対応を読み誤っている
  if (end === undefined || !/^[ \t]*(?:$|[\r\n;,.)\]}]|\/[/*])/.test(text.slice(end + 1, end + 80))) return null;
  const [from, to] = test.nameRange;
  return compact(withoutComments(text, test.at, from, comments) + withoutComments(text, to, end + 1, comments));
}

/**
 * テストに本体（body）を付ける。body は、コメント・空白・改行・テストの名前（Rust は関数の名前）を除いた文字列で、読めなければ null。
 * tests は、同じ text を scanRust・scanScript に渡して得たもの。
 */
export function withBodies(tests, text, file) {
  if (file.endsWith(".rs")) {
    const lexed = lexRust(text);
    const lineStarts = [0];
    for (let i = text.indexOf("\n"); i !== -1; i = text.indexOf("\n", i + 1)) lineStarts.push(i + 1);
    return tests.map((test) => ({ ...test, body: rustBody(text, test, lexed, lineStarts) }));
  }
  const lexed = lexScript(text, { jsx: /\.[jt]sx$/.test(file) });
  return tests.map((test) => ({ ...test, body: scriptBody(text, test, lexed) }));
}

// ---- テストの置き場所 ----

const SKIP_DIRS = new Set(["node_modules", "target", "dist", "gen", "coverage", ".git"]);

function walk(dir, visit) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) {
      if (!SKIP_DIRS.has(entry.name)) walk(path, visit);
    } else if (entry.isFile()) {
      visit(path);
    }
  }
}

const SCANNERS = { rust: scanRust, script: scanScript };

/** そのパスをテストのファイルとして読むときの { scan, area }。テストとして読まなければ null */
export function testReader(file) {
  const parts = file.split("/");
  const root = SPEC_CONFIG.testRoots.find(({ dir }) => file.startsWith(`${dir}/`));
  if (!root || parts.some((part) => SKIP_DIRS.has(part)) || SPEC_CONFIG.sampleTestFiles.includes(file)) return null;
  const reader = root.readers.find(([pattern]) => pattern.test(file));
  return reader ? { scan: SCANNERS[reader[1]], area: root.area } : null;
}

/**
 * ファイルの一覧から、テストをすべて拾う。read はパスから中身を返す関数。
 * 返すのは [{ file, line, name, ids, area }]（bodies を指定したときは body も）。
 * area は、e2e/ の下なら "e2e"、src-tauri/ の下なら "tauri"、それ以外は "other"。
 */
export function scanTestFiles(files, read, { bodies = false } = {}) {
  const tests = [];
  for (const file of files) {
    const reader = testReader(file);
    if (!reader) continue;
    const text = read(file);
    let found = reader.scan(text, file);
    if (bodies) found = withBodies(found, text, file);
    for (const test of found) tests.push({ ...test, file, area: reader.area });
  }
  return tests;
}

/** リポジトリのテストをすべて拾う */
export function scanTests(root) {
  const files = [];
  for (const { dir } of SPEC_CONFIG.testRoots) {
    walk(join(root, dir), (path) => files.push(relative(root, path).split(sep).join("/")));
  }
  return scanTestFiles(files, (file) => readFileSync(join(root, file), "utf8"));
}

// ---- 未対応の一覧・欠番・チェックリスト ----

/**
 * 未対応の一覧を読む。1 行に「ID 区分」（区分は test・tauri・e2e）。`#` より後ろはコメント。
 * `## 見出し` の行は、その下の行をまとめる理由の見出しで、集計に使う。
 */
export function parsePending(text, file = PENDING_FILE) {
  const entries = [];
  const problems = [];
  const seen = new Set();
  let section = "（見出しなし）";
  text.split(/\r?\n/).forEach((raw, index) => {
    const heading = /^##\s+(.+?)\s*$/.exec(raw);
    if (heading) {
      section = heading[1];
      return;
    }
    const line = raw.replace(/#.*$/, "").trim();
    if (line === "") return;
    const where = `${file}:${index + 1}`;
    const [id, kind, ...rest] = line.split(/\s+/);
    if (!ID_FORM.test(id) || !PENDING_KINDS.includes(kind) || rest.length > 0) {
      problems.push(`${where} 行の形が違います（「ID 区分」。区分は ${PENDING_KINDS.join("・")} のどれか）: ${line}`);
      return;
    }
    if (seen.has(`${id} ${kind}`)) {
      problems.push(`${where} ${id} ${kind} が 2 回書かれています`);
      return;
    }
    seen.add(`${id} ${kind}`);
    entries.push({ id, kind, section, line: index + 1 });
  });
  return { entries, problems };
}

/** 一覧の行から、コメント（`#` より後ろ）と空の行を除いて [{ line, words }] にする */
function listLines(text) {
  return text.split(/\r?\n/).flatMap((raw, index) => {
    const content = raw.replace(/#.*$/, "").trim();
    return content ? [{ line: index + 1, content, words: content.split(/\s+/) }] : [];
  });
}

/** 欠番の一覧（1 行に 1 つの ID。`#` より後ろはコメント）を読む */
export function parseRetired(text, file = RETIRED_FILE) {
  const ids = new Set();
  const problems = [];
  for (const { line, content } of listLines(text)) {
    if (!ID_FORM.test(content)) problems.push(`${file}:${line} ID の形が違います: ${content}`);
    else ids.add(content);
  }
  return { ids, problems };
}

/** 文の多い項目の一覧（1 行に「ID 文の数」）を読む */
export function parseLongItems(text, file = LONG_ITEMS_FILE) {
  const entries = [];
  const problems = [];
  const seen = new Set();
  for (const { line, content, words } of listLines(text)) {
    const [id, count, ...rest] = words;
    if (!ID_FORM.test(id) || !/^\d+$/.test(count ?? "") || rest.length > 0) {
      problems.push(`${file}:${line} 行の形が違います。「ID 文の数」の形で書いてください: ${content}`);
    } else if (seen.has(id)) {
      problems.push(`${file}:${line} ${id} が 2 回書かれています。どちらかの行を消してください`);
    } else {
      seen.add(id);
      entries.push({ id, count: Number(count), line });
    }
  }
  return { entries, problems };
}

/** テストの無い文の一覧（1 行に「ID 種類」）を読む */
export function parseUntested(text, file = UNTESTED_FILE) {
  const entries = [];
  const problems = [];
  const seen = new Set();
  for (const { line, content, words } of listLines(text)) {
    const [id, kind, ...rest] = words;
    if (!ID_FORM.test(id) || !UNTESTED_KINDS.includes(kind) || rest.length > 0) {
      problems.push(`${file}:${line} 行の形が違います。「ID 種類」（種類は ${UNTESTED_KINDS.join("・")} のどれか）の形で書いてください: ${content}`);
    } else if (seen.has(`${id} ${kind}`)) {
      problems.push(`${file}:${line} ${id} ${kind} が 2 回書かれています。どちらかの行を消してください`);
    } else {
      seen.add(`${id} ${kind}`);
      entries.push({ id, kind, line });
    }
  }
  return { entries, problems };
}

/** チェックリストに書かれている、ID の形の文字列（角かっこなしでも拾う。仕様の ID かどうかは、検査の側で見分ける） */
export function checklistIds(text) {
  return new Set(idsIn(text, ID_ANYWHERE));
}

// ---- 検査 ----

/**
 * 仕様一覧・テスト・未対応の一覧・チェックリストを突き合わせる。
 * 返すのは { problems: [文], summary }。problems が空なら合格。
 */
export function checkCoverage({
  items,
  tests,
  pending = [],
  retired = new Set(),
  checklist = new Set(),
  longItems = [],
  untested = [],
  strict = false,
}) {
  const problems = [];

  const refs = new Map(); // ID → { other, tauri, e2e }（参照しているテストの数）
  for (const test of tests) {
    for (const id of new Set(test.ids)) {
      if (!items.has(id)) {
        problems.push(`${test.file}:${test.line} テスト「${test.name}」が、仕様一覧にない ID [${id}] を参照しています`);
        continue;
      }
      const count = refs.get(id) ?? { other: 0, tauri: 0, e2e: 0 };
      count[test.area] += 1;
      refs.set(id, count);
    }
  }

  const pendingOf = new Map(); // ID → 区分の Set
  for (const entry of pending) {
    if (!items.has(entry.id)) {
      problems.push(`${PENDING_FILE}:${entry.line} ${entry.id} は仕様一覧にありません（一覧から消してください）`);
      continue;
    }
    if (!pendingOf.has(entry.id)) pendingOf.set(entry.id, new Set());
    pendingOf.get(entry.id).add(entry.kind);
  }

  const listedLong = new Map(longItems.map((entry) => [entry.id, entry]));
  for (const entry of longItems) {
    if (!items.has(entry.id)) {
      problems.push(`${LONG_ITEMS_FILE}:${entry.line} ${entry.id} は仕様一覧にありません。一覧から行を消してください`);
    }
  }
  for (const item of items.values()) {
    for (const { line } of unclosedLines(item)) {
      problems.push(
        `${item.file}:${line} ${item.id} の行で、かっこ（）・かぎかっこ「」かコード（\`…\`）が閉じていません。` +
          "行の中で閉じてください（閉じていない行は、文の数を正しく数えられません）",
      );
    }
    const { count } = itemSentences(item);
    const listed = listedLong.get(item.id);
    const place = `${item.file}:${item.line}`;
    if (!listed) {
      if (count > MAX_SENTENCES) {
        problems.push(
          `${place} ${item.id} の文が ${count} 文あります。1 つの番号は ${MAX_SENTENCES} 文までです。項目を分けて、新しい番号を付けてください`,
        );
      }
      continue;
    }
    const where = `${LONG_ITEMS_FILE}:${listed.line} ${item.id}（${place}）の文の数`;
    if (count <= MAX_SENTENCES) {
      problems.push(`${where}は ${count} 文になりました。一覧から行を消してください`);
    } else if (count > listed.count) {
      problems.push(`${where}が、一覧の ${listed.count} 文より多い ${count} 文です。足した文は、新しい番号の項目にしてください`);
    } else if (count < listed.count) {
      problems.push(`${where}は ${count} 文に減りました。一覧の数を ${count} に直してください`);
    }
  }

  const untestedOf = new Map(); // ID → 種類の Set
  for (const entry of untested) {
    const where = `${UNTESTED_FILE}:${entry.line} ${entry.id}`;
    const item = items.get(entry.id);
    if (!item) {
      problems.push(`${where} は仕様一覧にありません。一覧から行を消してください`);
    } else if (!item.kinds.includes(entry.kind)) {
      problems.push(`${where} の種類に「${entry.kind}」がありません（${item.file}:${item.line}）。一覧の行を直すか、消してください`);
    } else if (pendingOf.has(entry.id)) {
      problems.push(`${where} が、未対応の一覧（${PENDING_FILE}）にも載っています。どちらか一方にしてください`);
    } else {
      const count = refs.get(entry.id) ?? { other: 0, tauri: 0, e2e: 0 };
      if ((entry.kind === "E2E" ? count.e2e : count.other + count.tauri) > 0) {
        problems.push(`${where} ${entry.kind} のテストがあります。一覧から行を消してください`);
      }
      if (!untestedOf.has(entry.id)) untestedOf.set(entry.id, new Set());
      untestedOf.get(entry.id).add(entry.kind);
    }
  }

  for (const id of retired) {
    if (items.has(id)) problems.push(`${id} は欠番です（${RETIRED_FILE}）。項目には新しい番号を使ってください`);
  }

  // チェックリストは角かっこなしで ID を書くので、仕様の接頭辞でないもの（SHA-256 など）は ID とみなさない
  const prefixes = new Set([...items.keys()].map((id) => id.split("-")[0]));
  for (const id of checklist) {
    if (!prefixes.has(id.split("-")[0])) continue;
    if (!items.has(id)) {
      problems.push(`${CHECKLIST_FILE} が、仕様一覧にない ID ${id} を参照しています`);
    } else if (!items.get(id).kinds.includes("手動")) {
      problems.push(`${CHECKLIST_FILE} に ${id} が載っていますが、仕様一覧の種類に「手動」がありません`);
    }
  }

  let covered = 0;
  const missing = { test: [], tauri: [], e2e: [] };
  for (const item of items.values()) {
    const { id, kinds } = item;
    const count = refs.get(id) ?? { other: 0, tauri: 0, e2e: 0 };
    const outsideE2e = count.other + count.tauri;
    const listed = pendingOf.get(id) ?? new Set();
    const needsTest = kinds.includes("単体") || kinds.includes("結合");
    const needsE2e = kinds.includes("E2E");
    const exempt = untestedOf.get(id) ?? new Set();
    const lacks = [];
    let ok = true;
    let lacksTest = false; // テストの無い文の一覧で見逃した
    const fail = (problem) => {
      ok = false;
      problems.push(problem);
    };

    if (needsTest) {
      if (listed.has("test") && listed.has("tauri")) {
        fail(`${id} が、未対応の一覧に test と tauri の両方で載っています（どちらか一方にしてください）`);
      } else if (listed.has("test")) {
        if (outsideE2e > 0) {
          fail(`${id} は未対応の一覧（test）に載っていますが、参照するテストがあります。一覧から消してください`);
        } else {
          lacks.push("test");
        }
      } else if (outsideE2e === 0) {
        if (exempt.has("単体") || exempt.has("結合")) lacksTest = true;
        else fail(`${id}［${kinds.join("・")}］を参照するテストがありません（${item.file}:${item.line}）`);
      } else if (listed.has("tauri")) {
        if (count.tauri > 0) {
          fail(`${id} は未対応の一覧（tauri）に載っていますが、src-tauri/ のテストからの参照があります。一覧から消してください`);
        } else {
          lacks.push("tauri");
        }
      }
    } else {
      for (const kind of ["test", "tauri"]) {
        if (listed.has(kind)) {
          fail(`${id} は未対応の一覧（${kind}）に載っていますが、種類に「単体」「結合」がありません`);
        }
      }
      if (outsideE2e > 0 && !needsE2e) {
        fail(`${id}［${kinds.join("・")}］をテストが参照しています。仕様一覧の種類に「単体」か「結合」を足してください`);
      }
    }

    if (needsE2e) {
      if (listed.has("e2e")) {
        if (count.e2e > 0) {
          fail(`${id} は未対応の一覧（e2e）に載っていますが、e2e/ のテストからの参照があります。一覧から消してください`);
        } else {
          lacks.push("e2e");
        }
      } else if (count.e2e === 0 && exempt.has("E2E")) {
        lacksTest = true;
      } else if (count.e2e === 0) {
        fail(`${id}［${kinds.join("・")}］を参照する E2E のテスト（e2e/ の下）がありません（${item.file}:${item.line}）`);
      }
    } else if (listed.has("e2e")) {
      fail(`${id} は未対応の一覧（e2e）に載っていますが、種類に「E2E」がありません`);
    }

    if (kinds.includes("手動") && !checklist.has(id)) {
      fail(`${id}［${kinds.join("・")}］が、実機チェックリスト（${CHECKLIST_FILE}）に載っていません`);
    }

    if (item.marks.includes("実装待ち") && listed.size === 0) {
      fail(`${id} に〔実装待ち〕の印がありますが、未対応の一覧に載っていません（実装とテストがそろったら、印を外してください）`);
    }

    for (const kind of lacks) missing[kind].push(id);
    if ((needsTest || needsE2e) && ok && !lacksTest && lacks.length === 0) covered += 1;
  }

  if (strict) {
    for (const kind of PENDING_KINDS) {
      for (const id of missing[kind]) {
        problems.push(`${id} が未対応です（${PENDING_LABEL[kind]}）`);
      }
    }
  }

  const all = [...items.values()];
  const automated = all.filter((item) => item.kinds.some((kind) => ["単体", "結合", "E2E"].includes(kind)));
  const sections = new Map();
  for (const entry of pending) sections.set(entry.section, (sections.get(entry.section) ?? 0) + 1);
  const summary = {
    total: all.length,
    automated: automated.length,
    covered,
    pendingIds: new Set(Object.values(missing).flat()).size,
    pendingLines: { test: missing.test.length, tauri: missing.tauri.length, e2e: missing.e2e.length },
    pendingSections: [...sections].map(([name, count]) => ({ name, count })),
    manual: all.filter((item) => item.kinds.includes("手動")).length,
    manualOnly: all.filter((item) => item.kinds.length === 1 && item.kinds[0] === "手動").length,
    unverified: all.filter((item) => item.kinds.includes("未検証")).length,
    review: all.filter((item) => item.marks.includes("見直し予定")).length,
    waiting: all.filter((item) => item.marks.includes("実装待ち")).length,
    tests: tests.length,
    taggedTests: tests.filter((test) => test.ids.length > 0).length,
    ...(untestedOf.size > 0 && { untested: untestedOf.size }),
  };
  return { problems, summary };
}

const PENDING_LABEL = {
  test: "参照するテストがない",
  tauri: "src-tauri/ のテストからの参照がない",
  e2e: "e2e/ のテストからの参照がない",
};

/** 件数の要約（Markdown の表。ジョブの Summary と標準出力の両方に使う） */
export function formatSummary(summary) {
  const lines = [
    "| 仕様とテストの対応 | 件数 |",
    "| --- | ---: |",
    `| 仕様の項目 | ${summary.total} |`,
    `| 自動テストの対象（種類に 単体・結合・E2E がある項目） | ${summary.automated} |`,
    `| テストあり（求めるテストがすべてそろっている項目） | ${summary.covered} |`,
    `| 未対応（未対応の一覧に載っている項目） | ${summary.pendingIds} |`,
    `| 　参照するテストがない（test） | ${summary.pendingLines.test} |`,
    `| 　本体のコマンドの層のテストがない（tauri） | ${summary.pendingLines.tauri} |`,
    `| 　E2E のテストがない（e2e） | ${summary.pendingLines.e2e} |`,
    `| 手動（実機チェックリストで確かめる項目） | ${summary.manual} |`,
    `| 　うち、手動だけの項目 | ${summary.manualOnly} |`,
    `| 未検証の項目 | ${summary.unverified} |`,
    `| 見直し予定の項目 | ${summary.review} |`,
    `| 実装待ちの項目 | ${summary.waiting} |`,
    `| テスト（うち、仕様の ID が付いているもの） | ${summary.tests}（${summary.taggedTests}） |`,
    ...(summary.untested ? [`| テストの無い文の一覧に載っている項目 | ${summary.untested} |`] : []),
  ];
  // 未対応の一覧の、理由（見出し）ごとの行数
  if (summary.pendingSections.length > 0) {
    lines.push("", "| 未対応の理由 | 行数 |", "| --- | ---: |");
    for (const section of summary.pendingSections) lines.push(`| ${section.name} | ${section.count} |`);
  }
  return `${lines.join("\n")}\n`;
}

// ---- コマンド ----

function readText(path) {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    throw new UsageError(`${path} を読めません: ${error.message}`);
  }
}

/**
 * live_api.rs に専用のワークフローで実行する属性のテストがあるときは、ワークフローの 1 行の `run:` に
 * `--test live_api` と `--include-ignored` の両方があることを確かめる。返すのは問題の文の配列。
 * ワークフローは行の単位で読む（複数行の `run: |` の中身は読まない）。
 */
function checkLiveApiWorkflow(root) {
  const testPath = join(root, LIVE_API_TEST_FILE);
  if (!existsSync(testPath)) return [];
  const hasIgnored = readText(testPath)
    .split(/\r?\n/)
    .some((line) => line.trim() === LIVE_API_IGNORE);
  if (!hasIgnored) return [];

  const target = SPEC_CONFIG.liveApi.testTarget;
  const required =
    `--test ${target} と --include-ignored の両方を指定した 1 行の run: が必要です` +
    `（${LIVE_API_TEST_FILE} の ${LIVE_API_IGNORE} のテストを実行するため）`;
  let workflow;
  try {
    workflow = readFileSync(join(root, LIVE_API_WORKFLOW), "utf8");
  } catch (error) {
    return [`${LIVE_API_WORKFLOW} を読めません: ${error.message}。このファイルには ${required}`];
  }
  const runsIgnored = workflow.split(/\r?\n/).some((line) => {
    const command = /^\s*(?:-\s+)?run:\s+(.*)$/.exec(line)?.[1] ?? "";
    return (
      new RegExp(`(?<![\\w-])--test\\s+${target}(?![\\w-])`).test(command) &&
      /(?<![\w-])--include-ignored(?![\w-])/.test(command)
    );
  });
  return runsIgnored ? [] : [`${LIVE_API_WORKFLOW} に ${required}`];
}

/** どれにも入らない行を、続いている行ごとに 1 件の問題にする */
function outsideProblems(lines) {
  const groups = [];
  for (const entry of lines) {
    const last = groups.at(-1);
    if (last && last.file === entry.file && last.to === entry.line - 1) last.to = entry.line;
    else groups.push({ ...entry, to: entry.line });
  }
  return groups.map(({ file, line, to, text }) => {
    const range = to > line ? `（${to} 行目まで）` : "";
    return (
      `${file}:${line} 番号の付いていない行があります${range}: ${text.slice(0, 40)}。` +
      "動きを書いた文は番号の付いた項目にし、理由や背景の説明は見出し「説明」の節に移してください"
    );
  });
}

/** リポジトリを調べる。返すのは { problems, summary } */
export function checkRepository({ root = ".", strict = false } = {}) {
  const specDir = join(root, SPEC_DIR);
  let specFiles;
  try {
    specFiles = readdirSync(specDir)
      .filter((name) => name.endsWith(".md") && name !== "README.md")
      .sort();
  } catch (error) {
    throw new UsageError(`${specDir} を読めません: ${error.message}`);
  }
  const parsed = specFiles.map((name) => parseSpecFile(`${SPEC_DIR}/${name}`, readText(join(specDir, name))));
  const { items, problems } = collectSpec(parsed);
  problems.push(...outsideProblems(parsed.flatMap((file) => file.outside)));
  if (items.size === 0) throw new UsageError(`${specDir} に仕様の項目がありません`);

  const pendingPath = join(root, PENDING_FILE);
  const pending = existsSync(pendingPath) ? parsePending(readText(pendingPath)) : { entries: [], problems: [] };
  const retiredPath = join(root, RETIRED_FILE);
  const retired = existsSync(retiredPath) ? parseRetired(readText(retiredPath)) : { ids: new Set(), problems: [] };
  const readList = (file, parse) =>
    existsSync(join(root, file)) ? parse(readText(join(root, file))) : { entries: [], problems: [] };
  const longItems = readList(LONG_ITEMS_FILE, parseLongItems);
  const untested = readList(UNTESTED_FILE, parseUntested);
  const checklistPath = join(root, CHECKLIST_FILE);
  const checklist = existsSync(checklistPath) ? checklistIds(readText(checklistPath)) : new Set();

  const result = checkCoverage({
    items,
    tests: scanTests(root),
    pending: pending.entries,
    retired: retired.ids,
    checklist,
    longItems: longItems.entries,
    untested: untested.entries,
    strict,
  });
  return {
    problems: [
      ...problems,
      ...pending.problems,
      ...retired.problems,
      ...longItems.problems,
      ...untested.problems,
      ...result.problems,
      ...checkLiveApiWorkflow(root),
    ],
    summary: result.summary,
  };
}

function main(argv) {
  const options = readOptions(argv, { strict: { flag: true }, root: {} }, USAGE);
  const strict = options.strict === true;
  const { problems, summary } = checkRepository({ root: options.root ?? ".", strict });

  const table = formatSummary(summary);
  process.stdout.write(table);
  if (process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, `### 仕様とテストの対応\n\n${table}\n`);
  }

  if (problems.length > 0) {
    throw new UsageError(
      `仕様とテストの対応に問題があります（${problems.length} 件）${strict ? "〔--strict: 未対応の一覧を見逃さない〕" : ""}\n` +
        problems.map((problem) => `- ${problem}`).join("\n"),
    );
  }
  if (summary.pendingIds > 0) {
    process.stdout.write(
      `\n未対応の項目が ${summary.pendingIds} 件あります（${PENDING_FILE}）。` +
        "この一覧は減らすだけにしてください。テストを書いたら行を消し、検査を通すために行を足すことはしません。\n",
    );
  }
}

if (isMain(import.meta.url)) await run(main);
