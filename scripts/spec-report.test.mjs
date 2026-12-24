import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { JSDOM } from "jsdom";
import { micromark } from "micromark";
import { gfm, gfmHtml } from "micromark-extension-gfm";
import { checkRepository } from "./check-spec-coverage.mjs";
import { SUMMARY_LIMIT, commitLinks, readReport, renderSummary } from "./spec-report.mjs";

const SCRIPT = fileURLToPath(new URL("./spec-report.mjs", import.meta.url));
const CHECKER = fileURLToPath(new URL("./check-spec-coverage.mjs", import.meta.url));
const ROOT = fileURLToPath(new URL("..", import.meta.url));
const SHA = "0123456789abcdef0123456789abcdef01234567";
const BLOB = `https://github.example/owner/repo/blob/${SHA}`;
const LINKS = { repoUrl: "https://github.example/owner/repo", sha: SHA };

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function makeRepo(files) {
  const root = mkdtempSync(join(tmpdir(), "spec-report-"));
  dirs.push(root);
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  }
  return root;
}

// 検査はこのファイルの文字列も読むため、見本のテストの呼び出しは組み立てて書く
const id = (name) => `[${name}]`;
const jsTest = (name) => `${"it"}(${JSON.stringify(name)}, () => {});\n`;
const rustTest = (comments, name) => `${comments.map((line) => `// ${line}\n`).join("")}#[test]\nfn ${name}() {}\n`;

/** NOTE-004 の、空行の後に続く文 */
const CONTINUATION = [
  "",
  "  空行の後の段落。",
  "",
  "  - 箇条書きの 1 つめ",
  "  - 箇条書きの 2 つめ",
  "",
  "  | 列 | 値 |",
  "  | --- | --- |",
  "  | a | 1 |",
  "",
  "  コードの例:",
  "",
  "      const a = 1;",
  "",
  "      const b = 2;",
];

/** テストの無い項目・テストが 1 件の項目・欠番・手動だけ・未検証を含む見本 */
function sample(overrides = {}) {
  return makeRepo({
    "docs/spec/README.md": "# 仕様一覧\n\n## 領域\n\n| 接頭辞 | 領域 |\n| --- | --- |\n| NOTE | [ノート](note.md) |\n\n## 項目の読み方\n",
    "docs/spec/note.md": [
      "# NOTE: ノート",
      "",
      "- **NOTE-001** ［単体］ テストが 1 件の項目。2 文目。",
      "- **NOTE-002** ［単体・E2E］ テストの無い項目。",
      "- **NOTE-004** ［単体］ テストが 3 件の項目。",
      "  字下げした続きの文。",
      ...CONTINUATION,
      "- **NOTE-005** ［手動］ 実機だけで確かめる項目。",
      "- **NOTE-006** ［未検証］ 確かめていない項目。",
      "- **NOTE-007** ［手動］ チェックリストに無い項目。",
      "- **NOTE-008** ［単体・E2E］ E2E のテストだけが無い項目。",
      "- **NOTE-009** ［単体・E2E］ 本体の命令と画面操作のテストがある項目。",
      "",
      "## 別の節",
      "",
      "節の説明。",
      "",
    ].join("\n"),
    "docs/spec/retired.txt": "NOTE-003\n",
    "docs/release-checklist.md": "# チェックリスト\n\n## A. 準備\n\n### A-1. 起動（約 5 分）\n\n対応: NOTE-005\n",
    "crates/core/src/notes.rs": [
      rustTest([id("NOTE-004")], "english_name_only"),
      rustTest([`${id("NOTE-004")} 日本語の説明がある。`], "with_comment"),
    ].join("\n"),
    "src-tauri/src/commands.rs": rustTest([`${id("NOTE-009")} 命令を受ける。`], "command"),
    "e2e/specs/notes.e2e.ts": jsTest(`${id("NOTE-009")} 画面で開く`),
    "src/App.test.tsx": jsTest(`${id("NOTE-001")} 作る`) + jsTest(`${id("NOTE-004")} 並ぶ`) + jsTest(`${id("NOTE-008")} 開く`),
    ...overrides,
  });
}

