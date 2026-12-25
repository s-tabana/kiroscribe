// 実機で試していない仕様の一覧と、記録の確認のテスト。見本の番号を含むため、仕様とテストの対応の検査では読まない（設定の sampleTestFiles）

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { parseProcedures, readSpec } from "./check-spec-coverage.mjs";
import { checkDevices, compareVersions, renderList } from "./device-checks.mjs";
import { loadConfig } from "./lib/spec-settings.mjs";

const SCRIPT = fileURLToPath(new URL("./device-checks.mjs", import.meta.url));
const ROOT = fileURLToPath(new URL("..", import.meta.url));

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

const lines = (...all) => `${all.join("\n")}\n`;

const SPEC = "docs/spec/note.md";
const CHECKLIST = "docs/release-checklist.md";
const RECORD = "docs/device-checks.csv";

const packageJson = (version) => `${JSON.stringify({ name: "app", version, dependencies: { version: "9.9.9" } }, null, 2)}\n`;
const record = (...rows) => ({ [RECORD]: lines("手順,版,日付,結果", ...rows) });
const spec = (...items) => ({ [SPEC]: lines("# NOTE: ノート", "", ...items) });
const checklist = (...content) => ({ [CHECKLIST]: lines("# 実機チェックリスト", "", ...content) });

const ITEMS = [
  "- **NOTE-001** ［手動］ 起動する。窓を出す。",
  "- **NOTE-002** ［単体・手動］ 録音する。",
  "  - 上限は 60 分",
  "- **NOTE-003** ［手動］ 送る。",
];
const START = ["## A-1. 起動（5 分）", "", "1. 起動する。", "2. 窓が出ることを確かめる。", "", "対応: NOTE-001"];
const REST = ["## A-2. 録音（約 10 分）", "", "録音する。", "", "対応: NOTE-002、NOTE-003"];

const BASE = {
  "package.json": packageJson("0.9.0"),
  ...spec(...ITEMS),
  ...checklist(...START, "", ...REST),
  ...record(),
};

function write(root, files) {
  for (const [path, content] of Object.entries(files)) {
    if (content === null) {
      rmSync(join(root, path));
      continue;
    }
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), content);
  }
}

function gitIn(root, ...args) {
  return execFileSync("git", ["-C", root, "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", ...args], {
    stdio: "pipe",
  });
}

/** releases（[版, 変えるファイル] の並び）を順にコミットしてタグを付け、changed を書いた仮のリポジトリ */
function repo(releases, changed = {}) {
  const root = mkdtempSync(join(tmpdir(), "device-checks-"));
  dirs.push(root);
  gitIn(root, "init", "--quiet");
  write(root, BASE);
  for (const [version, files = {}] of releases) {
    write(root, { "package.json": packageJson(version), ...files });
    gitIn(root, "add", "-A");
    gitIn(root, "commit", "--quiet", "--allow-empty", "-m", version);
    gitIn(root, "tag", `v${version}`);
  }
  write(root, changed);
  return root;
}

/** 0.9.0 と 0.10.0 を配布し、0.11.0 に上げるところ */
const next = (changed) => repo([["0.9.0"], ["0.10.0"]], { "package.json": packageJson("0.11.0"), ...changed });

/** 一覧に出る手順の名前 → 理由。出ない手順は含めない */
function listOf(root, options = {}) {
  const { problems, entries, current } = checkDevices({ root, ...options });
  assert.deepEqual(problems, []);
  const rows = renderList(entries, current).split("\n").filter((line) => /^\| (?!手順|---)/.test(line));
  return Object.fromEntries(rows.map((row) => row.split(" | ")).map(([title, reason]) => [title.replace(/^\| /, ""), reason]));
}

const problemsOf = (rows, changed = {}) => checkDevices({ root: next({ ...record(...rows), ...changed }) }).problems;

// ---- 一覧に出る場合 ----

