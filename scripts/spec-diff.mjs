#!/usr/bin/env node
// 変更の前と後の仕様一覧とテストを比べて、人が確かめる項目を一覧にする。PR の本文の節「## 変わった動き」も確かめる。
//
// 使い方:
//   node scripts/spec-diff.mjs --base <比べる先のブランチかコミット> [--body <PR の本文のファイル>] [--root <リポジトリのルート>]
//
// 前は比べる先との merge-base、後は作業ツリー（コミットしていない変更と、未追跡のファイルを含む）。
//
// 一覧にするもの（失敗にはしない。ジョブの Summary とログに出す）:
// - 文が変わったのに、結び付いたテストの中身が 1 つも変わっていない番号
// - 結び付いたテストの数が減った番号
// - 「説明」の節と紹介の段落に増えた文
// - 足した番号と文が変わった番号の、文とテストの場所
//
// 失敗にするもの:
// - PR の本文の節「## 変わった動き」が、足した番号と文が変わった番号に合わない（本文は --body か環境変数 PR_BODY で渡す）
// - テストの無い文の一覧に、前の仕様に無い文を持つ番号を足した
// - 文の多い項目の一覧に、番号を足したか、数を増やした
//
// 環境変数 PR_AUTHOR（PR の作成者）と PR_BASE（取り込み先のブランチ）で、対象外の PR を見分ける。

import { execFileSync } from "node:child_process";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import {
  LONG_ITEMS_FILE,
  SPEC_DIR,
  UNTESTED_FILE,
  collectSpec,
  parseLongItems,
  parseSpecFile,
  parseUntested,
  scanTestFiles,
  splitSentences,
  testReader,
} from "./check-spec-coverage.mjs";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { SUMMARY_LIMIT, escapeMarkdown } from "./lib/markdown.mjs";
import { withoutRustTests } from "./lib/source-lexer.mjs";
import { SPEC_CONFIG } from "./lib/spec-config.mjs";

const USAGE = "node scripts/spec-diff.mjs --base <比べる先> [--body <PR の本文のファイル>] [--root <リポジトリのルート>]";
const HEADING = "## 変わった動き";
const COLUMNS = ["変わった動き", "仕様の番号"];
const ID = /[A-Z]{3,4}-\d{3}/g;

// ---- 前と後のファイル ----

function git(root, args, input) {
  try {
    return execFileSync("git", ["-C", root, "-c", "core.quotepath=false", ...args], {
      input,
      maxBuffer: 1024 * 1024 * 1024,
      stdio: ["pipe", "pipe", "pipe"],
    });
  } catch (error) {
    throw new UsageError(`git ${args.join(" ")} が失敗しました: ${error.stderr?.toString().trim() || error.message}`);
  }
}

const names = (output) => output.toString("utf8").split("\0").filter(Boolean);

/** コミットの中のファイルを、まとめて読む。返すのは パス → 中身 */
function readBlobs(root, rev, paths) {
  const output = git(root, ["cat-file", "--batch"], paths.map((path) => `${rev}:${path}\n`).join(""));
  const blobs = new Map();
  let at = 0;
  for (const path of paths) {
    const end = output.indexOf(10, at);
    const header = output.subarray(at, end).toString("utf8");
    at = end + 1;
    const size = / blob (\d+)$/.exec(header)?.[1];
    if (size === undefined) continue;
    blobs.set(path, output.subarray(at, at + Number(size)).toString("utf8"));
    at += Number(size) + 1;
  }
  return blobs;
}

const isSpecFile = (file) => dirname(file) === SPEC_DIR && file.endsWith(".md") && basename(file) !== "README.md";