function run(root, extraEnv = {}) {
  const summaryFile = join(root, "step-summary.md");
  const result = spawnSync(process.execPath, [SCRIPT, "--root", root], {
    encoding: "utf8",
    env: {
      ...process.env,
      GITHUB_ACTIONS: "",
      GITHUB_STEP_SUMMARY: summaryFile,
      GITHUB_SERVER_URL: "https://github.example",
      GITHUB_REPOSITORY: "owner/repo",
      GITHUB_SHA: SHA,
      ...extraEnv,
    },
  });
  const htmlFile = join(root, "target", "spec-report.html");
  return {
    ...result,
    html: existsSync(htmlFile) ? readFileSync(htmlFile, "utf8") : null,
    summary: existsSync(summaryFile) ? readFileSync(summaryFile, "utf8") : null,
  };
}

const page = (html) => new JSDOM(html).window.document;
/** 見出し（h2 の id）の直後の一覧の行 */
function sectionRows(document, heading) {
  const rows = [];
  for (let node = document.getElementById(heading).nextElementSibling; node && node.tagName !== "H2"; node = node.nextElementSibling) {
    if (node.matches(".row:not(.head)")) rows.push(node);
  }
  return rows;
}
const rowIds = (rows) => rows.map((row) => row.querySelector(".id").textContent);
const areaRows = (document) => [...document.querySelectorAll("details.area .row:not(.head)")];
const rowOf = (document, itemId) => document.getElementById(itemId);
const labels = (row) => [...row.querySelectorAll(".proof li a")].map((a) => a.textContent);
/** 件数の表（名前 → 値） */
const htmlCounts = (document) =>
  Object.fromEntries([...document.querySelectorAll("table.counts tr")].map((tr) => [tr.cells[0].textContent.trim(), tr.cells[1].textContent]));
const summaryCounts = (markdown) =>
  Object.fromEntries(
    markdown
      .split("<details>")[0]
      .split("\n")
      .filter((line) => line.startsWith("| ") && !line.startsWith("| ---") && !line.startsWith("| 区分"))
      .map((line) => line.split("|").map((cell) => cell.trim()))
      .map(([, name, value]) => [name, value]),
  );
/** GitHub と同じく、Markdown の中の HTML を有効にして描画する */
const renderMarkdown = (markdown) =>
  page(micromark(markdown, { allowDangerousHtml: true, extensions: [gfm()], htmlExtensions: [gfmHtml()] }));

test("テストの無い項目・テストが 1 件の項目・欠番の項目を含む見本で、期待した行を出す", () => {
  const result = run(sample());
  assert.equal(result.status, 0, result.stderr);
  const document = page(result.html);

  assert.deepEqual(rowIds(areaRows(document)), ["NOTE-001", "NOTE-002", "NOTE-004", "NOTE-005", "NOTE-006", "NOTE-007", "NOTE-008", "NOTE-009"]);
  assert.equal(rowOf(document, "NOTE-003"), null);
  assert.doesNotMatch(result.summary, /NOTE-003/);

  const single = rowOf(document, "NOTE-001");
  assert.deepEqual(labels(single), ["作る"]);
  assert.equal(single.querySelector(".proof details"), null);
  assert.equal(single.querySelector(".behaviour summary").textContent, "テストが 1 件の項目。");
  assert.equal(single.querySelector(".id").href, `${BLOB}/docs/spec/note.md#L3`);
  assert.equal(single.querySelector(".proof a").href, `${BLOB}/src/App.test.tsx#L1`);

  const none = rowOf(document, "NOTE-002");
  assert.equal(none.querySelector(".proof").textContent, "なし");
  assert.match(none.querySelector(".how").textContent, /テストがない.*E2E のテストがない/);

  const many = rowOf(document, "NOTE-004");
  assert.equal(many.querySelector(".proof summary").textContent, "ほか 2 件");
  // 日本語の名前のテストを、英語の関数名だけのテストより先に並べる
  assert.deepEqual(labels(many).at(-1), "english_name_only");
  assert.ok(labels(many).includes("日本語の説明がある。"));
  // 空行の後に続く文も、次の項目までの全部の行を出す
  assert.deepEqual(
    [...many.querySelectorAll(".behaviour p")].map((p) => p.textContent),
    ["テストが 3 件の項目。", "字下げした続きの文。", ...CONTINUATION.map((line) => line.trim()).filter(Boolean)],
  );

  const manual = rowOf(document, "NOTE-005");
  assert.deepEqual(labels(manual), ["A-1. 起動"]);
  assert.equal(manual.querySelector(".proof a").href, `${BLOB}/docs/release-checklist.md#L5`);

  assert.deepEqual(rowIds(sectionRows(document, "manual-only")), ["NOTE-005", "NOTE-007"]);
  assert.deepEqual(rowIds(sectionRows(document, "unchecked")), ["NOTE-002", "NOTE-006", "NOTE-007", "NOTE-008"]);
  assert.match(rowOf(document, "NOTE-007").querySelector(".how").textContent, /チェックリストに載っていない/);
  assert.equal(rowOf(document, "NOTE-008").querySelector(".how .none").textContent, "E2E のテストがない");

  const places = rowOf(document, "NOTE-009");
  assert.deepEqual(
    [...places.querySelectorAll(".proof li")].map((li) => [li.querySelector(".kind").textContent, li.querySelector("a").textContent]),
    [
      ["本体の命令", "命令を受ける。"],
      ["画面操作", "画面で開く"],
    ],
  );
  assert.equal(places.querySelector(".how .none"), null);
  // 見出しより後の文は、項目の文に含めない
  assert.equal(places.querySelector(".behaviour").textContent, "本体の命令と画面操作のテストがある項目。");
  assert.equal(single.querySelector(".proof .kind").textContent, "内部");
  assert.deepEqual(
    [...document.querySelectorAll("nav a")].map((a) => a.getAttribute("href")),
    ["#manual-only", "#unchecked", "#areas"],
  );
});

