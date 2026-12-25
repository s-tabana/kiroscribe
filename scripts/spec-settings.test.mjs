// 検査の設定と、ほかのリポジトリへの写しの確認。見本の番号を含むため、仕様とテストの対応の検査では読まない（設定の sampleTestFiles）

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, posix } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { checkRepository, formatSummary, parsePending, parseUntested, scanTests } from "./check-spec-coverage.mjs";
import { checkDevices } from "./device-checks.mjs";
import { completeConfig, loadConfig } from "./lib/spec-settings.mjs";
import { compareRepository, renderDiff } from "./spec-diff.mjs";
import { readReport, renderHtml, renderSummary } from "./spec-report.mjs";

const SCRIPTS = fileURLToPath(new URL(".", import.meta.url));

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function makeDir(files) {
  const root = mkdtempSync(join(tmpdir(), "spec-settings-"));
  dirs.push(root);
  for (const [path, content] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), content);
  }
  return root;
}

const lines = (...all) => `${all.join("\n")}\n`;

/** 仕様とテストの置き場所、種類の名前、テストの層が、このリポジトリと違う設定 */
const CONFIG = {
  specDir: "app/spec",
  pendingFile: "app/spec/pending.txt",
  retiredFile: "app/spec/retired.txt",
  longItemsFile: "app/spec/long-items.txt",
  untestedFile: "app/spec/untested.txt",
  checklistFile: "app/device.md",
  areas: { unit: "手元", device: "端末", answer: "回答" },
  testGroups: {
    unit: { kinds: ["部品"], areas: ["unit"], label: "テスト", declared: true },
    device: { kinds: ["端末"], areas: ["device"], label: "端末のテスト", place: "app/device/" },
    answer: { kinds: ["回答"], areas: ["answer"], label: "AI の回答の確認", place: "app/answer/" },
  },
  checklistKind: "目視",
  deviceCheck: {
    recordFile: "app/device.csv",
    heading: /^手順 \d+: (.+)$/,
    specs: /^確かめる番号は (.+)$/,
    versionTag: /^app-(\d+\.\d+)$/,
    versionFile: "app/build.gradle.kts",
    version: /versionName = "([^"]+)"/,
  },
  testRoots: [
    { dir: "app/unit", area: "unit", readers: [[/\.kt$/, "kotlin"], [/\.sh$/, "bash"]] },
    { dir: "app/device", area: "device", readers: [[/\.kt$/, "kotlin"]] },
    { dir: "app/answer", area: "answer", readers: [[/\.txt$/, (text) => text.split("\n").filter(Boolean).map((name, index) => ({ name, line: index + 1 }))]] },
  ],
  productDirs: ["app/main"],
};

/** 正規表現と関数を含む設定を、設定ファイルの中身にする */
function configSource(config) {
  const source = (value) => {
    if (value instanceof RegExp || typeof value === "function") return String(value);
    if (Array.isArray(value)) return `[${value.map(source).join(", ")}]`;
    if (typeof value !== "object" || value === null) return JSON.stringify(value);
    return `{ ${Object.entries(value).map(([key, entry]) => `${JSON.stringify(key)}: ${source(entry)}`).join(", ")} }`;
  };
  return `export const SPEC_CONFIG = ${source(config)};\n`;
}

/** CONFIG で調べると問題の無い、仮のリポジトリ */
const FILES = {
  "app/spec/cart.md": lines(
    "# CART: かご",
    "",
    "- **CART-001** ［部品］ 品物を足す。",
    "- **CART-002** ［部品・端末］ かごを開く。",
    "- **CART-003** ［回答］ 品物を提案する。",
    "- **CART-004** ［目視］ 紙に印刷する。",
  ),
  "app/device.md": lines("# 手順", "", "## 手順 1: 印刷", "", "印刷する。", "", "確かめる番号は CART-004"),
  "app/device.csv": lines("手順,版,日付,結果"),
  "app/build.gradle.kts": lines("android {", '    versionName = "1.1"', "}"),
  "app/unit/CartTest.kt": lines("class CartTest {", "    // [CART-001] 品物を足せる。", "    @Test fun add() {}", "}"),
  "app/unit/open.sh": lines("# [CART-002]", "test_open() {", "  :", "}"),
  "app/device/OpenTest.kt": lines("class OpenTest {", "    // [CART-002]", "    @Test fun open() {}", "}"),
  "app/answer/cases.txt": lines("[CART-003] 近い品物を選ぶ"),
};