/** 仕様一覧・テスト（本体を含む）・2 つの一覧を読む。一覧のファイルが無ければ null */
export function readState(files, read) {
  const parsed = files.filter(isSpecFile).sort().map((file) => parseSpecFile(file, read(file)));
  const list = (file, parse) => (files.includes(file) ? parse(read(file)).entries : null);
  return {
    parsed,
    items: collectSpec(parsed).items,
    tests: scanTestFiles(files.filter(testReader).sort(), read, { bodies: true }),
    longItems: list(LONG_ITEMS_FILE, parseLongItems),
    untested: list(UNTESTED_FILE, parseUntested),
  };
}

function stateAt(root, rev) {
  const files = names(git(root, ["ls-tree", "-r", "-z", "--name-only", rev]));
  const needed = files.filter((file) => isSpecFile(file) || testReader(file) || file === LONG_ITEMS_FILE || file === UNTESTED_FILE);
  const blobs = readBlobs(root, rev, needed);
  return readState(files, (file) => blobs.get(file));
}

function workingState(root) {
  const files = names(git(root, ["ls-files", "-z", "--cached", "--others", "--exclude-standard"])).filter((file) =>
    existsSync(join(root, file)),
  );
  return readState([...new Set(files)], (file) => readFileSync(join(root, file), "utf8"));
}

/** 製品のコードのうち、テストでない部分が変わったか。前か後が無いときは undefined を渡す */
export function isProductChange(file, before, after) {
  if (!SPEC_CONFIG.productDirs.some((dir) => file.startsWith(`${dir}/`))) return false;
  if (SPEC_CONFIG.testOnlyPaths.some((pattern) => pattern.test(file))) return false;
  if (!file.endsWith(".rs")) return true;
  const product = (text) => withoutRustTests((text ?? "").replaceAll("\r\n", "\n")).trim();
  return product(before) !== product(after);
}

function changes(root, base) {
  const files = [
    ...names(git(root, ["diff", "--name-only", "--no-renames", "-z", base])),
    ...names(git(root, ["ls-files", "-z", "--others", "--exclude-standard"])),
  ];
  const rust = files.filter((file) => file.endsWith(".rs"));
  const before = readBlobs(root, base, rust);
  const current = (file) => (existsSync(join(root, file)) ? readFileSync(join(root, file), "utf8") : undefined);
  return {
    product: files.some((file) =>
      file.endsWith(".rs") ? isProductChange(file, before.get(file), current(file)) : isProductChange(file),
    ),
    spec: files.some((file) => file.startsWith(`${SPEC_DIR}/`)),
  };
}

// ---- 文の比べ方 ----

const ID_LIST = /\[?[A-Z]{3,4}-\d{3}\]?(?:\s*[・、,〜～]\s*\[?[A-Z]{3,4}-\d{3}\]?)*/g;

/** 空白・改行・番号の表記の違いを除いた形 */
const normalize = (text) =>
  text
    .replace(ID_LIST, "§")
    .replace(/[（(]\s*§\s*[）)]/g, "")
    .replace(/\s+/g, "");
const sentenceKey = (text) => normalize(text).replace(/。$/, "");

