#!/usr/bin/env node
// 仕様一覧（docs/spec/）のすべての項目が、テストか実機チェックリストに結び付いているかを確かめる。
//
// 使い方:
//   node scripts/check-spec-coverage.mjs [--strict] [--root <リポジトリのルート>] [--config <設定ファイル>]
//
// 確かめること:
// - 仕様一覧の項目の行が「- **NOTE-001** ［単体・E2E］ 〜」の形で、ID の重複・形の誤り・知らない種類がないこと
// - 自動テストの種類（単体・結合・E2E）がある項目は、その種類が求める層のテストからの参照が 1 つ以上あること
// - 種類に「手動」がある項目は、実機チェックリスト（docs/release-checklist.md）の、どれかの手順の「対応」の行に ID が載っていること
// - 実機チェックリストの手順の名前が重複していないこと
// - テストとチェックリストが、仕様一覧にない ID を参照していないこと
// - テストのファイルに書いた「[NOTE-001]」が、テストに結び付く場所（名前か直前のコメント）かテストの本体にあること
// - 〔実装待ち〕の印の付いた項目が、未対応の一覧に載っていること
// - live_api.rs の専用のワークフローで実行するテストがあるときは、live-api.yml の run: の行がそのテストを実行する指定であること
// - 仕様一覧のすべての行が、項目（続きの行を含む）、見出し、ファイルの先頭の紹介の段落、見出し「説明」の節のどれかであること
// - 1 つの項目の文が 3 文までであること。4 文以上の項目は、一覧（docs/spec/long-items.txt）に番号と文の数が載っていること
// - 項目の行と続きの行（コードブロックを除く）で、かっこ（）・かぎかっこ「」・コード（`…`）が行の中で閉じていること
//
// テストは、名前（Rust・Kotlin・bash は直前のコメント）に「[NOTE-001]」と書いて項目に結び付ける。
// 説明で番号を指すときは、角かっこを付けない。
// 中の ID が見本のテスト（設定の sampleTestFiles）は読まない。
//
// まだテストのない項目は、未対応の一覧（docs/spec/pending.txt）に載っているものだけ見逃す。
// 一覧に載っているのに、もうテストがある項目はエラーにする（一覧から消し忘れている）。
// --strict を付けると一覧を見逃しに使わず、載っている行をすべて不足として数える。
// テストの無い文の一覧（docs/spec/untested.txt）に載っている番号と種類は、--strict でもテストを求めない。
//
// フォルダの場所、テストの置き場所、種類とテストの層の名前は、設定ファイル（省いたときは lib/spec-config.mjs）で決める。
// 上の種類とファイルの名前は、このリポジトリの設定の値。

import { appendFileSync, existsSync, readFileSync, readdirSync } from "node:fs";
import { basename, join, relative, sep } from "node:path";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";
import { loadConfig } from "./lib/spec-settings.mjs";
import { idsOutside, readerOf } from "./lib/test-readers.mjs";

const USAGE =
  "node scripts/check-spec-coverage.mjs [--strict] [--root <リポジトリのルート>] [--config <設定ファイル>]";

/** 1 つの項目に書ける文の数。超える項目は、一覧（long-items.txt）に載っているものだけ見逃す */
export const MAX_SENTENCES = 3;

/**
 * 項目に付けられる印。
 * - 見直し予定: いまの振る舞いを書いてあるが、変えることを考えている
 * - 実装待ち: 決まった振る舞いを書いてあるが、実装がまだ追いついていない（未対応の一覧に載っていること）
 */
export const MARKS = ["見直し予定", "実装待ち"];

const ID_FORM = /^[A-Z]{3,4}-\d{3}$/;
const ID_ANYWHERE = /(?<![A-Za-z0-9-])([A-Z]{3,4}-\d{3})(?![0-9])/g;

// ---- 仕様一覧 ----

/**
 * 仕様一覧のファイル 1 つを読む。項目の行は、行頭が「- **」で始まる行。項目の続きは、次の字下げしていない行の手前まで。
 * 返すのは { items, prose, outside, problems }。
 * - items: [{ id, kinds, marks, text, body: [{ text, line }], file, line }]（text は項目の行の文、body は続きの行）
 * - prose: 番号の要らない行 [{ file, text, line }]（ファイルの先頭の紹介の段落と、見出し「説明」の節）
 * - outside: どれにも入らない行 [{ file, text, line }]
 * - problems: 項目の行の誤りの文
 */