const config = completeConfig(CONFIG);
const without = (...names) => Object.fromEntries(Object.entries(CONFIG).filter(([name]) => !names.includes(name)));

// ---- 種類とテストの層の名前 ----

test("種類とテストの層の名前を設定で決めると、その名前で結び付きを確かめ、件数と一覧に出す", () => {
  const root = makeDir(FILES);
  const { problems, summary } = checkRepository({ root, config });
  assert.deepEqual(problems, []);
  assert.deepEqual([summary.total, summary.automated, summary.covered, summary.manual, summary.tests], [4, 3, 3, 1, 4]);

  const table = formatSummary(summary, config);
  assert.match(table, /\| 自動テストの対象（種類に 部品・端末・回答 がある項目） \| 3 \|/);
  assert.match(table, /\| 　参照するテストがない（unit） \| 0 \|\n\| 　端末のテストがない（device） \| 0 \|\n\| 　AI の回答の確認がない（answer） \| 0 \|/);
  assert.match(table, /\| 目視（実機チェックリストで確かめる項目） \| 1 \|\n\| 　うち、目視だけの項目 \| 1 \|/);
  // 決めていない種類（未検証）は、件数にも出さない
  assert.doesNotMatch(table, /未検証|手動|E2E/);

  const report = readReport(root, config);
  assert.deepEqual(report.unchecked, []);
  const html = renderHtml(report, { repoUrl: "https://github.example/o/r", sha: "0".repeat(40) });
  assert.match(html, /<span class="kind">手元<\/span> <a [^>]*>品物を足せる。<\/a>/);
  assert.match(html, /<span class="kind">端末<\/span> <a [^>]*>open<\/a>/);
  assert.match(html, /<span class="kind">回答<\/span> <a [^>]*>近い品物を選ぶ<\/a>/);
  assert.doesNotMatch(html, /画面操作|本体の命令/);
});

test("設定で決めた区分ごとに、足りないテスト・知らない種類・未対応の一覧の誤りを知らせる", () => {
  const root = makeDir({
    ...FILES,
    "app/spec/cart.md": lines(
      "# CART: かご",
      "",
      "- **CART-001** ［部品］ 品物を足す。",
      "- **CART-002** ［部品・端末］ かごを開く。",
      "- **CART-003** ［回答］ 品物を提案する。",
      "- **CART-004** ［目視］ 紙に印刷する。",
      "- **CART-005** ［手動］ 知らない種類。",
    ),
    "app/unit/CartTest.kt": lines("class CartTest {", "    // [CART-004]", "    @Test fun print() {}", "}"),
    "app/device/OpenTest.kt": "",
    "app/answer/cases.txt": "",
    "app/spec/pending.txt": lines("CART-002 unit", "CART-003 answer", "CART-001 e2e"),
  });
  const options = { root, config, strict: true };
  assert.deepEqual(checkRepository(options).problems, [
    "app/spec/cart.md:7 CART-005 の種類「手動」は使えません（部品・端末・回答・目視 のどれか）",
    "app/spec/pending.txt:3 行の形が違います（「ID 区分」。区分は unit・device・answer のどれか）: CART-001 e2e",
    "CART-001［部品］を参照するテストがありません（app/spec/cart.md:3）",
    "CART-002 は未対応の一覧（unit）に載っていますが、参照するテストがあります。一覧から消してください",
    "CART-002［部品・端末］を参照する端末のテスト（app/device/ の下）がありません（app/spec/cart.md:4）",
    "CART-004［目視］をテストが参照しています。仕様一覧の種類に「部品」を足してください",
    "CART-003 が未対応です（app/answer/ のテストからの参照がない）",
  ]);
  assert.equal(parseUntested("CART-001 端末\nCART-002 E2E\n", config).problems.length, 1);
  assert.equal(parsePending("CART-001 device\n", config).problems.length, 0);
});

test("このリポジトリの設定の種類と区分は、仕様一覧の「項目の読み方」と同じ並びにする", () => {
  const current = loadConfig();
  assert.deepEqual(current.kinds, ["単体", "結合", "E2E", "手動", "未検証"]);
  assert.deepEqual(current.automatedKinds, ["単体", "結合", "E2E"]);
  assert.deepEqual(Object.keys(current.testGroups), ["test", "tauri", "e2e"]);
});