test("一度も試していない手順を、対応する番号を添えて、すべて一覧に出す", () => {
  const { entries, current } = checkDevices({ root: next({}) });
  const markdown = renderList(entries, current);
  assert.match(markdown, /「対応」の行がある手順 2 件のうち、2 件が当てはまります/);
  assert.match(markdown, /\n\| A-1\. 起動（5 分） \| 一度も試していない \| なし \| NOTE-001 \|\n\| A-2\. 録音（約 10 分） \| 一度も試していない \| なし \| NOTE-002、NOTE-003 \|\n/);
});

test("1 つ前の版で合格し、手順も文も変わっていなければ、一覧に出さない", () => {
  const root = next(record("起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格"));
  assert.deepEqual(listOf(root), {});
  const { entries, current } = checkDevices({ root });
  assert.match(renderList(entries, current), /2 件のうち、0 件が当てはまります[^]*\n当てはまる手順はありません。\n$/);
});

test("最後に試した版の後に手順が変わったものを出し、変わっていない手順は出さない", () => {
  const records = record("起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格");
  const changedTo = (...start) => listOf(next({ ...records, ...checklist(...start, "", ...REST) }));
  const changed = { "A-1. 起動（5 分）": "試した後に手順が変わった" };
  assert.deepEqual(changedTo(...START.map((line) => line.replace("窓が出る", "窓が 2 つ出る"))), changed);
  assert.deepEqual(changedTo(START[0], "", START[3], START[2], "", START[5]), changed);
  // 「対応」の行の無い小見出しの節は、手順の一部として比べる
  assert.deepEqual(changedTo(...START, "", "### 後片付け", "", "消す。"), changed);
});

test("空白・改行・番号の表記・「対応」の行の番号の順番・見出しの番号と時間だけの違いは、手順が変わったことにしない", () => {
  const before = checklist("## A-1. 起動（5 分）", "", "1. 起動する。続けて（NOTE-001）、窓が出ることを確かめる。", "   NOTE-001、NOTE-002 を見る。", "", "対応: NOTE-001、NOTE-002");
  const after = checklist("## A-3. 起動（約 8 分、うち待ち時間 2 分）", "", "1. 起動する。", "   続けて、窓が 出ることを確かめる。NOTE-001・[NOTE-002] を見る。", "", "", "対応する仕様は NOTE-002・NOTE-001。");
  const root = repo([["0.10.0", before]], { "package.json": packageJson("0.11.0"), ...after, ...record("起動,0.10.0,2026-12-01,合格") });
  assert.deepEqual(listOf(root), {});
});

test("最後に試した版の後に、対応する番号の文が変わったときは、変わった番号だけを出す", () => {
  const records = record("起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格");
  const changedTo = (...items) => listOf(next({ ...records, ...spec(...items) }));
  const [first, second, , third] = ITEMS;
  assert.deepEqual(changedTo(first, second, "  - 上限は 90 分", third.replace("送る。", "2 回送る。")), {
    "A-2. 録音（約 10 分）": "試した後に、文が変わったか、対応に加わった番号: NOTE-002、NOTE-003",
  });
  assert.deepEqual(changedTo(first.replace("窓を出す。", "窓を 2 つ出す。"), ...ITEMS.slice(1)), {
    "A-1. 起動（5 分）": "試した後に、文が変わったか、対応に加わった番号: NOTE-001",
  });
  // 空白、文の順番、番号だけのかっこの違いは、変わったことにしない
  assert.deepEqual(changedTo(first.replace("起動する。窓を出す。", "窓を 出す（NOTE-002）。起動する。"), ...ITEMS.slice(1)), {});
});

test("番号を分けた・まとめた・付け替えた場合は、同じ文が試した版の同じ手順の番号の文にあれば、変わっていないことにする", () => {
  const records = record("起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格");
  const split = [
    "- **NOTE-001** ［手動］ 起動する。",
    "- **NOTE-002** ［手動］ 録音する。送る。",
    "- **NOTE-004** ［手動］ 窓を出す。",
    "- **NOTE-005** ［手動］ 上限は 60 分",
  ];
  const steps = (ids) => checklist(...START.slice(0, 5), `対応: ${ids}`, "", ...REST.slice(0, 4), "対応: NOTE-002、NOTE-005");
  assert.deepEqual(listOf(next({ ...records, ...spec(...split), ...steps("NOTE-001、NOTE-004") })), {});
  // 分けたときに文を変えた場合は、文を足した番号と、前の文が無くなった番号を出す
  const reworded = split.map((line) => line.replace("窓を出す。", "起動したときは、窓を出す。"));
  assert.deepEqual(listOf(next({ ...records, ...spec(...reworded), ...steps("NOTE-001、NOTE-004") })), {
    "A-1. 起動（5 分）": "試した後に、文が変わったか、対応に加わった番号: NOTE-001、NOTE-004",
  });
});