export function parseSpecFile(file, text, config = loadConfig()) {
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
      item = parseItem(file, raw, index + 1, prefix, problems, config);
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
function parseItem(file, raw, line, prefix, problems, { kinds: known, unverifiedKind }) {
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
    if (!known.includes(kind)) problems.push(`${where} ${id} の種類「${kind}」は使えません（${known.join("・")} のどれか）`);
  }
  if (new Set(kinds).size !== kinds.length) problems.push(`${where} ${id} に同じ種類が 2 回書かれています`);
  if (kinds.includes(unverifiedKind) && kinds.length > 1) {
    problems.push(`${where} ${id} の「${unverifiedKind}」は、ほかの種類と一緒には書けません`);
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

// ---- テストの置き場所 ----

function walk(dir, skipDirs, visit) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) {
      if (!skipDirs.has(entry.name)) walk(path, skipDirs, visit);
    } else if (entry.isFile()) {
      visit(path);
    }
  }
}

/** そのパスをテストのファイルとして読むときの { scan, bodies, spans, area }。テストとして読まなければ null */
export function testReader(file, config = loadConfig()) {
  const root = config.testRoots.find(({ dir }) => file.startsWith(`${dir}/`));
  if (!root || file.split("/").some((part) => config.skipDirs.has(part)) || config.sampleTestFiles.includes(file)) return null;
  const entry = root.readers.find(([pattern]) => pattern.test(file));
  if (!entry) return null;
  const [, reader, area = root.area] = entry;
  return { ...readerOf(reader), area };
}

/**
 * ファイルの一覧から、テストをすべて拾う。read はパスから中身を返す関数。
 * 返すのは [{ file, line, name, ids, comment, area }]。comment は、直前のコメントに番号を書く言語だけにある。
 * bodies を指定したときは、本体（body。読めなければ null）も付ける。area は、置き場所か読み取り方の要素に、設定で決めた層。
 * unbound に配列を渡すと、どのテストにも結び付かない番号 [{ file, line, id }] を足す（設定の読み取りの関数で読むファイルは除く）。
 */
export function scanTestFiles(files, read, { bodies = false, config = loadConfig(), unbound } = {}) {
  const tests = [];
  for (const file of files) {
    const reader = testReader(file, config);
    if (!reader) continue;
    const text = read(file);
    const skipped = [];
    const found = reader.scan(text, file, config, skipped);
    if (unbound && reader.spans) {
      const spans = [...reader.spans(found, text, file), ...skipped];
      unbound.push(...idsOutside(text, spans).map((entry) => ({ file, ...entry })));
    }
    const bodyList = bodies ? reader.bodies(found, text, file) : null;
    found.forEach((test, index) => {
      tests.push({ ...test, file, area: reader.area, ...(bodyList && { body: bodyList[index] }) });
    });
  }
  return tests;
}

/** リポジトリのテストをすべて拾う */
export function scanTests(root, config = loadConfig(), unbound) {
  const files = new Set();
  for (const { dir } of config.testRoots) {
    walk(join(root, dir), config.skipDirs, (path) => files.add(relative(root, path).split(sep).join("/")));
  }
  return scanTestFiles(files, (file) => readFileSync(join(root, file), "utf8"), { config, unbound });
}

// ---- 未対応の一覧・欠番・チェックリスト ----

/**
 * 未対応の一覧を読む。1 行に「ID 区分」（区分は、設定の testGroups の名前）。`#` より後ろはコメント。
 * `## 見出し` の行は、その下の行をまとめる理由の見出しで、集計に使う。
 */