test("Kotlin の @Ignore と bash: 数えないテストの番号は結び付かない番号にせず、離れたコメントと補助の関数の番号は失敗にする", () => {
  const root = makeDir({
    ...FILES,
    "app/unit/IgnoreTest.kt": lines(
      "class IgnoreTest {",
      "    // [CART-001]",
      "    @Ignore",
      '    @Test fun skipped() { log("[CART-001]") }',
      "    // [CART-001] 補助の関数",
      "    fun helper() {}",
      "    // [CART-001]",
      "    @Test fun counted() {",
      '        log("[CART-002]")',
      "    }",
      "}",
      '@Ignore("[CART-001]")',
      "class Skipped {",
      "    // [CART-001]",
      "    @Test fun inside() {}",
      "}",
    ),
    "app/unit/save.sh": lines("# [CART-001] 離れたコメント", "", "# [CART-002]", "test_save() {", '  echo "[CART-003]" # [CART-004]', "}"),
  });
  assert.deepEqual(
    checkRepository({ root, config }).problems.map((problem) => problem.split(" が、")[0]),
    ["app/unit/IgnoreTest.kt:5 番号 [CART-001]", "app/unit/save.sh:1 番号 [CART-001]"],
  );
});

test("読み取りの関数（設定）で読むファイルの番号は、結び付かない番号の確認の対象にしない", () => {
  const root = makeDir({ ...FILES, "app/answer/cases.txt": lines("[CART-003] 近い品物を選ぶ") + "" });
  const reader = (text) => (text ? [{ name: "固定の名前", line: 1, ids: ["CART-003"] }] : []);
  const custom = completeConfig({ ...CONFIG, testRoots: [...CONFIG.testRoots.slice(0, 2), { dir: "app/answer", area: "answer", readers: [[/\.txt$/, reader]] }] });
  assert.deepEqual(checkRepository({ root, config: custom }).problems, []);
});

// ---- CI が毎回は動かさない区分 ----

const occasional = (name) => ({ ...CONFIG, testGroups: { ...CONFIG.testGroups, [name]: { ...CONFIG.testGroups[name], everyRun: false } } });

test("CI が毎回は動かさない区分（everyRun: false）の種類だけで確かめる項目を、件数で分けて出す", () => {
  const root = makeDir({
    ...FILES,
    "app/spec/cart.md": lines(
      "# CART: かご",
      "",
      "- **CART-001** ［部品］ 品物を足す。",
      "- **CART-002** ［部品・端末］ かごを開く。",
      "- **CART-003** ［回答］ 品物を提案する。",
      "- **CART-004** ［目視］ 紙に印刷する。",
      "- **CART-005** ［回答］ 品物を並べる。",
      "- **CART-006** ［部品・回答］ 品物を消す。",
    ),
    "app/unit/CartTest.kt": lines("class CartTest {", "    // [CART-001][CART-006]", "    @Test fun add() {}", "}"),
    "app/answer/cases.txt": lines("[CART-003] 近い品物を選ぶ", "[CART-006] 品物を消す"),
    "app/spec/pending.txt": lines("CART-005 answer"),
  });
  const settings = completeConfig(occasional("answer"));
  const { problems, summary } = checkRepository({ root, config: settings });
  assert.deepEqual(problems, []);
  const table = formatSummary(summary, settings);
  assert.match(table, /\| 自動テストの対象（種類に 部品・端末・回答 がある項目） \| 5 \|\n\| 　うち、自動テストの種類が CI の毎回は動かさないもの（回答）だけの項目 \| 2 \|\n/);
  assert.match(table, /\| テストあり（求めるテストがすべてそろっている項目） \| 4 \|\n\| 　うち、自動テストの種類が CI の毎回は動かさないもの（回答）だけの項目 \| 1 \|\n/);

  const report = readReport(root, settings);
  const markdown = renderSummary(report, { repoUrl: "https://github.example/o/r", sha: "0".repeat(40) });
  assert.match(markdown, /\| 自動テストで確かめるもの \| 5 \|\n\| 　うち、自動テストの種類が CI の毎回は動かさないもの（回答）だけのもの \| 2 \|\n/);

  // 区分を書かない設定は、行を足さない
  const plain = checkRepository({ root, config });
  assert.doesNotMatch(formatSummary(plain.summary, config), /毎回は動かさない/);
});