const SEPARATE_LINE = /^\s*(?:[-*+]\s|\d+\.\s|\||```|~~~)/;

/**
 * 行の並びを文に分ける。折り返した地の文はつないでから「。」で区切り、箇条書きと表の行は 1 行ずつにする。
 * 返すのは [{ text, file, line }]。
 */
function units(lines) {
  const blocks = [];
  let open = null; // 続きの行をつなぐ地の文
  const separator = /^\s*\|[\s|:-]*-[\s|:-]*$/;
  for (const [index, { text, file, line }] of lines.entries()) {
    // 表の区切りの行と見出しの行は、文にしない
    if (separator.test(text) || (/^\s*\|/.test(text) && separator.test(lines[index + 1]?.text ?? ""))) {
      open = null;
    } else if (SEPARATE_LINE.test(text)) {
      blocks.push({ text: text.trim().replace(/^(?:[-*+]|\d+\.)\s+/, ""), file, line, whole: true });
      open = null;
    } else if (open && open.file === file && open.last === line - 1) {
      open.text += text.trim();
      open.last = line;
    } else {
      open = { text: text.trim(), file, line, last: line };
      blocks.push(open);
    }
  }
  return blocks.flatMap(({ text, file, line, whole }) =>
    (whole ? [text] : splitSentences(text).sentences).map((sentence) => ({ text: sentence, file, line })),
  );
}

const itemLines = (item) => [{ text: item.text, line: item.line }, ...item.body].map((line) => ({ ...line, file: item.file }));
const itemKey = (item) => normalize(itemLines(item).map((line) => line.text.trim()).join(""));

/** 前の仕様にある文の形（行の全体と、「。」で区切った文の両方） */
function sentencePool(state) {
  const all = [
    ...[...state.items.values()].flatMap((item) => units(itemLines(item))),
    ...state.parsed.flatMap((file) => units([...file.prose, ...file.outside])),
  ];
  return new Set(all.flatMap(({ text }) => [text, ...splitSentences(text).sentences]).map(sentenceKey));
}

// ---- 比べる ----

function testsById(tests) {
  const byId = new Map();
  for (const test of tests) {
    for (const id of new Set(test.ids)) {
      if (!byId.has(id)) byId.set(id, []);
      byId.get(id).push(test);
    }
  }
  return byId;
}

/** 前と後の状態を比べる */
export function diffStates(before, after) {
  const beforeTests = testsById(before.tests);
  const afterTests = testsById(after.tests);
  const bodies = new Set(before.tests.map((test) => test.body).filter((body) => body !== null));
  const ids = [...after.items.keys()].sort();
  const added = ids.filter((id) => !before.items.has(id));
  const changed = ids.filter((id) => before.items.has(id) && itemKey(before.items.get(id)) !== itemKey(after.items.get(id)));
  const entry = (id) => ({
    id,
    added: !before.items.has(id),
    before: before.items.get(id),
    after: after.items.get(id),
    beforeTests: beforeTests.get(id) ?? [],
    afterTests: afterTests.get(id) ?? [],
  });

  /** テストの中身が変わったと言えるか。前のテストに読めないものがあるときは、言えない */
  const testsChanged = ({ beforeTests: old, afterTests: now }) =>
    !old.some((test) => test.body === null) && now.some((test) => test.body !== null && !bodies.has(test.body));

  const proseBefore = new Set(before.parsed.flatMap((file) => units(file.prose)).map(({ text }) => sentenceKey(text)));
  const touched = [...added, ...changed].sort().map(entry);
  const unreadable = new Map();
  for (const { beforeTests: old, afterTests: now } of touched) {
    for (const [tests, side] of [[old, "変更前"], [now, "変更後"]]) {
      for (const test of tests) {
        if (test.body === null) unreadable.set(`${side} ${test.file}:${test.line}`, { file: test.file, line: test.line, side });
      }
    }
  }
  return {
    added,
    changed,
    textOnly: changed.map(entry).filter((item) => !testsChanged(item)),
    fewerTests: ids
      .filter((id) => before.items.has(id))
      .map(entry)
      .filter((item) => item.afterTests.length < item.beforeTests.length),
    newProse: after.parsed.flatMap((file) => units(file.prose)).filter(({ text }) => !proseBefore.has(sentenceKey(text))),
    touched,
    unreadable: [...unreadable.values()],
  };
}

/** 2 つの一覧に足した番号の問題 */
export function listProblems(before, after) {
  const problems = [];
  if (before.longItems && after.longItems) {
    const old = new Map(before.longItems.map((entry) => [entry.id, entry.count]));
    for (const { id, count, line } of after.longItems) {
      const where = `${LONG_ITEMS_FILE}:${line} ${id}`;
      if (!old.has(id)) {
        problems.push(`${where} を一覧に足すことはできません。項目を 3 文以下に分けて、この行を消してください`);
      } else if (count > old.get(id)) {
        problems.push(
          `${where} の数を ${old.get(id)} から ${count} に増やすことはできません。足した文は新しい番号の項目にして、数を戻してください`,
        );
      }
    }
  }
  if (before.untested && after.untested) {
    const old = new Set(before.untested.map(({ id, kind }) => `${id} ${kind}`));
    const pool = sentencePool(before);
    for (const { id, kind, line } of after.untested) {
      const item = after.items.get(id);
      if (old.has(`${id} ${kind}`) || !item) continue;
      const fresh = units(itemLines(item))
        .flatMap(({ text }) => splitSentences(text).sentences)
        .filter((sentence) => !pool.has(sentenceKey(sentence)));
      if (fresh.length > 0) {
        problems.push(
          `${UNTESTED_FILE}:${line} ${id} の文「${fresh[0].slice(0, 60)}」（${item.file}:${item.line}）は、変更前の仕様にありません。` +
            "テストを足して、この行を消してください（一覧に足せるのは、今ある文を分けた番号だけです）",
        );
      }
    }
  }
  return problems;
}

// ---- PR の本文 ----

/** 本文の節の中の、空でない行 [{ text, line }]。節が無ければ null。HTML のコメントとコードブロックの中の見出しは読まない */
function sectionLines(body) {
  const text = body.replace(/\r\n?/g, "\n").replace(/<!--[\s\S]*?-->/g, (comment) => comment.replace(/[^\n]/g, ""));
  let fence = null;
  let lines = null;
  for (const [index, raw] of text.split("\n").entries()) {
    const marker = /^\s*(```|~~~)/.exec(raw)?.[1];
    if (!fence && /^#{1,2}\s/.test(raw)) {
      if (lines) break;
      if (raw.trim() === HEADING) lines = [];
      continue;
    }
    if (marker && (!fence || fence === marker)) fence = fence ? null : marker;
    if (lines && raw.trim()) lines.push({ text: raw.trim(), line: index + 1 });
  }
  return lines;
}