/** 両方の手順を 0.10.0 で合格にし、0.10.0 の仕様に tested を使って、今の仕様と手順を changed にする */
function listAfter(changed, { tested = ITEMS, rows = ["起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格"] } = {}) {
  const releases = [["0.10.0", spec(...tested)]];
  return listOf(repo(releases, { "package.json": packageJson("0.11.0"), ...record(...rows), ...changed }));
}

const startWith = (ids, rest = "NOTE-002、NOTE-003") => checklist(...START.slice(0, 5), `対応: ${ids}`, "", ...REST.slice(0, 4), `対応: ${rest}`);
const numbers = (ids) => `試した後に、文が変わったか、対応に加わった番号: ${ids}`;

test("自動テストだけだった番号を「手動」にして、合格した手順の「対応: 」の行に加えたときは、その番号を出す", () => {
  const changed = { ...spec(...ITEMS, "- **NOTE-004** ［単体・手動］ 保存する。"), ...startWith("NOTE-001、NOTE-004") };
  assert.deepEqual(listAfter(changed, { tested: [...ITEMS, "- **NOTE-004** ［単体］ 保存する。"] }), { "A-1. 起動（5 分）": numbers("NOTE-004") });
});

test("ほかの手順の番号を、合格した手順の「対応: 」の行に移したときは、その番号を出す", () => {
  const moved = startWith("NOTE-001、NOTE-003", "NOTE-002");
  // 移す前の手順が、合格した手順の場合と、試していない手順の場合
  assert.deepEqual(listAfter(moved), { "A-1. 起動（5 分）": numbers("NOTE-003") });
  assert.deepEqual(listAfter(moved, { rows: ["起動,0.10.0,2026-12-01,合格"] }), {
    "A-1. 起動（5 分）": numbers("NOTE-003"),
    "A-2. 録音（約 10 分）": "一度も試していない",
  });
});

test("紹介の段落と「説明」の節にあった文を、対応する番号の文にしたときは、その番号を出す", () => {
  const tested = ["ノートの仕様。", "", ...ITEMS, "", "## 説明", "", "失敗したときは知らせる。"];
  const [first, ...others] = ITEMS;
  for (const sentence of ["ノートの仕様。", "失敗したときは知らせる。"]) {
    assert.deepEqual(listAfter(spec(`${first}${sentence}`, ...others), { tested }), { "A-1. 起動（5 分）": numbers("NOTE-001") }, sentence);
  }
});

test("対応する番号の項目から、文か箇条書きの行を削除したときは、その番号を出す", () => {
  const [first, second, bullet, third] = ITEMS;
  assert.deepEqual(listAfter(spec(first.replace("窓を出す。", ""), second, bullet, third)), { "A-1. 起動（5 分）": numbers("NOTE-001") });
  assert.deepEqual(listAfter(spec(first, second, third)), { "A-2. 録音（約 10 分）": numbers("NOTE-002") });
});

test("対応する番号の文を、別の番号へ移したときは、変わっていないことにする", () => {
  const [first, second, bullet, third] = ITEMS;
  // 手順の「対応: 」の行に無い番号へ移す
  const out = [first.replace("窓を出す。", ""), second, third, "- **NOTE-004** ［単体］ 窓を出す。", "  - 上限は 60 分"];
  assert.deepEqual(listAfter(spec(...out)), {});
  // 同じ手順の番号へ移す
  assert.deepEqual(listAfter(spec(first, `${second}送る。`, bullet, third.replace("送る。", "録音する。"))), {});
});