test("everyRun は true か false で書き、kinds のある区分にだけ書ける", () => {
  assert.throws(
    () => completeConfig({ ...CONFIG, testGroups: { ...CONFIG.testGroups, answer: { ...CONFIG.testGroups.answer, everyRun: "no" } } }),
    /testGroups の answer の everyRun は true か false にしてください/,
  );
  assert.throws(
    () => completeConfig({ ...CONFIG, testGroups: { ...CONFIG.testGroups, nested: { within: "unit", areas: ["unit"], label: "テスト", everyRun: false } } }),
    /testGroups の nested の everyRun は、kinds のある区分にだけ書けます/,
  );
});

// ---- 省ける設定 ----

test("実機で試した記録の設定（deviceCheck）を省くと、手動の番号は手順の文書のどこかにあればよく、一覧は設定が要ることを知らせる", () => {
  const anywhere = { ...FILES, "app/device.md": lines("# 手順", "", "## 印刷", "", "印刷する（CART-004）。") };
  assert.deepEqual(checkRepository({ root: makeDir(anywhere), config: completeConfig(without("deviceCheck")) }).problems, []);
  assert.match(checkRepository({ root: makeDir(anywhere), config }).problems.join(), /^CART-004［目視］が、実機チェックリスト（app\/device\.md）のどの手順の「対応」の行にもありません/);
  assert.throws(() => checkDevices({ root: makeDir(FILES), config: completeConfig(without("deviceCheck")) }), /設定に deviceCheck がありません/);
});

test("専用のワークフローの設定（liveApi）を省くと、ワークフローを調べず、#[ignore] のテストをどれも数えない", () => {
  const rust = { ...CONFIG, testRoots: [...CONFIG.testRoots, { dir: "app/core", area: "unit", readers: [[/\.rs$/, "rust"]] }] };
  const root = makeDir({ ...FILES, "app/core/live.rs": lines("// [CART-001]", "#[test]", '#[ignore = "live"]', "fn live() {}") });
  const names = (settings) => scanTests(root, settings).map(({ name }) => name);
  assert.deepEqual(checkRepository({ root, config: completeConfig(rust) }).problems, []);
  assert.ok(!names(completeConfig(rust)).includes("live"));

  const liveApi = { testFile: "app/core/live.rs", workflow: "live.yml", ignoreAttribute: '#[ignore = "live"]', testTarget: "live" };
  const live = completeConfig({ ...rust, liveApi });
  assert.ok(names(live).includes("live"));
  assert.match(checkRepository({ root, config: live }).problems.join("\n"), /^live\.yml を読めません/);
});

test("読まないフォルダは、決まったものに設定で足せる", () => {
  const sample = lines("class A {", "    // [CART-009]", "    @Test fun generated() {}", "}");
  const root = makeDir({
    ...FILES,
    "app/unit/build/tmp/A.kt": sample,
    "app/unit/.gradle/A.kt": sample,
    "app/unit/node_modules/A.kt": sample,
    "app/unit/builder/A.kt": lines("class A {", "    @Test fun builder() {}", "}"),
  });
  const files = (settings) => scanTests(root, completeConfig(settings)).map(({ file }) => file);
  assert.ok(files(CONFIG).includes("app/unit/build/tmp/A.kt"));
  const skipped = files({ ...CONFIG, skipDirs: ["build", ".gradle"] });
  assert.deepEqual(skipped.filter((file) => file.endsWith("/A.kt")), ["app/unit/builder/A.kt"]);
  assert.ok(!files(CONFIG).includes("app/unit/node_modules/A.kt"));
});

test("置き場所が重なっていても、同じテストは 1 回だけ数え、先に書いた置き場所の層にする", () => {
  const root = makeDir(FILES);
  const nested = completeConfig({ ...CONFIG, testRoots: [...CONFIG.testRoots, { dir: "app", area: "unit", readers: [[/\.kt$/, "kotlin"]] }] });
  assert.deepEqual(
    scanTests(root, nested).map(({ file, area }) => `${area} ${file}`),
    ["unit app/unit/CartTest.kt", "unit app/unit/open.sh", "device app/device/OpenTest.kt", "answer app/answer/cases.txt"],
  );
});

// ---- 読み取り方の要素ごとの層 ----

/** app/mixed に、手元のテストと回答の確認を並べて置く設定。回答の確認は、名前が .answer.kt のファイル */
const MIXED = {
  ...CONFIG,
  testRoots: [
    { dir: "app/mixed", area: "unit", readers: [[/\.answer\.kt$/, "kotlin", "answer"], [/\.kt$/, "kotlin"]] },
    { dir: "app/device", area: "device", readers: [[/\.kt$/, "kotlin", undefined]] },
  ],
};
const kotlin = (...ids) => lines("class A {", ...ids.flatMap((id, index) => [`    // [${id}]`, `    @Test fun t${index}() {}`]), "}");
const MIXED_FILES = {
  "app/spec/cart.md": FILES["app/spec/cart.md"],
  "app/device.md": FILES["app/device.md"],
  "app/mixed/CartTest.kt": kotlin("CART-001", "CART-002"),
  "app/mixed/Cart.answer.kt": kotlin("CART-003"),
  "app/device/OpenTest.kt": kotlin("CART-002"),
};