test("チェックリストの索引の表は手順として並べず、表にしか無い項目だけは表の節を出す", () => {
  const root = sample({
    "docs/release-checklist.md":
      "# チェックリスト\n\n### A-1. 起動（約 5 分）\n\n対応: NOTE-005\n\n## 対応する仕様の一覧\n\n| 手順 | 仕様の ID |\n| --- | --- |\n| A-1 起動 | NOTE-005、NOTE-007 |\n",
  });
  const document = page(run(root).html);
  assert.deepEqual(labels(rowOf(document, "NOTE-005")), ["A-1. 起動"]);
  assert.deepEqual(labels(rowOf(document, "NOTE-007")), ["対応する仕様の一覧"]);
  assert.doesNotMatch(rowOf(document, "NOTE-007").querySelector(".how").textContent, /載っていない/);
});

test("件数の表は、項目とテストの数を出し、Summary と HTML で同じ値になる", () => {
  const result = run(sample());
  const expected = {
    仕様の項目: "8",
    自動テストで確かめるもの: "5",
    実機で確かめるもの: "2",
    "うち、実機だけで確かめるもの": "2",
    確かめていないもの: "4",
    "テスト（うち、仕様の ID が付いているもの）": "7（7）",
  };
  assert.deepEqual(htmlCounts(page(result.html)), expected);
  assert.deepEqual(summaryCounts(result.summary), expected);
  const rendered = renderMarkdown(result.summary);
  assert.equal(rendered.querySelectorAll("details").length, 3);
  assert.match(rendered.body.textContent, /実機だけで確かめる項目（2 件）[\s\S]*確かめていない項目（4 件）[\s\S]*ノート（8 件）/);
});

test("このリポジトリで、項目の数とテストの数が、check-spec-coverage.mjs の数えた数と一致する", () => {
  const out = mkdtempSync(join(tmpdir(), "spec-report-"));
  dirs.push(out);
  const env = { ...process.env, GITHUB_ACTIONS: "", GITHUB_STEP_SUMMARY: join(out, "check.md") };
  const checker = spawnSync(process.execPath, [CHECKER, "--root", ROOT], { encoding: "utf8", env });
  const number = (name) => new RegExp(`^\\| ${name}[^|]*\\| (\\d+(?:（\\d+）)?) \\|`, "m").exec(checker.stdout)[1];
  const report = spawnSync(process.execPath, [SCRIPT, "--root", ROOT, "--out", join(out, "report.html")], {
    encoding: "utf8",
    env: { ...env, GITHUB_STEP_SUMMARY: join(out, "report.md") },
  });
  assert.equal(report.status, 0, report.stderr);
  const document = page(readFileSync(join(out, "report.html"), "utf8"));
  const counts = htmlCounts(document);
  assert.equal(counts["仕様の項目"], number("仕様の項目"));
  assert.equal(counts["テスト（うち、仕様の ID が付いているもの）"], number("テスト（うち"));
  assert.equal(areaRows(document).length, Number(number("仕様の項目")));
  assert.equal(counts["実機で確かめるもの"], String(checkRepository({ root: ROOT }).summary.manual));
  // 行に並ぶテスト（実機の手順を除く）は、重複を除くと、仕様の ID が付いたテストの数になる
  const listed = areaRows(document)
    .flatMap((row) => [...row.querySelectorAll(".proof li")])
    .filter((li) => li.querySelector(".kind").textContent !== "実機")
    .map((li) => li.querySelector("a").href);
  assert.equal(new Set(listed).size, Number(/（(\d+)）/.exec(number("テスト（うち"))[1]));
  assert.deepEqual(summaryCounts(readFileSync(join(out, "report.md"), "utf8")), counts);
});