export function parsePending(text, { pendingFile: file, testGroups } = loadConfig()) {
  const kinds = Object.keys(testGroups);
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
    if (!ID_FORM.test(id) || !kinds.includes(kind) || rest.length > 0) {
      problems.push(`${where} 行の形が違います（「ID 区分」。区分は ${kinds.join("・")} のどれか）: ${line}`);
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
export function parseRetired(text, { retiredFile: file } = loadConfig()) {
  const ids = new Set();
  const problems = [];
  for (const { line, content } of listLines(text)) {
    if (!ID_FORM.test(content)) problems.push(`${file}:${line} ID の形が違います: ${content}`);
    else ids.add(content);
  }
  return { ids, problems };
}

/** 文の多い項目の一覧（1 行に「ID 文の数」）を読む */
export function parseLongItems(text, { longItemsFile: file } = loadConfig()) {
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
export function parseUntested(text, { untestedFile: file, automatedKinds } = loadConfig()) {
  const entries = [];
  const problems = [];
  const seen = new Set();
  for (const { line, content, words } of listLines(text)) {
    const [id, kind, ...rest] = words;
    if (!ID_FORM.test(id) || !automatedKinds.includes(kind) || rest.length > 0) {
      problems.push(`${file}:${line} 行の形が違います。「ID 種類」（種類は ${automatedKinds.join("・")} のどれか）の形で書いてください: ${content}`);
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
  return new Set([...text.matchAll(ID_ANYWHERE)].map((match) => match[1]));
}

/** 手順の名前。見出しの文（# を除く）から、設定の deviceCheck.heading で取り出す。形が合わなければ null */
export const procedureName = (title, { deviceCheck }) => deviceCheck.heading.exec(title.trim())?.[1] ?? null;

/**
 * チェックリストを、手順（「対応」の行がある節）に分ける。「対応」の行の形は、設定の deviceCheck.specs で決める。
 * 節は、同じ深さか浅い次の見出しの手前まで。「対応」の行の無い小見出しの節は、それを含む手順の文に入れる。
 * 返すのは [{ name, title, line, ids, body }]。body は手順の文の行で、手順の見出しと「対応」の行を含まない。
 */
export function parseProcedures(text, config = loadConfig()) {
  const sections = [];
  let section = null;
  let fence = null;
  text.split(/\r?\n/).forEach((raw, index) => {
    const marker = /^\s*(```|~~~)/.exec(raw)?.[1];
    const inside = fence !== null;
    if (inside) {
      if (marker === fence) fence = null;
    } else if (marker && !raw.trim().slice(marker.length).includes(marker)) {
      fence = marker;
    }
    const heading = inside ? null : /^(#{1,6})\s+(.*?)\s*$/.exec(raw);
    if (heading) {
      const level = heading[1].length;
      let parent = section;
      while (parent && parent.level >= level) parent = parent.parent;
      section = { level, parent, title: heading[2], name: procedureName(heading[2], config), line: index + 1, ids: null, body: [] };
      sections.push(section);
      return;
    }
    if (!section) return;
    const specs = inside || !section.name ? null : config.deviceCheck.specs.exec(raw);
    if (specs) section.ids = [...new Set([...(section.ids ?? []), ...checklistIds(specs[1])])];
    else section.body.push(raw);
  });
  for (const { ids, parent, title, body } of sections) {
    if (ids) continue;
    let owner = parent;
    while (owner && !owner.ids) owner = owner.parent;
    owner?.body.push(title, ...body);
  }
  return sections.filter(({ ids }) => ids).map(({ name, title, line, ids, body }) => ({ name, title, line, ids, body }));
}

/** 名前の重複した手順。記録（deviceCheck.recordFile）の行が、どちらの手順か分からなくなる */
function procedureProblems(procedures, { checklistFile }) {
  const lines = new Map();
  return procedures.flatMap(({ name, line }) => {
    const first = lines.get(name);
    if (first === undefined) lines.set(name, line);
    return first === undefined
      ? []
      : [`${checklistFile}:${line} 手順「${name}」が重複しています（${first} 行目にもあります）。どちらかの見出しの文を変えてください`];
  });
}

// ---- 検査 ----

/**
 * 仕様一覧・テスト・未対応の一覧・チェックリストを突き合わせる。
 * checklist はチェックリストにあるすべての ID、procedures はその手順の一覧（設定に deviceCheck が無ければ null）。
 * 返すのは { problems: [文], summary }。problems が空なら合格。
 */
export function checkCoverage({
  items,
  tests,
  unbound = [],
  pending = [],
  retired = new Set(),
  checklist = new Set(),
  procedures = null,
  longItems = [],
  untested = [],
  strict = false,
  config = loadConfig(),
}) {
  const problems = [];
  const { pendingFile, longItemsFile, untestedFile, checklistFile, checklistKind } = config;
  const groups = Object.entries(config.testGroups).map(([name, group]) => ({ name, ...group }));

  const refs = new Map(); // ID → 層ごとの、参照しているテストの数
  for (const test of tests) {
    for (const id of new Set(test.ids)) {
      if (!items.has(id)) {
        problems.push(`${test.file}:${test.line} テスト「${test.name}」が、仕様一覧にない ID [${id}] を参照しています`);
        continue;
      }
      const count = refs.get(id) ?? {};
      count[test.area] = (count[test.area] ?? 0) + 1;
      refs.set(id, count);
    }
  }
  // 角かっこに入れた番号でも、仕様の接頭辞でないもの（SHA-256 など）は ID とみなさない
  const prefixes = new Set([...items.keys()].map((id) => id.split("-")[0]));
  for (const { file, line, id } of unbound) {
    if (!prefixes.has(id.split("-")[0])) continue;
    problems.push(
      `${file}:${line} 番号 [${id}] が、どのテストにも結び付いていません。番号をテストの名前（番号を直前のコメントに書く言語では、` +
        "テストの直前のコメント）へ移してください（describe の名前に書いた番号は、テストに結び付きません）。" +
        "番号がすでにテストの名前か直前のコメントにあるときは、検査がテストの書き方を読み取れていません。" +
        'JavaScript は it("名前", …) か it.each(表)("名前", …) の形に書き換えてください。' +
        "Rust は、#[test] の付いた関数にして、番号をその直前のコメントに書いてください。" +
        "説明で番号を指すだけなら、角かっこを外してください",
    );
  }
  /** 区分の層にある、その番号のテストの数 */
  const testsIn = (id, { areas }) => areas.reduce((sum, area) => sum + (refs.get(id)?.[area] ?? 0), 0);

  const pendingOf = new Map(); // ID → 区分の Set
  for (const entry of pending) {
    if (!items.has(entry.id)) {
      problems.push(`${pendingFile}:${entry.line} ${entry.id} は仕様一覧にありません（一覧から消してください）`);
      continue;
    }
    if (!pendingOf.has(entry.id)) pendingOf.set(entry.id, new Set());
    pendingOf.get(entry.id).add(entry.kind);
  }

  const listedLong = new Map(longItems.map((entry) => [entry.id, entry]));
  for (const entry of longItems) {
    if (!items.has(entry.id)) {
      problems.push(`${longItemsFile}:${entry.line} ${entry.id} は仕様一覧にありません。一覧から行を消してください`);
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
    const where = `${longItemsFile}:${listed.line} ${item.id}（${place}）の文の数`;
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
    const where = `${untestedFile}:${entry.line} ${entry.id}`;
    const item = items.get(entry.id);
    if (!item) {
      problems.push(`${where} は仕様一覧にありません。一覧から行を消してください`);
    } else if (!item.kinds.includes(entry.kind)) {
      problems.push(`${where} の種類に「${entry.kind}」がありません（${item.file}:${item.line}）。一覧の行を直すか、消してください`);
    } else if (pendingOf.has(entry.id)) {
      problems.push(`${where} が、未対応の一覧（${pendingFile}）にも載っています。どちらか一方にしてください`);
    } else {
      if (testsIn(entry.id, groups.find(({ kinds }) => kinds?.includes(entry.kind))) > 0) {
        problems.push(`${where} ${entry.kind} のテストがあります。一覧から行を消してください`);
      }
      if (!untestedOf.has(entry.id)) untestedOf.set(entry.id, new Set());
      untestedOf.get(entry.id).add(entry.kind);
    }
  }

  for (const id of retired) {
    if (items.has(id)) problems.push(`${id} は欠番です（${config.retiredFile}）。項目には新しい番号を使ってください`);
  }

  // チェックリストは角かっこなしで ID を書くので、仕様の接頭辞でないものは ID とみなさない
  for (const id of checklist) {
    if (!prefixes.has(id.split("-")[0])) continue;
    if (!items.has(id)) {
      problems.push(`${checklistFile} が、仕様一覧にない ID ${id} を参照しています`);
    } else if (!items.get(id).kinds.includes(checklistKind)) {
      problems.push(`${checklistFile} に ${id} が載っていますが、仕様一覧の種類に「${checklistKind}」がありません`);
    }
  }

  const inProcedures = procedures && new Set(procedures.flatMap(({ ids }) => ids));
  /** CI が毎回は動かさない区分の種類 */
  const occasionalKinds = groups.flatMap(({ kinds, everyRun }) => (everyRun === false ? (kinds ?? []) : []));
  /** 自動テストの種類が、occasionalKinds だけの項目か */
  const isOccasional = ({ kinds }) =>
    kinds.filter((kind) => config.automatedKinds.includes(kind)).every((kind) => occasionalKinds.includes(kind));
  let covered = 0;
  let occasionalCovered = 0;
  const missing = Object.fromEntries(groups.map(({ name }) => [name, []]));
  for (const item of items.values()) {
    const { id, kinds } = item;
    const listed = pendingOf.get(id) ?? new Set();
    const exempt = untestedOf.get(id) ?? new Set();
    const kindText = `［${kinds.join("・")}］`;
    const isAutomated = kinds.some((kind) => config.automatedKinds.includes(kind));
    const lacks = [];
    let ok = true;
    let lacksTest = false; // テストの無い文の一覧で見逃した
    const fail = (problem) => {
      ok = false;
      problems.push(problem);
    };
    /** 未対応の一覧に載っている区分。もうテストがあれば、消し忘れとして失敗にする */
    const checkListed = (group) => {
      if (testsIn(id, group) > 0) {
        fail(`${id} は未対応の一覧（${group.name}）に載っていますが、${referring(group)}があります。一覧から消してください`);
      } else {
        lacks.push(group.name);
      }
    };

    for (const group of groups.filter((entry) => entry.kinds)) {
      const nested = groups.filter(({ within }) => within === group.name);
      const listedNested = nested.filter(({ name }) => listed.has(name));
      const isListed = listed.has(group.name);
      if (group.kinds.some((kind) => kinds.includes(kind))) {
        if (isListed && listedNested.length > 0) {
          fail(`${id} が、未対応の一覧に ${group.name} と ${listedNested[0].name} の両方で載っています（どちらか一方にしてください）`);
        } else if (isListed) {
          checkListed(group);
        } else if (testsIn(id, group) > 0) {
          listedNested.forEach(checkListed);
        } else if (group.kinds.some((kind) => exempt.has(kind))) {
          lacksTest = true;
        } else {
          const place = group.place ? `（${group.place} の下）` : "";
          fail(`${id}${kindText}を参照する${spaced(group.label)}${place}がありません（${item.file}:${item.line}）`);
        }
        continue;
      }
      for (const { name } of [group, ...nested]) {
        if (listed.has(name)) {
          fail(`${id} は未対応の一覧（${name}）に載っていますが、種類に${group.kinds.map((kind) => `「${kind}」`).join("")}がありません`);
        }
      }
      if (group.declared && !isAutomated && testsIn(id, group) > 0) {
        fail(`${id}${kindText}をテストが参照しています。仕様一覧の種類に${group.kinds.map((kind) => `「${kind}」`).join("か")}を足してください`);
      }
    }

    if (kinds.includes(checklistKind) && !checklist.has(id)) {
      fail(`${id}${kindText}が、実機チェックリスト（${checklistFile}）に載っていません`);
    } else if (kinds.includes(checklistKind) && inProcedures && !inProcedures.has(id)) {
      fail(`${id}${kindText}が、実機チェックリスト（${checklistFile}）のどの手順の「対応」の行にもありません。確かめる手順の「対応」の行に足してください`);
    }

    if (item.marks.includes("実装待ち") && listed.size === 0) {
      fail(`${id} に〔実装待ち〕の印がありますが、未対応の一覧に載っていません（実装とテストがそろったら、印を外してください）`);
    }

    for (const kind of lacks) missing[kind].push(id);
    if (isAutomated && ok && !lacksTest && lacks.length === 0) {
      covered += 1;
      if (isOccasional(item)) occasionalCovered += 1;
    }
  }

  if (strict) {
    for (const group of groups) {
      for (const id of missing[group.name]) problems.push(`${id} が未対応です（${referring(group)}がない）`);
    }
  }

  const all = [...items.values()];
  const automated = all.filter((item) => item.kinds.some((kind) => config.automatedKinds.includes(kind)));
  const sections = new Map();
  for (const entry of pending) sections.set(entry.section, (sections.get(entry.section) ?? 0) + 1);
  const summary = {
    total: all.length,
    automated: automated.length,
    covered,
    pendingIds: new Set(Object.values(missing).flat()).size,
    pendingLines: Object.fromEntries(groups.map(({ name }) => [name, missing[name].length])),
    pendingSections: [...sections].map(([name, count]) => ({ name, count })),
    manual: all.filter((item) => item.kinds.includes(checklistKind)).length,
    manualOnly: all.filter((item) => item.kinds.length === 1 && item.kinds[0] === checklistKind).length,
    unverified: all.filter((item) => item.kinds.includes(config.unverifiedKind)).length,
    review: all.filter((item) => item.marks.includes("見直し予定")).length,
    waiting: all.filter((item) => item.marks.includes("実装待ち")).length,
    tests: tests.length,
    taggedTests: tests.filter((test) => test.ids.length > 0).length,
    ...(untestedOf.size > 0 && { untested: untestedOf.size }),
    ...(occasionalKinds.length > 0 && {
      occasional: { kinds: occasionalKinds, automated: automated.filter(isOccasional).length, covered: occasionalCovered },
    }),
  };
  return { problems, summary };
}

/** 前の語が全角で終わるとき、半角で始まる語の前に空白を入れる */
const spaced = (text) => (/^[!-~]/.test(text) ? ` ${text}` : text);

/** 区分の置き場所のテストからの参照。置き場所の名前が無ければ、参照するテスト */
const referring = ({ place, label }) => (place ? `${place} のテストからの参照` : `参照する${spaced(label)}`);

/** 件数の要約（Markdown の表。ジョブの Summary と標準出力の両方に使う） */
export function formatSummary(summary, config = loadConfig()) {
  const { automatedKinds, checklistKind, unverifiedKind } = config;
  const { occasional } = summary;
  /** 自動テストの件数のうち、CI が毎回は動かさない種類だけの項目の行 */
  const occasionalRow = (count) =>
    occasional ? [`| 　うち、自動テストの種類が CI の毎回は動かさないもの（${occasional.kinds.join("・")}）だけの項目 | ${count} |`] : [];
  const lines = [
    "| 仕様とテストの対応 | 件数 |",
    "| --- | ---: |",
    `| 仕様の項目 | ${summary.total} |`,
    `| 自動テストの対象（種類に ${automatedKinds.join("・")} がある項目） | ${summary.automated} |`,
    ...occasionalRow(occasional?.automated),
    `| テストあり（求めるテストがすべてそろっている項目） | ${summary.covered} |`,
    ...occasionalRow(occasional?.covered),
    `| 未対応（未対応の一覧に載っている項目） | ${summary.pendingIds} |`,
    ...Object.entries(config.testGroups).map(
      ([name, { place, label }]) => `| 　${place ? label : `参照する${spaced(label)}`}がない（${name}） | ${summary.pendingLines[name]} |`,
    ),
    ...(checklistKind
      ? [
          `| ${checklistKind}（実機チェックリストで確かめる項目） | ${summary.manual} |`,
          `| 　うち、${checklistKind}だけの項目 | ${summary.manualOnly} |`,
        ]
      : []),
    ...(unverifiedKind ? [`| ${unverifiedKind}の項目 | ${summary.unverified} |`] : []),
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

export function readText(path) {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    throw new UsageError(`${path} を読めません: ${error.message}`);
  }
}

/**
 * 設定の liveApi のテストのファイルに、専用のワークフローで実行する属性のテストがあるときは、ワークフローの 1 行の `run:` に
 * `--test <testTarget>` と `--include-ignored` の両方があることを確かめる。返すのは問題の文の配列。
 * ワークフローは行の単位で読む（複数行の `run: |` の中身は読まない）。
 */
function checkLiveApiWorkflow(root, { liveApi }) {
  if (!liveApi || !existsSync(join(root, liveApi.testFile))) return [];
  const { testFile, workflow: file, ignoreAttribute, testTarget: target } = liveApi;
  const hasIgnored = readText(join(root, testFile))
    .split(/\r?\n/)
    .some((line) => line.trim() === ignoreAttribute);
  if (!hasIgnored) return [];

  const required =
    `--test ${target} と --include-ignored の両方を指定した 1 行の run: が必要です` +
    `（${testFile} の ${ignoreAttribute} のテストを実行するため）`;
  let workflow;
  try {
    workflow = readFileSync(join(root, file), "utf8");
  } catch (error) {
    return [`${file} を読めません: ${error.message}。このファイルには ${required}`];
  }
  const runsIgnored = workflow.split(/\r?\n/).some((line) => {
    const command = /^\s*(?:-\s+)?run:\s+(.*)$/.exec(line)?.[1] ?? "";
    return (
      new RegExp(`(?<![\\w-])--test\\s+${target}(?![\\w-])`).test(command) &&
      /(?<![\w-])--include-ignored(?![\w-])/.test(command)
    );
  });
  return runsIgnored ? [] : [`${file} に ${required}`];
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

/** 仕様一覧のフォルダを読む。返すのは { parsed: ファイルごとの読み取り, items, problems } */
export function readSpec(root, config = loadConfig()) {
  const specDir = join(root, config.specDir);
  let specFiles;
  try {
    specFiles = readdirSync(specDir)
      .filter((name) => name.endsWith(".md") && name !== "README.md")
      .sort();
  } catch (error) {
    throw new UsageError(`${specDir} を読めません: ${error.message}`);
  }
  const parsed = specFiles.map((name) => parseSpecFile(`${config.specDir}/${name}`, readText(join(specDir, name)), config));
  const { items, problems } = collectSpec(parsed);
  if (items.size === 0) throw new UsageError(`${specDir} に仕様の項目がありません`);
  return { parsed, items, problems };
}

/** リポジトリを調べる。返すのは { problems, summary } */
export function checkRepository({ root = ".", strict = false, config = loadConfig() } = {}) {
  const { parsed, items, problems } = readSpec(root, config);
  problems.push(...outsideProblems(parsed.flatMap((file) => file.outside)));

  const readList = (file, parse) =>
    existsSync(join(root, file)) ? parse(readText(join(root, file)), config) : { entries: [], ids: new Set(), problems: [] };
  const pending = readList(config.pendingFile, parsePending);
  const retired = readList(config.retiredFile, parseRetired);
  const longItems = readList(config.longItemsFile, parseLongItems);
  const untested = readList(config.untestedFile, parseUntested);
  const checklistPath = config.checklistKind && join(root, config.checklistFile);
  const checklist = checklistPath && existsSync(checklistPath) ? readText(checklistPath) : "";
  const procedures = config.deviceCheck && parseProcedures(checklist, config);

  const unbound = [];
  const tests = scanTests(root, config, unbound);
  const result = checkCoverage({
    items,
    tests,
    unbound,
    pending: pending.entries,
    retired: retired.ids,
    checklist: checklistIds(checklist),
    procedures,
    longItems: longItems.entries,
    untested: untested.entries,
    strict,
    config,
  });
  return {
    problems: [
      ...problems,
      ...pending.problems,
      ...retired.problems,
      ...longItems.problems,
      ...untested.problems,
      ...procedureProblems(procedures ?? [], config),
      ...result.problems,
      ...checkLiveApiWorkflow(root, config),
    ],
    summary: result.summary,
  };
}

function main(argv) {
  const options = readOptions(argv, { strict: { flag: true }, root: {}, config: {} }, USAGE);
  const strict = options.strict === true;
  const config = loadConfig(options.config);
  const { problems, summary } = checkRepository({ root: options.root ?? ".", strict, config });

  const table = formatSummary(summary, config);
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
      `\n未対応の項目が ${summary.pendingIds} 件あります（${config.pendingFile}）。` +
        "この一覧は減らすだけにしてください。テストを書いたら行を消し、検査を通すために行を足すことはしません。\n",
    );
  }
}

if (isMain(import.meta.url)) await run(main);