test("同じ置き場所のテストは、読み取り方の要素に書いた層で数え、求める層のテストが無い番号は失敗にする", () => {
  const mixed = completeConfig(MIXED);
  const root = makeDir(MIXED_FILES);
  assert.deepEqual(checkRepository({ root, config: mixed }).problems, []);
  assert.deepEqual(
    scanTests(root, mixed).map(({ file, area }) => `${area} ${file}`),
    ["answer app/mixed/Cart.answer.kt", "unit app/mixed/CartTest.kt", "unit app/mixed/CartTest.kt", "device app/device/OpenTest.kt"],
  );
  const html = renderHtml(readReport(root, mixed), { repoUrl: "https://github.example/o/r", sha: "0".repeat(40) });
  assert.match(html, /<span class="kind">回答<\/span> <a [^>]*Cart\.answer\.kt/);

  // 回答の確認を求める番号に手元のテストだけがあり、手元のテストを求める番号に回答の確認だけがある
  const swapped = makeDir({ ...MIXED_FILES, "app/mixed/CartTest.kt": kotlin("CART-003", "CART-002"), "app/mixed/Cart.answer.kt": kotlin("CART-001") });
  assert.deepEqual(checkRepository({ root: swapped, config: mixed }).problems, [
    "CART-001［部品］を参照するテストがありません（app/spec/cart.md:3）",
    "CART-003［回答］を参照する AI の回答の確認（app/answer/ の下）がありません（app/spec/cart.md:5）",
  ]);
  assert.deepEqual(
    readReport(swapped, mixed).unchecked.map(({ id, lacks }) => [id, lacks]),
    [["CART-001", ["テストがない"]], ["CART-003", ["AI の回答の確認がない"]]],
  );
});

test("1 つのファイルに 2 つ以上の要素が合うときは、先に書いた要素の層だけで、テストを 1 回数える", () => {
  const root = makeDir(MIXED_FILES);
  const scan = (...readers) => {
    const overlapping = completeConfig({
      ...CONFIG,
      testRoots: [
        { dir: "app/mixed", area: "device", readers },
        { dir: "app", area: "device", readers: [[/\.kt$/, "kotlin", "unit"]] },
      ],
    });
    const { summary } = checkRepository({ root, config: overlapping });
    assert.equal(summary.tests, 4);
    return scanTests(root, overlapping)
      .filter(({ file }) => file === "app/mixed/Cart.answer.kt")
      .map(({ area }) => area);
  };
  const answer = [/\.answer\.kt$/, "kotlin", "answer"];
  assert.deepEqual(scan(answer, [/\.kt$/, "kotlin", "unit"]), ["answer"]);
  assert.deepEqual(scan([/\.kt$/, "kotlin", "unit"], answer), ["unit"]);
  // 層を省いた要素が先に合うときは、置き場所の層にする
  assert.deepEqual(scan([/\.kt$/, "kotlin"], answer), ["device"]);
});

test("読み取り方の要素の層が areas に無いときは、置き場所と要素の順番を添えて、設定の誤りにする", () => {
  const withArea = (area) => () =>
    completeConfig({ ...CONFIG, testRoots: [{ dir: "app/unit", area: "unit", readers: [[/\.kt$/, "kotlin"], [/\.sh$/, "bash", area]] }] });
  assert.throws(withArea("web"), /（1 件）\n- testRoots の app\/unit の readers の 2 番目の層 web は、areas にありません$/);
  assert.throws(withArea(""), /の readers の 2 番目の層 "" は、areas にありません/);
  assert.throws(withArea(null), /の readers の 2 番目の層 null は、areas にありません/);
  assert.throws(withArea(["unit"]), /の readers の 2 番目の層 \["unit"\] は、areas にありません/);
});

// ---- 設定の誤り ----