test("このリポジトリで、項目ごとの行の数が、仕様のファイルの行の数と一致する", () => {
  const specDir = join(ROOT, "docs/spec");
  const expected = {};
  for (const name of readdirSync(specDir).filter((file) => file.endsWith(".md") && file !== "README.md")) {
    // 字下げしていない行ごとに区切ると、項目の行で始まる区切りが、項目の範囲になる
    for (const block of readFileSync(join(specDir, name), "utf8").replaceAll("\r\n", "\n").split(/\n(?=\S)/)) {
      const itemId = /^- \*\*([A-Z]{3,4}-\d{3})\*\*/.exec(block)?.[1];
      if (itemId) expected[itemId] = block.split("\n").filter((line) => line.trim()).length;
    }
  }
  const items = readReport(ROOT).areas.flatMap((area) => area.items);
  assert.deepEqual(Object.fromEntries(items.map((item) => [item.id, item.paragraphs.length])), expected);
});

test("テストの名前と仕様の文は、HTML と Markdown の記号をエスケープする", () => {
  const name = 'a <script>alert(1)</script> & "b" | c @someone [x](y) `d`\ne';
  const root = sample({
    "docs/spec/note.md": [
      "# NOTE: ノート <b>&",
      "",
      "- **NOTE-001** ［単体］ <script>x</script> <b>y</b> & a|b `<i>|</i>` [悪いリンク](javascript:alert(1)) [説明](../guide.md) *強調しない*。",
      "",
    ].join("\n"),
    "docs/spec/README.md": "# 仕様一覧\n",
    "docs/spec/retired.txt": "",
    "docs/release-checklist.md": "",
    "crates/core/src/notes.rs": rustTest([`${id("NOTE-001")} Vec<script> と a&b の扱い。`], "f"),
    "src/App.test.tsx": `${"it"}(\`${id("NOTE-001")} ${name.replaceAll("`", "\\`")}\`, () => {});\n`,
  });
  const result = run(root);
  assert.equal(result.status, 0, result.stderr);

  assert.doesNotMatch(result.html, /<script/i);
  const document = page(result.html);
  const row = rowOf(document, "NOTE-001");
  assert.deepEqual(labels(row).sort(), ["Vec<script> と a&b の扱い。", name].sort());
  assert.match(row.querySelector(".behaviour").textContent, /<script>x<\/script> <b>y<\/b> & a\|b <i>\|<\/i> /);
  assert.equal(row.querySelector(".behaviour code").textContent, "<i>|</i>");
  assert.deepEqual(
    [...row.querySelectorAll(".behaviour a")].map((a) => a.href),
    ["https://github.example/owner/repo/blob/" + SHA + "/docs/guide.md"],
  );

  const rendered = renderMarkdown(result.summary);
  assert.equal(rendered.querySelector("script, b, i"), null);
  const cells = [...rendered.querySelectorAll("details:last-of-type tbody tr")].map((tr) => [...tr.cells].map((td) => td.textContent));
  assert.equal(cells.length, 1);
  assert.equal(cells[0].length, 4);
  assert.equal(cells[0][1], '<script>x</script> <b>y</b> & a|b <i>|</i> 悪いリンク 説明 *強調しない*。');
  assert.match(cells[0][3], /、ほか 1 件$/);
  assert.equal(rendered.querySelector('a[href^="javascript"]'), null);
  const links = [...rendered.querySelectorAll("details:last-of-type tbody tr td:last-child a")].map((a) => a.textContent);
  assert.equal(links.length, 1);
  assert.ok(["Vec<script> と a&b の扱い。", name.replace("\n", " ")].includes(links[0]), links[0]);
});