const cells = (row) =>
  row
    .replace(/^\||(?<!\\)\|$/g, "")
    .split(/(?<!\\)\|/)
    .map((cell) => cell.trim());

/**
 * PR の本文の節を確かめる。items は後の仕様の項目、touched は足した番号と文が変わった番号の一覧。
 * 返すのは { problems, none }。none は「なし」の理由（表を書いたときと、問題があるときは null）。
 */
export function checkBody(body, items, touched) {
  const problems = [];
  const result = { problems, none: null };
  const where = (line) => `PR の本文の ${line} 行目（節「${HEADING}」）`;
  const form = `「${COLUMNS.join("」と「")}」の 2 列の表か、「なし（理由）」の 1 行を書いてください`;
  const listOf = (ids) => ids.map((id) => `${id}（${items.get(id).file}:${items.get(id).line}）`).join("、");
  const required = touched.map(({ id }) => id);

  const lines = sectionLines(body);
  if (!lines || lines.length === 0) {
    problems.push(`PR の本文に、中身のある節「${HEADING}」がありません。製品のコードか ${SPEC_DIR}/ を変えた PR には必要です。${form}`);
    return result;
  }

  if (!lines[0].text.startsWith("|")) {
    const match = /^なし(?:\s*（(.+)）|\s*\((.+)\)|\s*[。、:：]\s*(.+?)|\s+(.+?))。?$/.exec(lines[0].text);
    const reason = match?.slice(1).find(Boolean)?.trim();
    if (lines.length > 1 || !reason) {
      problems.push(`${where(lines[0].line)}の形が違います。${form}`);
    } else if (required.length > 0) {
      problems.push(
        `${where(lines[0].line)}は「なし」ですが、この PR には足した番号か文が変わった番号があります: ${listOf(required)}。表に書いてください`,
      );
    } else {
      result.none = reason;
    }
    return result;
  }

  const [header, separator, ...rows] = lines;
  if (cells(header.text).join("/") !== COLUMNS.join("/") || !/^\|[\s|:-]*-[\s|:-]*$/.test(separator?.text ?? "") || rows.length === 0) {
    problems.push(`${where(header.line)}の表の形が違います。${form}`);
    return result;
  }
  const listed = new Set();
  for (const { text, line } of rows) {
    const row = text.startsWith("|") ? cells(text) : [];
    if (row.length !== 2 || !row[0]) {
      problems.push(`${where(line)}が、2 列の表の行ではありません。${form}`);
      continue;
    }
    const ids = row[1].match(ID) ?? [];
    if (ids.length === 0) {
      problems.push(`${where(line)}の「${COLUMNS[1]}」の欄に番号がありません。足した番号か文が変わった番号を書いてください`);
    }
    for (const id of ids) {
      listed.add(id);
      if (!items.has(id)) {
        problems.push(`${where(line)}の ${id} は ${SPEC_DIR}/ にありません。番号を直してください`);
      } else if (!required.includes(id)) {
        problems.push(
          `${where(line)}の ${id}（${items.get(id).file}:${items.get(id).line}）は、この PR で足した番号でも、文が変わった番号でもありません。` +
            "仕様の文を直すか、行から番号を消してください",
        );
      }
    }
  }
  const missing = required.filter((id) => !listed.has(id));
  if (missing.length > 0) {
    problems.push(`PR の本文の節「${HEADING}」の表に、次の番号がありません: ${listOf(missing)}。表に行を足してください`);
  }
  return result;
}