test("設定の誤りは、項目の名前を添えてまとめて知らせる", () => {
  const messageOf = (settings) => {
    try {
      completeConfig(settings, "a.mjs");
    } catch (error) {
      return error.message;
    }
    return "";
  };
  assert.equal(messageOf(CONFIG), "");
  const cases = [
    [undefined, /SPEC_CONFIG という名前の、設定のオブジェクトを export してください/],
    [without("specDir", "testRoots"), /（2 件）\n- specDir がありません（パスの文字列）\n- testRoots がありません/],
    [{ ...CONFIG, skipDir: ["build"] }, /skipDir という項目はありません/],
    [{ ...CONFIG, skipDirs: "build" }, /skipDirs の形が違います/],
    [{ ...CONFIG, skipDirs: ["app/build"] }, /skipDirs の形が違います（フォルダの名前の配列（パスは書けない））/],
    [{ ...CONFIG, uncheckedHeadBranches: ["bundle"] }, /uncheckedHeadBranches の形が違います（正規表現の配列）/],
    [without("checklistFile"), /checklistFile も書いてください/],
    [without("checklistKind", "checklistFile"), /（1 件）\n- deviceCheck を書くときは、checklistKind と checklistFile も書いてください/],
    [{ ...CONFIG, unverifiedKind: "部品" }, /種類「部品」が 2 回書かれています/],
    [{ ...CONFIG, testGroups: { unit: { kinds: ["部品"], areas: ["web"], label: "テスト" } } }, /testGroups の unit の層 web は、areas にありません/],
    [{ ...CONFIG, testGroups: { unit: { within: "none", areas: ["unit"], label: "テスト" } } }, /testGroups の unit には、kinds（種類の配列）か、within/],
    [{ ...CONFIG, testRoots: [{ dir: "app/", area: "web", readers: [[/x/, "cobol"]] }] }, /（3 件）[^]*の dir は、[^]*の層 web は、[^]*の読み取り方 cobol はありません/],
  ];
  for (const [settings, expected] of cases) assert.match(messageOf(settings), expected);
});

test("リポジトリからのパスを書く項目は、どれも同じ形を求め、項目の名前と値を添えて知らせる", () => {
  const liveApi = { testFile: "app/live.rs", workflow: "live.yml", ignoreAttribute: '#[ignore = "live"]', testTarget: "live" };
  const full = { ...CONFIG, liveApi, sampleTestFiles: ["app/unit/Sample.kt"] };
  const places = {
    specDir: (path) => ({ specDir: path }),
    pendingFile: (path) => ({ pendingFile: path }),
    retiredFile: (path) => ({ retiredFile: path }),
    longItemsFile: (path) => ({ longItemsFile: path }),
    untestedFile: (path) => ({ untestedFile: path }),
    checklistFile: (path) => ({ checklistFile: path }),
    productDirs: (path) => ({ productDirs: ["app/main", path] }),
    sampleTestFiles: (path) => ({ sampleTestFiles: [path] }),
    "deviceCheck の recordFile": (path) => ({ deviceCheck: { ...CONFIG.deviceCheck, recordFile: path } }),
    "deviceCheck の versionFile": (path) => ({ deviceCheck: { ...CONFIG.deviceCheck, versionFile: path } }),
    "liveApi の testFile": (path) => ({ liveApi: { ...liveApi, testFile: path } }),
    "liveApi の workflow": (path) => ({ liveApi: { ...liveApi, workflow: path } }),
    "の dir": (path) => ({ testRoots: [{ ...CONFIG.testRoots[0], dir: path }] }),
  };
  completeConfig(full);
  completeConfig({ ...full, specDir: ".github/spec..v2" });
  for (const [name, change] of Object.entries(places)) {
    for (const path of ["/app", "app/", "app\\spec", "app//spec", ".", "./app", "app/./spec", "..", "app/../spec"]) {
      assert.throws(
        () => completeConfig({ ...full, ...change(path) }),
        (error) => error.message.includes("（1 件）") && error.message.includes(`${name} は、リポジトリのルートからのパス`) && error.message.includes(`値: ${JSON.stringify(path)}`),
        `${name}: ${path}`,
      );
    }
  }
});

test("testGroups の区分の値がオブジェクトでないときは、区分の名前を添えてまとめて知らせる", () => {
  for (const value of [null, undefined, "部品", 1, ["部品"]]) {
    assert.throws(
      () => completeConfig({ ...CONFIG, testGroups: { ...CONFIG.testGroups, broken: value, other: null } }),
      { name: "Error", message: /（2 件）\n- testGroups の broken の形が違います[^\n]*\n- testGroups の other の形が違います/ },
      String(value),
    );
  }
});