test("CRLF の改行で取り出したファイルでも、同じ一覧になる", () => {
  const lf = sample();
  const crlf = sample();
  for (const path of ["docs/spec/README.md", "docs/spec/note.md", "docs/release-checklist.md", "crates/core/src/notes.rs", "src/App.test.tsx"]) {
    writeFileSync(join(crlf, path), readFileSync(join(crlf, path), "utf8").replaceAll("\n", "\r\n"));
  }
  const expected = run(lf);
  const actual = run(crlf);
  assert.equal(actual.status, 0, actual.stderr);
  assert.equal(actual.html, expected.html);
  assert.equal(actual.summary, expected.summary);
});

test("領域は README の表の順に並べ、表に無いファイルは末尾に出す", () => {
  const root = sample({
    "docs/spec/README.md": "## 領域\n\n| 接頭辞 | 領域 |\n| --- | --- |\n| REC | [録音](rec.md) |\n| NOTE | [ノート](note.md) |\n",
    "docs/spec/rec.md": "# REC: 録音\n\n- **REC-001** ［未検証］ A。\n",
    "docs/spec/abc.md": "# ABC: 表に無い領域\n\n- **ABC-001** ［未検証］ B。\n",
  });
  const result = run(root);
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(
    [...page(result.html).querySelectorAll("details.area > summary")].map((s) => s.textContent),
    ["録音（1 件）", "ノート（8 件）", "表に無い領域（1 件）"],
  );
});

/** 検査で問題が見つかったときに、一覧の先頭に出す文 */
const problemNote = (count) => `検査で ${count} 件の問題が見つかりました。一覧に出ていない項目やテストがある可能性があります。`;

test("検査が失敗する状態でも一覧を作り、HTML の先頭と Summary に問題の件数を出す", () => {
  const root = sample({
    "docs/spec/note.md": "# NOTE\n\n- **NOTE-001** ［単体］ A。\n- **NOTE-001** ［単体］ 重複。\n- **NOTE-002** 形が違う。\n",
    "src/App.test.tsx": jsTest(`${id("NOTE-009")} 一覧に無い ID`),
    "crates/core/src/notes.rs": "",
    "docs/release-checklist.md": "",
  });
  const { length } = checkRepository({ root }).problems;
  assert.notEqual(length, 0);
  const result = run(root);
  assert.equal(result.status, 0, result.stderr);
  const document = page(result.html);
  assert.deepEqual(rowIds(areaRows(document)), ["NOTE-001"]);
  assert.deepEqual(rowIds(sectionRows(document, "unchecked")), ["NOTE-001"]);
  assert.equal(document.querySelector("h1").nextElementSibling.textContent, problemNote(length));
  assert.ok(result.summary.split("| 区分")[0].includes(problemNote(length)), result.summary);
});

test("検査で問題が無いときは、問題の件数を出さない", () => {
  const root = sample({
    "docs/spec/note.md": "# NOTE\n\n- **NOTE-001** ［単体］ A。\n",
    "docs/spec/retired.txt": "",
    "docs/release-checklist.md": "",
    "crates/core/src/notes.rs": "",
    "src-tauri/src/commands.rs": "",
    "e2e/specs/notes.e2e.ts": "",
    "src/App.test.tsx": jsTest(`${id("NOTE-001")} 作る`),
  });
  assert.equal(checkRepository({ root }).problems.length, 0);
  const result = run(root);
  assert.equal(result.status, 0, result.stderr);
  assert.doesNotMatch(result.html, /件の問題が見つかりました/);
  assert.doesNotMatch(result.summary, /件の問題が見つかりました/);
});

test("仕様の項目が 0 件のときと、仕様を読めないときは、一覧を作らずに失敗する", () => {
  for (const [root, message] of [
    [makeRepo({ "docs/spec/note.md": "# NOTE\n" }), /仕様の項目がありません/],
    [makeRepo({ "README.md": "" }), /docs[\\/]spec を読めません/],
  ]) {
    const result = run(root);
    assert.equal(result.status, 1);
    assert.match(result.stderr, message);
    assert.equal(result.html, null);
    assert.equal(result.summary, null);
  }
});