test("最後の結果が不合格の手順を出す。最後は、行の順番と日付でなく、版の番号で決める", () => {
  const listed = (...rows) => listOf(next(record("録音,0.10.0,2026-12-01,合格", ...rows)));
  assert.deepEqual(listed("起動,0.10.0,2026-12-01,不合格", "起動,0.9.0,2026-12-02,合格"), { "A-1. 起動（5 分）": "最後の結果が不合格" });
  assert.deepEqual(listed("起動,0.10.0,2026-12-01,合格", "起動,0.9.0,2026-12-02,不合格"), {});
  // 変わったことと不合格は、両方を出す
  const both = next({ ...record("起動,0.10.0,2026-12-01,不合格", "録音,0.10.0,2026-12-01,合格"), ...spec(ITEMS[0].replace("窓", "枠"), ...ITEMS.slice(1)) });
  assert.deepEqual(listOf(both), { "A-1. 起動（5 分）": "試した後に、文が変わったか、対応に加わった番号: NOTE-001。最後の結果が不合格" });
});

test("最後に試した版が 2 つ以上前の手順を、ほかに当てはまらないときだけ出す", () => {
  const releases = [["0.9.0"], ["0.10.0"]];
  const records = record("起動,0.9.0,2026-11-01,合格", "録音,0.10.0,2026-12-01,合格");
  // 今の版のタグがまだ無いとき（版を上げる PR）も、タグがあるときも、今の版から数える
  assert.deepEqual(listOf(repo(releases, { ...records, "package.json": packageJson("0.11.0") })), { "A-1. 起動（5 分）": "最後に試した版が 2 つ前" });
  assert.deepEqual(listOf(repo([...releases, ["0.11.0"]], records)), { "A-1. 起動（5 分）": "最後に試した版が 2 つ前" });
  assert.deepEqual(listOf(repo(releases, records)), {});
  assert.deepEqual(listOf(repo([...releases, ["0.11.0"], ["0.12.0"]], records)), {
    "A-1. 起動（5 分）": "最後に試した版が 3 つ前",
    "A-2. 録音（約 10 分）": "最後に試した版が 2 つ前",
  });
  // 今の版より後のタグは数えない
  assert.deepEqual(listOf(repo([...releases, ["0.11.0"], ["0.12.0"]], { ...records, "package.json": packageJson("0.10.0") })), {});
  const failed = record("起動,0.9.0,2026-11-01,不合格", "録音,0.10.0,2026-12-01,合格");
  assert.deepEqual(listOf(repo(releases, { ...failed, "package.json": packageJson("0.11.0") })), { "A-1. 起動（5 分）": "最後の結果が不合格" });
});

test("試した版の時点の文書に無い手順は、手順が変わったことにする", () => {
  const root = next({
    ...record("起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格", "送信,0.10.0,2026-12-01,合格"),
    ...checklist(...START, "", ...REST, "", "## 送信", "", "送る。", "", "対応: NOTE-003"),
  });
  assert.deepEqual(listOf(root), { 送信: "試した後に手順が変わった" });
});

test("版の番号は、数の大小で並べ、プレリリースは同じ番号の版より先にする", () => {
  const versions = ["0.10.0", "0.9.10", "1.0.0", "0.9.9", "1.0.0-beta.10", "1.0.0-beta.2", "0.10.1"];
  assert.deepEqual(versions.sort(compareVersions), ["0.9.9", "0.9.10", "0.10.0", "0.10.1", "1.0.0-beta.2", "1.0.0-beta.10", "1.0.0"]);
});

// ---- 記録の書き方 ----

test("手順の名前は、見出しの番号と時間を書いても省いても同じ手順にする", () => {
  const root = next(record("A-1. 起動（5 分）,0.10.0,2026-12-01,合格", '"録音", 0.10.0 ,2026-12-01,合格'));
  assert.deepEqual(listOf(root), {});
  assert.deepEqual(problemsOf(["A-1. 起動（5 分）,0.10.0,2026-12-01,合格", "起動,0.10.0,2026-12-02,不合格"]), [
    `${RECORD}:3 手順「起動」の版「0.10.0」の結果が 2 回書かれています（2 行目にもあります）。1 行にしてください`,
  ]);
});