// ---- 一覧 ----

const code = (test) => `\`${test.file}:${test.line}\``;
const testList = (tests, item) =>
  tests.length > 0
    ? tests.map(code).join("、")
    : `ありません${item?.kinds.includes("手動") ? "（手動。実機チェックリストで確かめる項目）" : ""}`;
const sentencesOf = (item) => units(itemLines(item)).map(({ text }) => text);

/** 前後の文。どちらかが 4 文以上のときは、違う文だけにする（並べ替えだけのときは全部） */
function beforeAfter(before, after) {
  const old = sentencesOf(before);
  const now = sentencesOf(after);
  if (old.length <= 3 && now.length <= 3) return { old, now };
  const differing = (from, against) => {
    const keys = new Set(against.map(sentenceKey));
    return from.filter((text) => !keys.has(sentenceKey(text)));
  };
  const diff = { old: differing(old, now), now: differing(now, old) };
  return diff.old.length + diff.now.length > 0 ? diff : { old, now };
}

function section(title, entries, render) {
  return [`### ${title}（${entries.length} 件）`, "", ...(entries.length ? entries.flatMap(render) : ["ありません。"]), ""];
}

/** 一覧の Markdown。base は比べる先のコミット、notes は先頭に添える文 */
export function renderDiff(diff, base, notes = []) {
  const place = (item) => `\`${item.file}:${item.line}\``;
  return [
    "## 仕様とテストの差分",
    "",
    `比べる先は \`${base.slice(0, 8)}\`。足した番号は ${diff.added.length} 件、文が変わった番号は ${diff.changed.length} 件。`,
    ...notes.flatMap((note) => ["", escapeMarkdown(note)]),
    "",
    ...section("文が変わり、テストの中身が変わっていない番号", diff.textOnly, ({ id, before, after, afterTests }) => {
      const { old, now } = beforeAfter(before, after);
      return [
        `#### ${id} ${place(after)}`,
        "",
        ...old.map((text) => `- 前: ${escapeMarkdown(text)}`),
        ...now.map((text) => `- 後: ${escapeMarkdown(text)}`),
        `- テスト: ${testList(afterTests, after)}`,
        "",
      ];
    }),
    ...section("結び付いたテストの数が減った番号", diff.fewerTests, ({ id, after, beforeTests, afterTests }) => [
      `- ${id} ${place(after)}: ${beforeTests.length} 件から ${afterTests.length} 件。前は ${testList(beforeTests)}。後は ${testList(afterTests, after)}`,
    ]),
    ...section("「説明」の節と紹介の段落に増えた文", diff.newProse, (sentence) => [
      `- ${place(sentence)} ${escapeMarkdown(sentence.text)}`,
    ]),
    ...section("足した番号と、文が変わった番号", diff.touched, ({ id, added, after, afterTests }) => [
      `#### ${id}（${added ? "足した" : "文が変わった"}） ${place(after)}`,
      "",
      ...sentencesOf(after).map((text) => `- 文: ${escapeMarkdown(text)}`),
      `- テスト: ${testList(afterTests, after)}`,
      "",
    ]),
    ...(diff.unreadable.length
      ? section("中身を読めなかったテスト", diff.unreadable, (test) => [`- ${code(test)}（${test.side}）`])
      : []),
  ].join("\n");
}