test("testRoots・liveApi・deviceCheck の中の値の型が違うときも、項目の名前を添えて知らせる", () => {
  const root = CONFIG.testRoots[0];
  const cases = [
    [{ testRoots: [null] }, /testRoots の形が違います/],
    [{ testRoots: [{}] }, /の dir は、[^]*の層 undefined は[^]*の readers は、/],
    [{ testRoots: [{ ...root, dir: 1, area: null }] }, /の dir は、[^]*の層 null は/],
    [{ testRoots: [{ ...root, readers: [null] }] }, /の readers は、/],
    [{ testRoots: [{ ...root, readers: [[/x/]] }] }, /の読み取り方 undefined はありません/],
    [{ liveApi: "live.yml" }, /liveApi の形が違います/],
    [{ liveApi: { testFile: null, workflow: 1, ignoreAttribute: [], testTarget: {} } }, /liveApi の形が違います/],
    [{ deviceCheck: "app/device.csv" }, /deviceCheck の形が違います/],
    [{ deviceCheck: { ...CONFIG.deviceCheck, recordFile: undefined } }, /deviceCheck の形が違います/],
    ...["heading", "specs", "versionTag", "version"].flatMap((key) =>
      // 文字列、かっこ（キャプチャ）の無い形、読むたびに始める位置が変わるフラグは使えない
      ["(.+)", /.+/, /(?:.+)/, /(.+)/g, /(.+)/y].map((value) => [{ deviceCheck: { ...CONFIG.deviceCheck, [key]: value } }, /deviceCheck の形が違います/]),
    ),
  ];
  for (const [change, expected] of cases) assert.throws(() => completeConfig({ ...CONFIG, ...change }), { name: "Error", message: expected });
});

// ---- 設定ファイルの場所と、ほかのリポジトリへの写し ----

const fileList = () =>
  readFileSync(join(SCRIPTS, "spec-files.txt"), "utf8")
    .split(/\r?\n/)
    .filter((line) => line && !line.startsWith("#"));

/** 検査のスクリプトを実行する。環境変数は、GitHub Actions の外と同じにする */
function run(script, args, cwd) {
  const env = { ...process.env, GITHUB_ACTIONS: "", GITHUB_STEP_SUMMARY: "", GITHUB_SERVER_URL: "https://github.example", GITHUB_REPOSITORY: "o/r", GITHUB_SHA: "0".repeat(40) };
  for (const name of ["PR_BODY", "PR_AUTHOR", "PR_BASE", "PR_HEAD"]) delete env[name];
  return spawnSync(process.execPath, [script, ...args], { encoding: "utf8", cwd, env });
}

/** 一覧のファイルだけを写した、仮のリポジトリ。extra は、足すファイル */
function copiedRepo(extra) {
  const root = makeDir({ ...FILES, ...extra });
  for (const file of fileList()) {
    mkdirSync(dirname(join(root, "ci/spec", file)), { recursive: true });
    cpSync(join(SCRIPTS, file), join(root, "ci/spec", file));
  }
  const git = (...args) => execFileSync("git", ["-C", root, "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", ...args], { stdio: "pipe" });
  git("init", "--quiet");
  git("add", "-A");
  git("commit", "--quiet", "-m", "base");
  return root;
}

test("一覧のファイルだけを写せば、設定ファイルを引数で渡して、4 つのスクリプトが動く", () => {
  const root = copiedRepo({ "ci/spec.config.mjs": configSource(CONFIG) });
  const config = ["--config", "ci/spec.config.mjs"];
  const check = run("ci/spec/check-spec-coverage.mjs", ["--strict", ...config], root);
  assert.equal(check.status, 0, check.stderr);
  assert.match(check.stdout, /\| 仕様の項目 \| 4 \|/);
  const diff = run("ci/spec/spec-diff.mjs", ["--base", "HEAD", ...config], root);
  assert.equal(diff.status, 0, diff.stderr);
  assert.match(diff.stdout, /足した番号は 0 件/);
  const report = run("ci/spec/spec-report.mjs", ["--out", "report.html", ...config], root);
  assert.equal(report.status, 0, report.stderr);
  const devices = run("ci/spec/device-checks.mjs", config, root);
  assert.equal(devices.status, 0, devices.stderr);
  assert.match(devices.stdout, /\n\| 手順 1: 印刷 \| 一度も試していない \| なし \| CART-004 \|\n/);

  // 設定ファイルが無ければ、理由を出して失敗にする
  const missing = run("ci/spec/check-spec-coverage.mjs", [], root);
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /^エラー: 設定ファイル .*spec-config\.mjs を読めません/);
  const wrong = run("ci/spec/spec-diff.mjs", ["--base", "HEAD", "--config", "ci/none.mjs"], root);
  assert.equal(wrong.status, 1);
  assert.match(wrong.stderr, /^エラー: 設定ファイル ci\/none\.mjs を読めません/);
});