test("無い手順、無い版、違う日付、決めた値のほかの結果を、行の番号を添えて知らせる", () => {
  const version = (value) => `版「${value}」のタグがありません。配布した版の番号を書いてください（あるタグのうち、いちばん新しい版は「0.10.0」。タグは git fetch --tags で取得します）`;
  const name = (value) => `手順「${value}」が、${CHECKLIST} にも、試した版の時点の同じ文書にもありません。手順の見出しの文を書いてください`;
  const date = (value) => `日付「${value}」が違います。実際にある日を「2026-01-31」の形で書いてください`;
  const result = (value) => `結果「${value}」は使えません。「合格」か「不合格」を書いてください`;
  const cases = [
    ["起勤,0.10.0,2026-12-01,合格", name("起勤")],
    ["実機チェックリスト,0.10.0,2026-12-01,合格", name("実機チェックリスト")],
    ["起動,0.11.0,2026-12-01,合格", version("0.11.0")],
    ["起動,v0.10.0,2026-12-01,合格", version("v0.10.0")],
    ["起動,0.10.0,2026-02-30,合格", date("2026-02-30")],
    ["起動,0.10.0,2026/12/01,合格", date("2026/12/01")],
    ["起動,0.10.0,2026-12-01,OK", result("OK")],
  ];
  for (const [row, expected] of cases) assert.deepEqual(problemsOf([row]), [`${RECORD}:2 ${expected}`], row);
  assert.deepEqual(problemsOf(["録音,0.10.0,2026-12-01,合格", "", "起勤,1.0.0,12-01,済"]), [version("1.0.0"), name("起勤"), date("12-01"), result("済")].map((text) => `${RECORD}:4 ${text}`));
});

test("1 行目の違い、列の過不足、空の欄、閉じていない囲みは誤りにし、改行の種類と BOM の違いは誤りにしない", () => {
  const row = "起動,0.10.0,2026-12-01,合格";
  const form = (line, raw) => `${RECORD}:${line} 行の形が違います。「手順,版,日付,結果」の 4 つだけを書いてください: ${raw}`;
  for (const raw of [`${row},気づいたこと`, "起動,0.10.0,合格", "起動,0.10.0,,合格", '"起動,0.10.0,2026-12-01,合格', "起動"]) {
    assert.deepEqual(problemsOf([raw]), [form(2, raw)], raw);
  }
  assert.deepEqual(problemsOf([], { [RECORD]: lines(row) }), [`${RECORD}:1 1 行目は「手順,版,日付,結果」にしてください`]);
  assert.deepEqual(problemsOf([], { [RECORD]: `\uFEFF手順,版,日付,結果\r\n${row}\r\n` }), []);
});

test("消した手順と見出しの文を変えた手順の、前の記録は残せる。見出しの文を変えた手順は、一度も試していないことにする", () => {
  const renamed = checklist(START[0].replace("起動", "開始"), ...START.slice(1), "", ...REST);
  const root = next({ ...record("起動,0.10.0,2026-12-01,合格", "録音,0.10.0,2026-12-01,合格"), ...renamed });
  assert.deepEqual(listOf(root), { "A-1. 開始（5 分）": "一度も試していない" });
});

test("タグが 1 つも無いとき、版の番号が無いとき、記録のファイルが無いときは、直し方を添えて知らせる", () => {
  const untagged = repo([], record("起動,0.9.0,2026-12-01,合格"));
  assert.match(checkDevices({ root: untagged }).problems.join(), /^docs\/device-checks\.csv:2 版「0\.9\.0」のタグがありません。[^]*（タグが 1 つもありません。タグは git fetch --tags で取得します）$/);
  assert.throws(() => checkDevices({ root: next({ "package.json": "{}\n" }) }), /^Error: package\.json に、版の番号がありません/);
  assert.throws(() => checkDevices({ root: next({ [RECORD]: null }) }), /^Error: docs\/device-checks\.csv がありません。1 行目に「手順,版,日付,結果」と書いた/);
});

// ---- コマンド ----

