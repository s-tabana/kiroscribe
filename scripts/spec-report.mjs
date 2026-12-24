#!/usr/bin/env node
// 仕様一覧（docs/spec/）の項目と、それを確かめるテスト・実機の手順の対応の一覧を作る。
//
// 使い方:
//   node scripts/spec-report.mjs [--root <リポジトリのルート>] [--out <HTML の出力先>]
//
// HTML は target/spec-report.html に書く（外部のファイルを読まない）。
// 環境変数 GITHUB_STEP_SUMMARY があるときは、同じ内容の Markdown をジョブの Summary に足す。
// 項目とテストの読み取り・件数は check-spec-coverage.mjs を使う。合否の判定はしない（検査に問題があっても一覧は作り、問題の件数を出す）。
// 仕様を読めないときと項目が 0 件のときは、何も書かずに失敗する。

import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import {
  CHECKLIST_FILE,
  SPEC_DIR,
  checkRepository,
  checklistIds,
  collectSpec,
  parseSpecFile,
  scanTests,
} from "./check-spec-coverage.mjs";
import { UsageError, isMain, readOptions, run } from "./lib/cli.mjs";

const USAGE = "node scripts/spec-report.mjs [--root <リポジトリのルート>] [--out <HTML の出力先>]";

/** ジョブの Summary の、1 つのステップが書ける大きさの上限（バイト） */
export const SUMMARY_LIMIT = 1024 * 1024;

const TITLE = "仕様と確かめ方の対応";
const HTML_NAME = "spec-report.html";

// ---- 読み取り ----

const JAPANESE = /[\u3040-\u30ff\u4e00-\u9fff]/;
const stripIds = (text) => text.replace(/\[[A-Z]{3,4}-\d{3}\]/g, "").trim();