test("Summary の上限を超えるときは、全体の数だけを出し、HTML を見るよう書く", () => {
  const root = sample({ "docs/spec/note.md": `# NOTE\n\n- **NOTE-001** ［単体］ ${"長".repeat(SUMMARY_LIMIT / 3)}。\n` });
  const result = run(root);
  assert.equal(result.status, 0, result.stderr);
  assert.ok(Buffer.byteLength(result.summary) < 2000);
  assert.equal(summaryCounts(result.summary)["仕様の項目"], "1");
  assert.doesNotMatch(result.summary, /<details>|NOTE-001/);
  assert.match(result.summary, /spec-report\.html/);
  // 件数だけにするときも、検査の問題の件数は出す
  assert.ok(result.summary.includes(problemNote(checkRepository({ root }).problems.length)), result.summary);
  assert.match(result.html, /NOTE-001/);
});

test("Summary が上限ちょうどの大きさなら、項目の一覧も出す", () => {
  assert.equal(SUMMARY_LIMIT, 1024 * 1024);
  const report = readReport(sample());
  const full = renderSummary(report, LINKS, Number.POSITIVE_INFINITY);
  assert.equal(renderSummary(report, LINKS, Buffer.byteLength(full)), full);
  assert.doesNotMatch(renderSummary(report, LINKS, Buffer.byteLength(full) - 1), /<details>/);
});

test("手元で実行すると、Summary は書かずに、git のコミットと origin へのリンクを持つ HTML を作る", () => {
  const root = sample();
  const git = (...args) => spawnSync("git", ["-C", root, "-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { encoding: "utf8" });
  git("init", "-q");
  git("remote", "add", "origin", "git@github.com:owner/repo.git");
  git("add", ".");
  git("-c", "commit.gpgsign=false", "commit", "-q", "-m", "init");
  const sha = git("rev-parse", "HEAD").stdout.trim();
  assert.deepEqual(commitLinks(root, {}), { repoUrl: "https://github.com/owner/repo", sha });
  git("remote", "set-url", "origin", "https://github.com/owner/repo.git");
  assert.deepEqual(commitLinks(root, {}), { repoUrl: "https://github.com/owner/repo", sha });

  const result = run(root, { GITHUB_STEP_SUMMARY: "", GITHUB_SERVER_URL: "", GITHUB_REPOSITORY: "", GITHUB_SHA: "" });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.summary, null);
  assert.match(result.html, new RegExp(`https://github\\.com/owner/repo/blob/${sha}/docs/spec/note\\.md#L3`));
});

test("HTML は外部のファイルを読まない", () => {
  const { html } = run(sample());
  const document = page(html);
  assert.equal(document.querySelector("script, link, img, iframe, object, embed, video, audio, source"), null);
  assert.doesNotMatch(document.querySelector("style").textContent, /url\(|@import/);
});

test("ci.yml は、検査のすぐ後に一覧を作り、秘密の値を使わずに、ジョブの最後で 14 日間保存する", () => {
  const workflow = readFileSync(join(ROOT, ".github/workflows/ci.yml"), "utf8").replaceAll("\r\n", "\n");
  const steps = workflow.split(/\n(?=      - )/).map((step) => step.replace(/^\s*#.*\n?/gm, "").trimEnd());
  const check = steps.findIndex((step) => step.includes("run: node scripts/check-spec-coverage.mjs"));
  assert.match(steps[check], /\n        id: spec-check\n/);
  const report = steps[check + 1];
  // 保存に失敗しても後のテストが実行されるよう、保存はジョブの最後に置く
  const upload = steps.at(-1);

  assert.match(report, /\n        run: node scripts\/spec-report\.mjs$/);
  assert.match(report, /\n        id: spec-report\n/);
  // 検査が成功しても失敗しても作り、検査まで進まなかったときと取り消したときは作らない
  assert.match(report, /\n        if: \$\{\{ !cancelled\(\) && steps\.spec-check\.outcome != 'skipped' \}\}\n/);
  assert.match(upload, /\n        if: \$\{\{ !cancelled\(\) && steps\.spec-report\.outcome == 'success' \}\}\n/);
  assert.match(upload, /uses: actions\/upload-artifact@[\da-f]{40}/);
  // overwrite は name の名前の成果物を消す。archive: false の成果物の名前はファイル名のため、name をそろえる
  for (const line of [
    "name: spec-report.html",
    "path: target/spec-report.html",
    "archive: false",
    "overwrite: true",
    "if-no-files-found: error",
    "retention-days: 14",
  ]) {
    assert.ok(upload.includes(`\n          ${line}`), line);
  }
  assert.doesNotMatch([steps[check], report, upload].join("\n"), /secrets\.|github\.token|env:|continue-on-error/);
});