function run(root, ...args) {
  const file = join(root, ".git", "summary.md");
  const result = spawnSync(process.execPath, [SCRIPT, "--root", root, ...args], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "", GITHUB_STEP_SUMMARY: file },
  });
  return { ...result, summary: existsSync(file) ? readFileSync(file, "utf8") : null };
}

test("--base を付けると、版の番号が変わったときだけ、標準出力と Summary に一覧を出す。一覧があっても成功にする", () => {
  const raised = run(next({}), "--base", "HEAD");
  assert.equal(raised.status, 0, raised.stderr);
  assert.match(raised.stdout, /^実機で試した記録 0 件を、版のタグ 2 件と照らし合わせました。\n\n## 実機で試していない仕様\n/);
  assert.match(raised.summary, /^## 実機で試していない仕様\n\n今の版は 0\.11\.0。/);

  const same = run(next({ "package.json": packageJson("0.10.0"), ...record("起動,0.10.0,2026-12-01,不合格") }), "--base", "HEAD");
  assert.equal(same.status, 0, same.stderr);
  assert.match(same.stdout, /^実機で試した記録 1 件を、[^\n]*\n版の番号（0\.10\.0）が HEAD と同じため、一覧は出しません。\n$/);
  assert.equal(same.summary, null);

  const local = run(next({ "package.json": packageJson("0.10.0") }));
  assert.equal(local.status, 0, local.stderr);
  assert.match(local.stdout, /\n\| A-1\. 起動（5 分） \| 一度も試していない \|/);
});

test("記録に誤りがあれば、版の番号が変わったかによらず、一覧を出さずに失敗にする", () => {
  for (const version of ["0.10.0", "0.11.0"]) {
    const result = run(next({ "package.json": packageJson(version), ...record("起動,0.10.0,2026-12-01,OK") }), "--base", "HEAD");
    assert.equal(result.status, 1);
    assert.match(result.stderr, /^エラー: 実機で試した記録に誤りがあります（1 件）\n- docs\/device-checks\.csv:2 結果「OK」は使えません/);
    assert.equal(result.summary, null);
  }
  const missing = run(next({}), "--base", "none");
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /^エラー: git rev-parse --verify none\^\{commit\} が失敗しました/);
});

// ---- このリポジトリの文書とワークフロー ----

test("このリポジトリの手順は、「対応: 」の行がある節と、種類「手動」の番号を、すべて一覧の対象に含む", () => {
  const config = loadConfig();
  const text = readFileSync(join(ROOT, CHECKLIST), "utf8");
  const procedures = parseProcedures(text, config);
  const specLines = text.split(/\r?\n/).filter((line) => line.startsWith("対応"));
  assert.ok(specLines.length > 0);
  assert.deepEqual(specLines.filter((line) => !/^対応: [A-Z]{3,4}-\d{3}(?:[、・][A-Z]{3,4}-\d{3})*$/.test(line)), []);
  assert.equal(procedures.length, specLines.length);

  const manual = [...readSpec(ROOT, config).items.values()].filter(({ kinds }) => kinds.includes(config.checklistKind)).map(({ id }) => id);
  assert.deepEqual([...new Set(procedures.flatMap(({ ids }) => ids))].sort(), manual.sort());
});

test("spec-diff.yml は、タグを取得し、本文の確認が失敗しても、記録を確かめる", () => {
  const workflow = readFileSync(join(ROOT, ".github/workflows/spec-diff.yml"), "utf8").replaceAll("\r\n", "\n");
  const steps = workflow.split(/\n(?=      - )/).map((step) => step.replace(/^\s*#.*\n?/gm, "").trimEnd());
  assert.match(steps.find((step) => step.includes("actions/checkout@")), /\n          fetch-depth: 2\n          fetch-tags: true$/);
  const diff = steps.findIndex((step) => step.includes("run: node scripts/spec-diff.mjs --base HEAD^1"));
  assert.match(steps[diff], /\n        id: spec-diff\n/);
  assert.match(steps[diff + 1], /\n        if: \$\{\{ !cancelled\(\) && steps\.spec-diff\.outcome != 'skipped' \}\}\n        run: node scripts\/device-checks\.mjs --base HEAD\^1$/);
  assert.doesNotMatch(workflow, /continue-on-error|secrets\./);
});