/** Summary に書ける大きさに、行の区切りで切り詰める */
export function fitSummary(markdown, limit = SUMMARY_LIMIT) {
  if (Buffer.byteLength(markdown) <= limit) return markdown;
  const note = "\n\nSummary の上限の大きさを超えるため、ここで打ち切りました。全体は `node scripts/spec-diff.mjs --base <比べる先>` で読んでください。\n";
  let size = Buffer.byteLength(note);
  const kept = [];
  for (const line of markdown.split("\n")) {
    size += Buffer.byteLength(line) + 1;
    if (size > limit) break;
    kept.push(line);
  }
  return kept.join("\n") + note;
}

// ---- コマンド ----

/**
 * リポジトリを比べる。body は PR の本文（無ければ確かめない）。
 * 返すのは { base, diff, problems, notes }。
 */
export function compareRepository({ root = ".", base: ref, body, author, target }) {
  const base = git(root, ["merge-base", ref, "HEAD"]).toString("utf8").trim();
  const before = stateAt(root, base);
  const after = workingState(root);
  const diff = diffStates(before, after);
  const releaseTarget = SPEC_CONFIG.uncheckedBaseBranches.includes(target);
  const problems = releaseTarget ? [] : listProblems(before, after);
  const notes = [];
  if (releaseTarget || SPEC_CONFIG.uncheckedAuthors.includes(author)) {
    notes.push(`PR の本文の節「${HEADING}」は確かめていません（${releaseTarget ? `${target} への PR` : `${author} の PR`}は対象外）。`);
  } else if (body === undefined) {
    notes.push(`PR の本文が渡されていないため、節「${HEADING}」は確かめていません。`);
  } else {
    const changed = changes(root, base);
    if (changed.product || changed.spec) {
      const checked = checkBody(body, after.items, diff.touched);
      problems.push(...checked.problems);
      if (checked.none) notes.push(`変わった動きは「なし」。理由: ${checked.none}`);
    } else {
      notes.push(`製品のコードと ${SPEC_DIR}/ を変えていないため、節「${HEADING}」は要りません。`);
    }
  }
  return { base, diff, problems, notes };
}

function main(argv) {
  const options = readOptions(argv, { base: { required: true }, body: {}, root: {} }, USAGE);
  let body = process.env.PR_BODY;
  if (options.body !== undefined) {
    try {
      body = readFileSync(options.body, "utf8");
    } catch (error) {
      throw new UsageError(`${options.body} を読めません: ${error.message}`);
    }
  }
  const { base, diff, problems, notes } = compareRepository({
    root: options.root ?? ".",
    base: options.base,
    body,
    author: process.env.PR_AUTHOR,
    target: process.env.PR_BASE,
  });

  const markdown = renderDiff(diff, base, notes);
  process.stdout.write(`${markdown}\n`);
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${fitSummary(markdown)}\n`);
  if (problems.length > 0) {
    throw new UsageError(
      `仕様とテストの差分の検査に問題があります（${problems.length} 件）\n${problems.map((problem) => `- ${problem}`).join("\n")}`,
    );
  }
}

if (isMain(import.meta.url)) await run(main);