test("--config を省くと、スクリプトの隣の lib/spec-config.mjs を使う", () => {
  const root = copiedRepo({ "ci/spec/lib/spec-config.mjs": configSource(CONFIG) });
  for (const [script, ...args] of [["check-spec-coverage.mjs"], ["spec-diff.mjs", "--base", "HEAD"], ["spec-report.mjs", "--out", "report.html"], ["device-checks.mjs"]]) {
    const result = run(`ci/spec/${script}`, args, root);
    assert.equal(result.status, 0, result.stderr);
  }
});

test("写す一覧は、4 つのスクリプトが読み込むファイルと同じで、Node.js の標準の部品のほかを使わない", () => {
  const found = new Set();
  const visit = (file) => {
    if (found.has(file)) return;
    found.add(file);
    const text = readFileSync(join(SCRIPTS, file), "utf8");
    for (const [, name] of text.matchAll(/(?:\bfrom|\bimport|\brequire)\s*\(?\s*["'`]([^"'`]+)["'`]/g)) {
      if (name.startsWith(".")) visit(posix.join(posix.dirname(file), name));
      else assert.match(name, /^node:/, `${file} の ${name}`);
    }
  };
  for (const file of ["check-spec-coverage.mjs", "spec-diff.mjs", "spec-report.mjs", "device-checks.mjs"]) visit(file);
  assert.deepEqual([...found].sort(), fileList().sort());
});

// ---- 変更の前と後の比較 ----

test("変更の前と後の比較も、設定で決めた場所・種類・読み取り方を使う", () => {
  const root = copiedRepo({});
  writeFileSync(
    join(root, "app/spec/cart.md"),
    FILES["app/spec/cart.md"].replace("品物を足す。", "品物を 10 個まで足す。").replace("紙に印刷する。", "紙に 2 部印刷する。"),
  );
  writeFileSync(join(root, "app/unit/open.sh"), FILES["app/unit/open.sh"].replace("  :", "  echo 1"));
  const { base, diff, problems, notes } = compareRepository({ root, base: "HEAD", body: "本文", config });
  assert.deepEqual(diff.changed, ["CART-001", "CART-004"]);
  assert.deepEqual(diff.unreadable, []);
  assert.deepEqual(diff.textOnly.map(({ id }) => id), ["CART-001", "CART-004"]);
  assert.match(problems[0], /製品のコードか app\/spec\/ を変えた PR には必要です/);
  const markdown = renderDiff(diff, base, notes, config);
  assert.match(markdown, /- テスト: `app\/unit\/CartTest\.kt:3`/);
  assert.match(markdown, /- テスト: ありません（目視。実機チェックリストで確かめる項目）/);
});

test("実機で試した記録の一覧も、設定で決めた手順の見出し・「対応」の行・版のタグ・版の番号の形を使う", () => {
  const root = copiedRepo({ "app/device.csv": lines("手順,版,日付,結果", "手順 1: 印刷,1.0,2026-12-01,合格") });
  const git = (...args) => execFileSync("git", ["-C", root, ...args], { stdio: "pipe" });
  const entry = () => {
    const { problems, entries } = checkDevices({ root, config });
    assert.deepEqual(problems, []);
    return entries.map(({ procedure, stepsChanged, changedIds }) => [procedure.name, stepsChanged, changedIds]);
  };
  assert.match(checkDevices({ root, config }).problems.join(), /^app\/device\.csv:2 版「1\.0」のタグがありません/);
  git("tag", "v1.0");
  assert.equal(checkDevices({ root, config }).problems.length, 1);
  git("tag", "app-1.0");
  assert.deepEqual(entry(), [["印刷", false, []]]);
  writeFileSync(join(root, "app/spec/cart.md"), FILES["app/spec/cart.md"].replace("紙に印刷する。", "紙に 2 部印刷する。"));
  writeFileSync(join(root, "app/device.md"), FILES["app/device.md"].replace("印刷する。", "2 部印刷する。"));
  assert.deepEqual(entry(), [["印刷", true, ["CART-004"]]]);
});