/** テストの表示名。Rust は直前のコメント（日本語があるもの）、なければ関数名 */
function describeTest(test, linesOf) {
  if (!test.file.endsWith(".rs")) {
    return { label: stripIds(test.name).replace(/\\(["'`\\])/g, "$1"), functionName: false };
  }
  const lines = linesOf(test.file);
  const comment = [];
  for (let i = test.line - 2; i >= 0; i -= 1) {
    const above = lines[i].trim();
    if (above.startsWith("#[")) continue;
    if (!above.startsWith("//")) break;
    const body = stripIds(above.replace(/^\/{2,}!?/, ""));
    if (body && !body.startsWith("仕様:")) comment.unshift(body);
  }
  // 日本語の行は続けて書き、英単語どうしの行の間には空白を入れる
  const joined = comment.reduce((all, part) => all + (all && !JAPANESE.test(all.slice(-1) + part[0]) ? " " : "") + part, "");
  if (JAPANESE.test(joined)) return { label: joined, functionName: false };
  return { label: test.name, functionName: !JAPANESE.test(test.name) };
}

/** 領域の並びと名前は README の領域の表に合わせる。表に無いファイルは、見出しの名前で末尾に並べる */
function areaList(files, read) {
  const readme = files.includes("README.md") ? read(`${SPEC_DIR}/README.md`) : "";
  const table = (readme.split(/^## 領域$/m)[1] ?? "").split("\n## ")[0];
  const areas = new Map();
  for (const [, name, file] of table.matchAll(/^\| [A-Z]+ \| \[([^\]]+)\]\(([^)]+)\) \|$/gm)) {
    if (files.includes(file) && file !== "README.md") areas.set(file, name);
  }
  for (const file of files) {
    if (file === "README.md" || areas.has(file)) continue;
    areas.set(file, /^# (?:[A-Z]+: )?(.+)$/m.exec(read(`${SPEC_DIR}/${file}`))?.[1] ?? file);
  }
  return [...areas].map(([file, name]) => ({ file: `${SPEC_DIR}/${file}`, name }));
}

/** 「未検証」ではないのに欠けている、テストとチェックリストの記載 */
function lacksOf(item) {
  const lacks = [];
  const needsTest = item.kinds.includes("単体") || item.kinds.includes("結合");
  if (needsTest && !item.tests.some((test) => test.area !== "e2e")) lacks.push("テストがない");
  if (item.kinds.includes("E2E") && !item.tests.some((test) => test.area === "e2e")) lacks.push("E2E のテストがない");
  if (item.kinds.includes("手動") && item.sections.length === 0) lacks.push("チェックリストに載っていない");
  return lacks;
}

/** 一覧に出す内容を読む。仕様を読めないときと項目が 0 件のときは UsageError */
export function readReport(root) {
  const { problems, summary } = checkRepository({ root });
  const read = (file) => readFileSync(join(root, file), "utf8").replaceAll("\r\n", "\n");
  const cache = new Map();
  const linesOf = (file) => {
    if (!cache.has(file)) cache.set(file, read(file).split("\n"));
    return cache.get(file);
  };

  const names = readdirSync(join(root, SPEC_DIR))
    .filter((name) => name.endsWith(".md"))
    .sort();
  const areas = areaList(names, read);
  const { items } = collectSpec(areas.map(({ file }) => parseSpecFile(file, read(file))));
  for (const item of items.values()) {
    // 項目の行の後は、次の字下げしていない行（次の項目か見出し）の手前までが項目の文の続き
    const lines = linesOf(item.file);
    item.paragraphs = [item.text];
    for (let i = item.line; i < lines.length && !/^\S/.test(lines[i]); i += 1) {
      if (lines[i].trim()) item.paragraphs.push(lines[i].trim());
    }
    item.tests = [];
    item.sections = [];
  }

  for (const test of scanTests(root)) {
    const ids = [...new Set(test.ids)].filter((id) => items.has(id));
    if (ids.length === 0) continue;
    const entry = { ...test, ...describeTest(test, linesOf) };
    for (const id of ids) items.get(id).tests.push(entry);
  }
  // 日本語の名前のテストを先に並べる
  for (const item of items.values()) item.tests.sort((a, b) => Number(a.functionName) - Number(b.functionName));

  let checklist = "";
  try {
    checklist = read(CHECKLIST_FILE);
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
  let section = null;
  const inTables = new Map(); // 項目 → 表の行にその ID がある節
  checklist.split("\n").forEach((line, index) => {
    const heading = /^#{2,3}\s+(.+)$/.exec(line);
    // 見出しの末尾の所要時間（「（約 5 分）」）は出さない
    if (heading) section = { title: heading[1].replace(/（[^（）]*分[^（）]*）$/, ""), line: index + 1 };
    if (!section) return;
    for (const id of checklistIds(line)) {
      const item = items.get(id);
      if (!item?.kinds.includes("手動")) continue;
      const sections = line.startsWith("|") ? (inTables.get(item) ?? []) : item.sections;
      if (!sections.includes(section)) sections.push(section);
      if (line.startsWith("|")) inTables.set(item, sections);
    }
  });
  // 表は手順の索引のため、手順の本文に ID が無い項目だけ、表のある節を出す
  for (const [item, sections] of inTables) {
    if (item.sections.length === 0) item.sections = sections;
  }

  const all = [...items.values()];
  for (const item of all) item.lacks = lacksOf(item);
  return {
    problemCount: problems.length,
    summary,
    areas: areas.map((area) => ({ ...area, items: all.filter((item) => item.file === area.file) })),
    manualOnly: all.filter((item) => item.kinds.join() === "手動"),
    unchecked: all.filter(
      (item) => item.kinds.includes("未検証") || item.lacks.length > 0 || item.tests.length + item.sections.length === 0,
    ),
  };
}

/** リンク先の GitHub の URL とコミット。CI では環境変数、手元では git から読む */
export function commitLinks(root, env) {
  const git = (...args) => {
    try {
      return execFileSync("git", ["-C", root, ...args], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    } catch (error) {
      throw new UsageError(`git ${args.join(" ")} が失敗しました: ${error.stderr?.trim() || error.message}`);
    }
  };
  const repoUrl =
    env.GITHUB_SERVER_URL && env.GITHUB_REPOSITORY
      ? `${env.GITHUB_SERVER_URL}/${env.GITHUB_REPOSITORY}`
      : git("remote", "get-url", "origin")
          .replace(/^git@([^:]+):/, "https://$1/")
          // URL に埋め込まれた利用者名と鍵は、リンクに写さない
          .replace(/^(?:ssh|https?):\/\/(?:[^/@]*@)?/, "https://")
          .replace(/\.git$/, "");
  return { repoUrl, sha: env.GITHUB_SHA || git("rev-parse", "HEAD") };
}

// ---- 出力に共通の部分 ----

const blobUrl = ({ repoUrl, sha }, file, line) => {
  const path = file
    .split("/")
    .map((part) => encodeURIComponent(part).replace(/\(/g, "%28").replace(/\)/g, "%29"))
    .join("/");
  return `${repoUrl}/blob/${sha}/${path}${line ? `#L${line}` : ""}`;
};

/** 仕様の文を、そのままの文・`コード`・[名前](リンク先) に分ける */
const INLINE = /`([^`]*)`|\[((?:`[^`]*`|[^\]`])+)\]\(((?:[^()\s]|\([^()\s]*\))+)\)/g;

function inline(text, { plain, code, link }) {
  let out = "";
  let last = 0;
  for (const match of text.matchAll(INLINE)) {
    out += plain(text.slice(last, match.index));
    const [whole, codeText, name, target] = match;
    out += codeText === undefined ? link(inline(name, { plain, code, link }), target) : code(codeText);
    last = match.index + whole.length;
  }
  return out + plain(text.slice(last));
}

/** 文の最初の 1 文。かっこと `…` の中の「。」では区切らない */
function firstSentence(text) {
  let depth = 0;
  let code = false;
  for (let i = 0; i < text.length; i += 1) {
    const char = text[i];
    if (char === "`") code = !code;
    if (code) continue;
    if ("（「〔(".includes(char)) depth += 1;
    if ("）」〕)".includes(char)) depth -= 1;
    if (char === "。" && depth <= 0) return text.slice(0, i + 1);
  }
  return text;
}

/** 検査で問題が見つかったときに、一覧の先頭に出す文。問題が無ければ空 */
const problemNote = ({ problemCount }) =>
  problemCount > 0 ? `検査で ${problemCount} 件の問題が見つかりました。一覧に出ていない項目やテストがある可能性があります。` : "";

const testPlace = (test) => (test.area === "e2e" ? "画面操作" : test.area === "tauri" ? "本体の命令" : "内部");

function countRows({ summary, unchecked }) {
  return [
    ["仕様の項目", summary.total],
    ["自動テストで確かめるもの", summary.automated],
    ["実機で確かめるもの", summary.manual],
    ["　うち、実機だけで確かめるもの", summary.manualOnly, "manual-only"],
    ["確かめていないもの", unchecked.length, "unchecked"],
    ["テスト（うち、仕様の ID が付いているもの）", `${summary.tests}（${summary.taggedTests}）`],
  ];
}

// ---- HTML ----

const escapeHtml = (text) =>
  String(text).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

const CSS = `
:root{--bg:#fff;--fg:#1a1a1a;--sub:#555;--line:#ccc;--box:#f2f2f2;color-scheme:light dark}
@media (prefers-color-scheme:dark){:root{--bg:#141414;--fg:#e8e8e8;--sub:#aaa;--line:#444;--box:#222}}
*{box-sizing:border-box}
body{margin:0 auto;max-width:1240px;padding:16px;background:var(--bg);color:var(--fg);font:14px/1.6 system-ui,"Hiragino Sans","Noto Sans JP","Yu Gothic UI",sans-serif;overflow-wrap:anywhere}
h1{font-size:20px;margin:0 0 4px} h2{font-size:16px;margin:32px 0 8px}
p{margin:6px 0} a{color:inherit;text-underline-offset:2px} code{font-size:12px;background:var(--box);padding:0 2px}
.note,.kind{color:var(--sub);font-size:12px}
table.counts{border-collapse:collapse;margin:12px 0} .counts th,.counts td{border:1px solid var(--line);padding:4px 12px;text-align:left} .counts td{text-align:right;font-variant-numeric:tabular-nums}
nav a{display:inline-block;border:1px solid var(--line);padding:6px 12px;margin:0 8px 8px 0}
.row{display:grid;grid-template-columns:76px minmax(0,5fr) 104px minmax(0,4fr);gap:12px;padding:6px 0;border-bottom:1px solid var(--line)}
.row.head{font-weight:600;font-size:12px;color:var(--sub)}
.row ul{list-style:none;margin:0;padding:0} summary{cursor:pointer} .none{font-weight:600}
details.area>summary{font-size:16px;font-weight:600;padding:10px 0;border-bottom:1px solid var(--line)}
@media (max-width:720px){.row{grid-template-columns:76px minmax(0,1fr);gap:4px 8px}.row.head{display:none}.behaviour,.how,.proof{grid-column:2}.row>.id{grid-row:1/span 3}}
`;

export function renderHtml(report, links) {
  const readmeUrl = blobUrl(links, `${SPEC_DIR}/README.md`);
  const specText = (text) =>
    inline(text, {
      plain: escapeHtml,
      code: (code) => `<code>${escapeHtml(code)}</code>`,
      link: (name, target) => {
        const url = URL.canParse(target, readmeUrl) ? new URL(target, readmeUrl) : null;
        return url && /^https?:$/.test(url.protocol) ? `<a href="${escapeHtml(url.href)}">${name}</a>` : name;
      },
    });
  const anchor = (url, label) => `<a href="${escapeHtml(url)}">${escapeHtml(label)}</a>`;
  const testItem = (test) => `<li><span class="kind">${testPlace(test)}</span> ${anchor(blobUrl(links, test.file, test.line), test.label)}</li>`;
  const sectionItem = (section) =>
    `<li><span class="kind">実機</span> ${anchor(blobUrl(links, CHECKLIST_FILE, section.line), section.title)}</li>`;

  const row = (item, withId) => {
    const first = firstSentence(item.paragraphs[0]);
    const behaviour =
      item.paragraphs.join("") === first
        ? specText(first)
        : `<details><summary>${specText(first)}</summary>${item.paragraphs.map((p) => `<p>${specText(p)}</p>`).join("")}</details>`;
    const [head, ...rest] = [...item.tests.map(testItem), ...item.sections.map(sectionItem)];
    let proof = `<span class="none">なし</span>`;
    if (head) proof = `<ul>${head}</ul>`;
    if (rest.length > 0) proof += `<details><summary>ほか ${rest.length} 件</summary><ul>${rest.join("")}</ul></details>`;
    const how = item.kinds.join("・") + item.marks.map((mark) => `（${mark}）`).join("");
    const lacks = item.lacks.map((lack) => `<div class="none">${lack}</div>`).join("");
    return `<div class="row"${withId ? ` id="${item.id}"` : ""}><a class="id" href="${escapeHtml(blobUrl(links, item.file, item.line))}">${item.id}</a><div class="behaviour">${behaviour}</div><div class="how">${escapeHtml(how)}${lacks}</div><div class="proof">${proof}</div></div>`;
  };
  const head = `<div class="row head"><span>項目</span><span>動き</span><span>確かめ方</span><span>確かめているテスト・手順</span></div>`;
  const list = (items, withId) => (items.length ? head + items.map((item) => row(item, withId)).join("\n") : "<p>ありません。</p>");

  const { areas, manualOnly, unchecked } = report;
  const note = problemNote(report);
  const counts = countRows(report)
    .map(([name, value, target]) => `<tr><th>${name}</th><td>${target ? `<a href="#${target}">${value}</a>` : value}</td></tr>`)
    .join("");
  return `<!doctype html>
<html lang="ja"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${TITLE}</title><style>${CSS}</style></head><body>
<h1>${TITLE}</h1>${note ? `\n<p class="none">${note}</p>` : ""}
<p class="note">対象のコミット: ${anchor(`${links.repoUrl}/tree/${links.sha}`, links.sha.slice(0, 8))}。「動き」は最初の 1 文で、押すと全文を表示します。「確かめ方」の単体・結合は内部の自動テスト、E2E は実際の画面を操作する自動テスト、手動は実機での確認です。テストの先頭の語は置き場所で、内部（部品や部品の組み合わせ）・本体の命令（画面からの命令を受ける層）・画面操作（E2E）です。</p>
<table class="counts">${counts}</table>
<nav><a href="#manual-only">実機だけで確かめる項目（${manualOnly.length} 件）</a><a href="#unchecked">確かめていない項目（${unchecked.length} 件）</a><a href="#areas">領域ごとの一覧</a></nav>
<h2 id="manual-only">実機だけで確かめる項目（${manualOnly.length} 件）</h2>
${list(manualOnly, false)}
<h2 id="unchecked">確かめていない項目（${unchecked.length} 件）</h2>
${list(unchecked, false)}
<h2 id="areas">領域ごとの一覧</h2>
${areas.map((area) => `<details class="area"><summary>${escapeHtml(area.name)}（${area.items.length} 件）</summary>\n${list(area.items, true)}\n</details>`).join("\n")}
</body></html>
`;
}

// ---- Markdown（ジョブの Summary） ----

const ENTITIES = { "&": "&amp;", "<": "&lt;", ">": "&gt;", "@": "&#64;" };
/** 表の 1 つのセルに、記号をそのまま表示する文として書く */
const escapeMarkdown = (text) =>
  String(text)
    .replace(/[\r\n]+/g, " ")
    .replace(/[\\`*_~$[\]|]|[&<>@]/g, (char) => ENTITIES[char] ?? `\\${char}`);

const markdownText = (text) =>
  inline(text, {
    plain: escapeMarkdown,
    code: (code) => `\`${code.replace(/\|/g, "\\|")}\``,
    link: (name) => name,
  });

/** Summary の Markdown。limit バイトを超えるときは、全体の数だけにする */
export function renderSummary(report, links, limit = SUMMARY_LIMIT) {
  const link = (label, file, line) => `[${escapeMarkdown(label)}](${blobUrl(links, file, line)})`;
  const row = (item) => {
    const checks = [
      ...item.tests.map((test) => link(test.label, test.file, test.line)),
      ...item.sections.map((section) => link(`実機: ${section.title}`, CHECKLIST_FILE, section.line)),
    ];
    const more = checks.length > 1 ? `、ほか ${checks.length - 1} 件` : "";
    const how = [...[item.kinds.join("・"), ...item.marks].map(escapeMarkdown), ...item.lacks].join("、");
    return `| [${item.id}](${blobUrl(links, item.file, item.line)}) | ${markdownText(firstSentence(item.paragraphs[0]))} | ${how} | ${checks[0] ?? "なし"}${more} |`;
  };
  const fold = (title, items) => {
    const table = items.length
      ? ["| 項目 | 動き | 確かめ方 | 確かめているテスト・手順 |", "| --- | --- | --- | --- |", ...items.map(row)].join("\n")
      : "ありません。";
    return `<details><summary>${escapeHtml(title)}（${items.length} 件）</summary>\n\n${table}\n\n</details>\n`;
  };

  const note = problemNote(report);
  const counts = [
    `## ${TITLE}`,
    "",
    ...(note ? [`**${note}**`, ""] : []),
    "| 区分 | 件数 |",
    "| --- | ---: |",
    ...countRows(report).map(([name, value]) => `| ${name} | ${value} |`),
    "",
  ].join("\n");
  const full = [
    counts,
    `テストの全件は、この実行の成果物 ${HTML_NAME} で読めます。`,
    "",
    fold("実機だけで確かめる項目", report.manualOnly),
    fold("確かめていない項目", report.unchecked),
    "### 領域ごとの一覧",
    "",
    ...report.areas.map((area) => fold(area.name, area.items)),
  ].join("\n");
  if (Buffer.byteLength(full) <= limit) return full;
  return `${counts}\n項目の一覧は、Summary の上限の大きさを超えるため、ここには出していません。この実行の成果物 ${HTML_NAME} で読んでください。\n`;
}

// ---- コマンド ----

function main(argv) {
  const options = readOptions(argv, { root: {}, out: {} }, USAGE);
  const root = options.root ?? ".";
  const out = options.out ?? join(root, "target", HTML_NAME);
  const report = readReport(root);
  const links = commitLinks(root, process.env);

  const html = renderHtml(report, links);
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, html);
  process.stdout.write(`一覧を作りました: ${out}（${Buffer.byteLength(html)} バイト）\n`);

  if (process.env.GITHUB_STEP_SUMMARY) {
    const markdown = renderSummary(report, links);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, markdown);
    process.stdout.write(`Summary に書きました（${Buffer.byteLength(markdown)} バイト）\n`);
  }
}

if (isMain(import.meta.url)) await run(main);
