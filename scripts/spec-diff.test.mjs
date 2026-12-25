import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { loadConfig } from "./lib/spec-settings.mjs";
import { checkBody, compareRepository, fitSummary, isProductChange, renderDiff } from "./spec-diff.mjs";

const SCRIPT = fileURLToPath(new URL("./spec-diff.mjs", import.meta.url));

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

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

const lines = (...all) => `${all.join("\n")}\n`;
const note = (...items) => lines("# NOTE: ノート", "", "ノートの紹介。", "", ...items);
const item = (number, text, kinds = "単体") => `- **NOTE-00${number}** ［${kinds}］ ${text}`;
const testCase = (name, body = "expect(1).toBe(1);") => `it("${name}", () => {\n  ${body}\n});`;

const BASE = {
  "docs/spec/note.md": note(item(1, "題を付ける。"), item(2, "本文を保存する。"), item(3, "一覧に出す。")),
  "docs/spec/long-items.txt": "",
  "docs/spec/untested.txt": "",
  "src/note.test.ts": lines(
    testCase("[NOTE-001] 題"),
    testCase("[NOTE-002] 保存", "save();"),
    testCase("[NOTE-002] 保存に失敗", "fail();"),
    testCase("[NOTE-003] 一覧", "list();"),
  ),
  "src/note.ts": "export const note = 1;\n",
};

/** base をコミットしてから changed を書いた仮のリポジトリ */
function repo(changed = {}, base = BASE) {
  const root = mkdtempSync(join(tmpdir(), "kiroscribe-diff-"));
  dirs.push(root);
  write(root, base);
  const git = (...args) =>
    execFileSync("git", ["-C", root, "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", ...args], {
      stdio: "pipe",
    });
  git("init", "--quiet");
  git("add", "-A");
  git("commit", "--quiet", "-m", "base");
  write(root, changed);
  return root;
}

const compare = (changed, options = {}, base = BASE) => compareRepository({ root: repo(changed, base), base: "HEAD", ...options });
const ids = (entries) => entries.map(({ id }) => id);
const spec = (first, second = "本文を保存する。", third = "一覧に出す。") =>
  note(item(1, first), item(2, second), item(3, third));
const tests = (title = testCase("[NOTE-001] 題"), ...rest) =>
  lines(
    title,
    ...(rest.length
      ? rest
      : [testCase("[NOTE-002] 保存", "save();"), testCase("[NOTE-002] 保存に失敗", "fail();"), testCase("[NOTE-003] 一覧", "list();")]),
  );

// ---- 文が変わり、テストが変わらない番号 ----

test("文が変わり、結び付いたテストの中身が変わっていない番号を、前後の文とテストの場所を並べて出す", () => {
  const { base, diff, problems } = compare({ "docs/spec/note.md": spec("題を 200 文字まで付ける。") });
  assert.deepEqual(problems, []);
  assert.deepEqual(diff.changed, ["NOTE-001"]);
  assert.deepEqual(ids(diff.textOnly), ["NOTE-001"]);
  const markdown = renderDiff(diff, base);
  assert.match(markdown, /### 文が変わり、テストの中身が変わっていない番号（1 件）\n\n#### NOTE-001 `docs\/spec\/note\.md:5`\n\n- 前: 題を付ける。\n- 後: 題を 200 文字まで付ける。\n- テスト: `src\/note\.test\.ts:1`/);
});

test("結び付いたテストの中身が変わった番号は、テストが変わっていない番号に出さない", () => {
  const { diff } = compare({
    "docs/spec/note.md": spec("題を 200 文字まで付ける。"),
    "src/note.test.ts": tests(testCase("[NOTE-001] 題", "expect(limit).toBe(200);")),
  });
  assert.deepEqual(diff.changed, ["NOTE-001"]);
  assert.deepEqual(diff.textOnly, []);
  assert.deepEqual(ids(diff.touched), ["NOTE-001"]);
});

test("テストを別のファイルへ移した・コメントと空白を直した・番号を書き足しただけのときは、中身は変わっていない", () => {
  const moved = compare({
    "docs/spec/note.md": spec("題を 200 文字まで付ける。"),
    "src/note.test.ts": lines(
      testCase("[NOTE-002] 保存", "save();"),
      testCase("[NOTE-002] 保存に失敗", "fail();"),
      testCase("[NOTE-003] 一覧", "list();"),
    ),
    "src/title.test.ts": lines(testCase("[NOTE-001][NOTE-003] 題", "// 説明\n    expect(1)\n      .toBe(1);")),
  });
  assert.deepEqual(ids(moved.diff.textOnly), ["NOTE-001"]);
  assert.deepEqual(moved.diff.fewerTests, []);
});

test("空白・改行・番号の表記だけの変更と、項目の移動は「文が変わった」にしない", () => {
  const base = { ...BASE, "docs/spec/note.md": note(item(1, "題を付ける（NOTE-002）。"), item(2, "本文を保存する。一覧に出す。"), item(3, "一覧に出す。")) };
  const { diff } = compare(
    {
      "docs/spec/note.md": note(item(3, "一覧に出す。"), "", "## 節", "", item(1, "題を 付ける。"), item(2, "本文を保存する。"), "  一覧に出す。"),
    },
    {},
    base,
  );
  assert.deepEqual(diff.changed, []);
  assert.deepEqual(diff.added, []);
});

test("項目の中の文の順番の入れ替えは「文が変わった」にせず、同じ文の数の違いと、別の番号への文の移動は出す", () => {
  const base = {
    ...BASE,
    "docs/spec/note.md": note(
      item(1, "題を付ける。空なら「無題」にする。"),
      "  - 上限は 100 文字",
      "  - 改行は使えない",
      item(2, "本文を保存する。失敗したら知らせる。"),
      item(3, "一覧に出す。"),
    ),
  };
  const reordered = compare(
    {
      "docs/spec/note.md": note(
        item(1, "空なら「無題」にする。題を付ける。"),
        "  - 改行は使えない",
        "  - 上限は 100 文字",
        item(2, "失敗したら知らせる。本文を保存する。"),
        item(3, "一覧に出す。"),
      ),
    },
    { body: "## 変わった動き\n\nなし（文の順番だけを直した）\n" },
    base,
  );
  assert.deepEqual(reordered.diff.changed, []);
  assert.deepEqual(reordered.problems, []);
  assert.deepEqual(compare({ "docs/spec/note.md": spec("題を付ける。題を付ける。") }).diff.changed, ["NOTE-001"]);
  const moved = compare(
    { "docs/spec/note.md": spec("題を付ける。失敗したら知らせる。", "本文を保存する。") },
    {},
    { ...BASE, "docs/spec/note.md": spec("題を付ける。", "本文を保存する。失敗したら知らせる。") },
  );
  assert.deepEqual(moved.diff.changed, ["NOTE-001", "NOTE-002"]);
});

test("参照先の番号を別の番号にした文は「文が変わった」に出し、番号だけのかっこの追加と削除は出さない", () => {
  const base = {
    ...BASE,
    "docs/spec/note.md": spec("NOTE-002 と同じ形にする。", "[NOTE-001]、NOTE-003 に従う（NOTE-001）。", "NOTE-001〜NOTE-002 を出す。"),
  };
  const changedTo = (first, second, third) => compare({ "docs/spec/note.md": spec(first, second, third) }, {}, base).diff.changed;
  const [first, second, third] = ["NOTE-002 と同じ形にする。", "[NOTE-001]、NOTE-003 に従う（NOTE-001）。", "NOTE-001〜NOTE-002 を出す。"];
  // 表記（角かっこ、区切りの記号、空白）と、番号だけのかっこの削除と追加
  assert.deepEqual(changedTo("[NOTE-002] と同じ形にする（NOTE-003）。", "NOTE-001・NOTE-003 に従う。", "NOTE-001 ～ NOTE-002 を出す。"), []);
  assert.deepEqual(changedTo("NOTE-003 と同じ形にする。", second, third), ["NOTE-001"]);
  assert.deepEqual(changedTo(first, second.replace("（NOTE-001）", "（NOTE-002）"), third), ["NOTE-002"]);
  assert.deepEqual(changedTo(first, second, "NOTE-001〜NOTE-003 を出す。"), ["NOTE-003"]);
  assert.deepEqual(changedTo(first, second, "NOTE-001・NOTE-002 を出す。"), ["NOTE-003"]);
});

// ---- 消した番号 ----

const removedNote = {
  "docs/spec/note.md": note(item(1, "題を付ける。"), item(2, "本文を保存する。")),
  "src/note.test.ts": lines(
    testCase("[NOTE-001] 題"),
    testCase("[NOTE-002] 保存", "save();"),
    testCase("[NOTE-002] 保存に失敗", "fail();"),
  ),
  "src/note.ts": "export const note = 2;\n",
};

test("仕様から消した番号を、前の文と前のテストの場所を添えて出す", () => {
  const { diff, base } = compare(removedNote);
  assert.deepEqual(ids(diff.removed), ["NOTE-003"]);
  assert.match(
    renderDiff(diff, base),
    /消した番号は 1 件。[\s\S]*### 仕様から消した番号（1 件）\n\n#### NOTE-003（変更前の場所 `docs\/spec\/note\.md:7`）\n\n- 前: 一覧に出す。\n- 前のテスト: `src\/note\.test\.ts:10`\n/,
  );
});

test("番号を付け替えたときは、消した番号の文に、同じ文がある番号を添える", () => {
  const { diff, base } = compare({ "docs/spec/note.md": note(item(1, "題を付ける。"), item(2, "本文を保存する。"), item(4, "一覧に出す。")) });
  assert.deepEqual(ids(diff.removed), ["NOTE-003"]);
  assert.match(renderDiff(diff, base), /- 前: 一覧に出す。（同じ文がある番号: NOTE-004）\n/);
});

test("本文の節: 消した番号は表に必要で、書いてあれば受け付ける", () => {
  const gone = (text) => compare(removedNote, { body: text });
  assert.deepEqual(gone(body(...table("| 一覧を消した | NOTE-003 |"))).problems, []);
  const none = gone(body("なし（一覧を消した）"));
  assert.equal(none.problems.length, 1);
  assert.match(none.problems[0], /消した番号があります: NOTE-003（消した番号。変更前は docs\/spec\/note\.md:7）。表に書いてください$/);
  assert.match(gone(body(...table("| 題 | NOTE-001 |"))).problems.join("\n"), /次の番号がありません: NOTE-003（消した番号。/);
});

// ---- テストの名前 ----

test("テストの名前だけの変更は、中身が変わったとみなさない（Rust は関数の名前）", () => {
  const base = { ...BASE, "crates/a/tests/note.rs": "// [NOTE-002]\n#[test]\nfn saves() {\n    save();\n}\n" };
  const { diff } = compare(
    {
      "docs/spec/note.md": spec("題を 200 文字まで付ける。", "本文を自動で保存する。"),
      "src/note.test.ts": BASE["src/note.test.ts"].replace("[NOTE-001] 題", "[NOTE-001] 題は 200 文字まで"),
      "crates/a/tests/note.rs": base["crates/a/tests/note.rs"].replace("fn saves()", "fn saves_automatically()"),
    },
    {},
    base,
  );
  assert.deepEqual(ids(diff.textOnly), ["NOTE-001", "NOTE-002"]);
});

// ---- テストの数 ----

test("結び付いたテストの数が減った番号を出す（削除・skip・番号を外す）", () => {
  const { diff, base } = compare({
    "src/note.test.ts": lines(
      'it.skip("[NOTE-001] 題", () => {});',
      testCase("[NOTE-002] 保存", "save();"),
      testCase("保存に失敗", "fail();"),
    ),
  });
  assert.deepEqual(
    diff.fewerTests.map(({ id, beforeTests, afterTests }) => [id, beforeTests.length, afterTests.length]),
    [
      ["NOTE-001", 1, 0],
      ["NOTE-002", 2, 1],
      ["NOTE-003", 1, 0],
    ],
  );
  assert.match(renderDiff(diff, base), /- NOTE-002 `docs\/spec\/note\.md:6`: 2 件から 1 件。前は `src\/note\.test\.ts:4`、`src\/note\.test\.ts:7`。後は `src\/note\.test\.ts:2`\n/);
});

test("文が変わり、テストを消しただけの番号は、テストが変わっていない番号にも出す", () => {
  const { diff } = compare({
    "docs/spec/note.md": spec("題を付ける。", "本文を自動で保存する。"),
    "src/note.test.ts": tests(testCase("[NOTE-001] 題"), testCase("[NOTE-002] 保存", "save();"), testCase("[NOTE-003] 一覧", "list();")),
  });
  assert.deepEqual(ids(diff.textOnly), ["NOTE-002"]);
  assert.deepEqual(ids(diff.fewerTests), ["NOTE-002"]);
});

// ---- 「説明」の節と紹介の段落 ----

test("「説明」の節と紹介の段落に増えた文を出す。折り返しと節の間の移動は出さない", () => {
  const base = {
    ...BASE,
    "docs/spec/note.md": lines("# NOTE", "", "ノートの紹介。続きの紹介。", "", "## 節", "", item(1, "題を付ける。"), "", "### 説明", "", "理由の文。"),
  };
  const { diff, base: rev } = compare(
    {
      "docs/spec/note.md": lines(
        "# NOTE",
        "",
        "ノートの紹介。",
        "続きの紹介。紹介に足した文。",
        "",
        "## 節",
        "",
        item(1, "題を付ける。"),
        "",
        "## 別の節",
        "",
        "### 説明",
        "",
        "理由の文。",
        "",
        "題は自動で付く。",
      ),
    },
    {},
    base,
  );
  assert.deepEqual(diff.newProse.map(({ text }) => text), ["紹介に足した文。", "題は自動で付く。"]);
  assert.match(renderDiff(diff, rev), /### 「説明」の節と紹介の段落に増えた文（2 件）\n\n- `docs\/spec\/note\.md:3` 紹介に足した文。\n- `docs\/spec\/note\.md:16` 題は自動で付く。\n/);
});

// ---- 足した番号と文が変わった番号 ----

test("足した番号と文が変わった番号の、文とテストの場所を出す", () => {
  const { diff, base } = compare({
    "docs/spec/note.md": note(
      item(1, "題を付ける。"),
      item(2, "本文を自動で保存する。"),
      item(3, "一覧に出す。"),
      item(4, "印を付ける。外す。", "手動"),
    ),
  });
  assert.deepEqual(diff.added, ["NOTE-004"]);
  const markdown = renderDiff(diff, base);
  assert.match(markdown, /足した番号は 1 件、文が変わった番号は 1 件。/);
  assert.match(markdown, /#### NOTE-002（文が変わった） `docs\/spec\/note\.md:6`\n\n- 文: 本文を自動で保存する。\n- テスト: `src\/note\.test\.ts:4`、`src\/note\.test\.ts:7`/);
  assert.match(markdown, /#### NOTE-004（足した） `docs\/spec\/note\.md:8`\n\n- 文: 印を付ける。\n- 文: 外す。\n- テスト: ありません（手動。実機チェックリストで確かめる項目）/);
});

// ---- 読めないテスト ----

test("本体を読めないテストは、変わったとみなさず、読めなかったことを出す", () => {
  const broken = 'it("[NOTE-001] 題", () => {\n  const a = "閉じていない;\n});';
  const after = compare({ "docs/spec/note.md": spec("題を 200 文字まで付ける。"), "src/note.test.ts": tests(broken) });
  assert.deepEqual(ids(after.diff.textOnly), ["NOTE-001"]);
  assert.deepEqual(after.diff.unreadable.map(({ file, line, side }) => `${side} ${file}:${line}`), ["変更後 src/note.test.ts:1"]);
  assert.match(renderDiff(after.diff, after.base), /### 中身を読めなかったテスト（1 件）\n\n- `src\/note\.test\.ts:1`（変更後）/);

  // 前が読めないときは、後のテストが前と同じかを判定できないので、変わったとみなさない
  const before = compare(
    { "docs/spec/note.md": spec("題を 200 文字まで付ける。"), "src/note.test.ts": tests() },
    {},
    { ...BASE, "src/note.test.ts": tests(broken) },
  );
  assert.deepEqual(ids(before.diff.textOnly), ["NOTE-001"]);
});

// ---- PR の本文 ----

const ITEMS = new Map(
  [1, 2, 3].map((n) => [`NOTE-00${n}`, { file: "docs/spec/note.md", line: n + 4, kinds: ["単体"] }]),
);
const touched = (...numbers) => numbers.map((n) => ({ id: `NOTE-00${n}` }));
const body = (...content) => lines("## 修正内容", "", "直した。", "", "## 変わった動き", "", ...content, "", "## 利用者向けの変更", "", "なし");
const table = (...rows) => ["| 変わった動き | 仕様の番号 |", "| --- | --- |", ...rows];
const problemsOf = (text, numbers = [1]) => checkBody(text, ITEMS, touched(...numbers)).problems;

test("本文の節: 表に、足した番号と文が変わった番号がすべてあれば成功する（1 つの欄に複数の番号を書ける）", () => {
  const text = body("<!-- 表か「なし」を書く -->", ...table("| 題を付ける | NOTE-001・NOTE-002 |", "| 一覧（a \\| b） | NOTE-003 |"));
  assert.deepEqual(checkBody(text.replaceAll("\n", "\r\n"), ITEMS, touched(1, 2, 3)), { problems: [], none: null });
});

test("本文の節: 節が無い・中身が無い・コードブロックの中の見出しは失敗にする", () => {
  for (const text of ["", "## 修正内容\n\n直した。\n", body("<!-- 未記入 -->"), "```\n## 変わった動き\n\nなし（理由）\n```\n"]) {
    const problems = problemsOf(text);
    assert.equal(problems.length, 1, text);
    assert.match(problems[0], /^PR の本文に、中身のある節「## 変わった動き」がありません。/);
  }
});

test("本文の節: 番号の無い行・仕様に無い番号・変えていない番号・足りない番号は失敗にする", () => {
  assert.deepEqual(problemsOf(body(...table("| 題を付ける | |"))), [
    "PR の本文の 9 行目（節「## 変わった動き」）の「仕様の番号」の欄に番号がありません。足した番号か文が変わった番号を書いてください",
    "PR の本文の節「## 変わった動き」の表に、次の番号がありません: NOTE-001（docs/spec/note.md:5）。表に行を足してください",
  ]);
  assert.deepEqual(problemsOf(body(...table("| 題 | NOTE-001、NOTE-009 |"))), [
    "PR の本文の 9 行目（節「## 変わった動き」）の NOTE-009 は docs/spec/ にありません。番号を直してください",
  ]);
  assert.deepEqual(problemsOf(body(...table("| 題 | NOTE-001 |", "| 保存 | NOTE-002 |"))), [
    "PR の本文の 10 行目（節「## 変わった動き」）の NOTE-002（docs/spec/note.md:6）は、この PR で足した番号でも、文が変わった番号でもありません。仕様の文を直すか、行から番号を消してください",
  ]);
  assert.deepEqual(problemsOf(body(...table("| 題 | NOTE-001 |")), [1, 2, 3]), [
    "PR の本文の節「## 変わった動き」の表に、次の番号がありません: NOTE-002（docs/spec/note.md:6）、NOTE-003（docs/spec/note.md:7）。表に行を足してください",
  ]);
});

test("本文の節: 表の形の違いと、表と「なし」以外の文は失敗にする", () => {
  const cases = [
    ["| 番号 | 動き |", "| --- | --- |", "| NOTE-001 | 題 |"],
    ["| 変わった動き | 仕様の番号 |", "| 題 | NOTE-001 |"],
    ["| 変わった動き | 仕様の番号 |", "| --- | --- |"],
    ["題を付けられるようにした。"],
    ["なしです"],
  ];
  for (const content of cases) assert.match(problemsOf(body(...content))[0], /の形が違います。「変わった動き」と「仕様の番号」の 2 列の表か、「なし（理由）」の 1 行を書いてください$/, content[0]);
  assert.match(problemsOf(body(...table("| 題 | NOTE-001 |", "表の後の文。")))[0], /2 列の表の行ではありません/);
});

test("本文の節: 「なし」は理由の 1 行が必要で、足した番号か文が変わった番号があるときは失敗にする", () => {
  for (const content of ["なし（テストだけ直した）", "なし。テストだけ直した。", "なし: テストだけ直した", "なし テストだけ直した"]) {
    assert.deepEqual(checkBody(body(content), ITEMS, []), { problems: [], none: "テストだけ直した" }, content);
  }
  for (const content of [["なし"], ["なし（理由）", "続きの行"]]) {
    assert.match(checkBody(body(...content), ITEMS, []).problems[0], /の形が違います/);
  }
  assert.deepEqual(checkBody(body("なし（理由）", "", "kiroscribe の説明"), ITEMS, []).problems, [
    "PR の本文の 9 行目（節「## 変わった動き」）の形が違います。「なし」のときは 1 行だけにし、ほかの文は別の見出しの下に移してください",
  ]);
  assert.match(
    problemsOf(body("なし（リファクタリング）"))[0],
    /は「なし」ですが、この PR には足した番号か文が変わった番号があります: NOTE-001（docs\/spec\/note\.md:5）。表に書いてください$/,
  );
});

test("製品のコードの変更: テストのファイルと Rust のテストの部分だけの変更は含めない", () => {
  assert.equal(isProductChange("src/App.tsx"), true);
  assert.equal(isProductChange("browser-extension/manifest.json"), true);
  for (const file of [
    "src/App.test.tsx",
    "src/test/setup.ts",
    "src-tauri/src/ipc_tests.rs",
    "src-tauri/src/ipc_tests/flows/ai.rs",
    "crates/core/tests/meetings.rs",
    "crates/core/src/search/browser/boundary_tests.rs",
    "scripts/spec-diff.mjs",
    "e2e/specs/01-notes.test.mjs",
    "docs/guide.md",
  ]) {
    assert.equal(isProductChange(file), false, file);
  }
  const product = "pub fn a() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n";
  const testOnly = "pub fn a() {}\n\n#[cfg(test)]\nmod tests {\n    // [NOTE-001]\n    #[test]\n    fn t() { a(); }\n}\n";
  assert.equal(isProductChange("crates/core/src/a.rs", product, testOnly), false);
  assert.equal(isProductChange("crates/core/src/a.rs", product, product.replace("fn a() {}", "fn a() { b() }")), true);
  assert.equal(isProductChange("crates/core/src/a.rs", product, undefined), true);
});

test("本文の節は、製品のコードか docs/spec/ を変えた PR だけで確かめる。「なし」の理由は一覧に出す", () => {
  const testOnly = compare({ "src/note.test.ts": `${BASE["src/note.test.ts"]}// 直した\n` }, { body: "" });
  assert.deepEqual(testOnly.problems, []);
  assert.deepEqual(testOnly.notes, ["製品のコードと docs/spec/ を変えていないため、節「## 変わった動き」は要りません。"]);

  const code = compare({ "src/note.ts": "export const note = 2;\n" }, { body: "" });
  assert.match(code.problems[0], /中身のある節「## 変わった動き」がありません/);

  const none = compare({ "src/note.ts": "export const note = 2;\n" }, { body: "## 変わった動き\n\nなし（内部の整理）\n" });
  assert.deepEqual(none.problems, []);
  assert.match(renderDiff(none.diff, none.base, none.notes), /\n変わった動きは「なし」。理由: 内部の整理\n/);

  // 未追跡の製品のファイルも、変更に数える
  assert.equal(compare({ "src/new.ts": "export const a = 1;\n" }, { body: "" }).problems.length, 1);
});

test("Dependabot の PR と main への PR は、本文の節を確かめない", () => {
  const changed = { "docs/spec/note.md": spec("題を 200 文字まで付ける。") };
  for (const options of [{ author: "dependabot[bot]" }, { target: "main" }]) {
    const { problems, notes, diff } = compare(changed, { body: "", ...options });
    assert.deepEqual(problems, []);
    assert.match(notes[0], /確かめていません（.*は対象外）/);
    assert.deepEqual(ids(diff.textOnly), ["NOTE-001"]);
  }
  assert.equal(compare(changed, { body: "", author: "someone", target: "next" }).problems.length, 1);
});

test("作業ブランチの名前が設定の形に合う PR は、本文の節を確かめない。一覧に足した番号は確かめる", () => {
  const config = { ...loadConfig(), uncheckedHeadBranches: [/^bundle\//] };
  const changed = { "docs/spec/note.md": spec("題を 200 文字まで付ける。") };
  const { problems, notes } = compare(changed, { body: "", head: "bundle/1", config });
  assert.deepEqual(problems, []);
  assert.match(notes[0], /確かめていません（bundle\/1 からの PRは対象外）/);

  // 形に合わない名前、名前が渡されないとき、設定に無いときは、本文の節を確かめる
  for (const options of [{ head: "fix/bundle/1", config }, { config }, { head: "bundle/1" }]) {
    assert.equal(compare(changed, { body: "", ...options }).problems.length, 1);
  }
  const listed = { ...changed, "docs/spec/untested.txt": "NOTE-001 単体\n" };
  assert.match(compare(listed, { body: "", head: "bundle/1", config }).problems.join("\n"), /^docs\/spec\/untested\.txt:1 NOTE-001/);
});

// ---- 2 つの一覧に足せる場合 ----

const SPLIT_BASE = {
  ...BASE,
  "docs/spec/note.md": note(
    item(1, "題を付ける。"),
    item(2, "本文を保存する。失敗したら知らせる。再試行する。閉じる前にも保存する。"),
    item(3, "一覧に出す。"),
  ),
  "docs/spec/long-items.txt": "NOTE-002 4\n",
};
const split = (fourth) =>
  note(item(1, "題を付ける。"), item(2, "本文を保存する。失敗したら知らせる。再試行する。"), item(4, fourth), item(3, "一覧に出す。"));

test("テストの無い文の一覧には、すべての文が前の仕様にある番号だけを足せる", () => {
  const changed = (fourth) => ({
    "docs/spec/note.md": split(fourth),
    "docs/spec/long-items.txt": "",
    "docs/spec/untested.txt": "NOTE-004 単体\n",
  });
  assert.deepEqual(compare(changed("閉じる前にも保存する。"), {}, SPLIT_BASE).problems, []);
  assert.deepEqual(compare(changed("閉じた後にも保存する。"), {}, SPLIT_BASE).problems, [
    "docs/spec/untested.txt:1 NOTE-004 の文「閉じた後にも保存する。」（docs/spec/note.md:7）は、変更前の仕様にありません。テストを足して、この行を消してください（一覧に足せるのは、今ある文を分けた番号だけです）",
  ]);
  // 前の箇条書きの行と、複数の行に折り返した文も、前にある文とみなす
  const bullets = { ...SPLIT_BASE, "docs/spec/note.md": note(item(2, "保存する。"), "  - 閉じる前にも保存する", "  終了の前に", "  知らせる。") };
  const moved = {
    "docs/spec/note.md": note(item(2, "保存する。"), item(4, "閉じる前にも保存する。終了の前に知らせる。")),
    "docs/spec/long-items.txt": "",
    "docs/spec/untested.txt": "NOTE-004 単体\n",
  };
  assert.deepEqual(compare(moved, {}, bullets).problems, []);
});

// 前からある番号 NOTE-001 を、テストの無い文の一覧に足す見本
const FOLD = "大文字小文字は区別しない。";
const findSpec = (first, second = "本文を保存する。", fourth) =>
  note(item(1, first), item(2, second), item(3, "一覧に出す。"), ...(fourth ? [item(4, fourth)] : []));
const findTest = testCase("[NOTE-001] 検索", "search();");
const keptTests = [testCase("[NOTE-002] 保存", "save();"), testCase("[NOTE-003] 一覧", "list();")];
const movedTest = testCase("[NOTE-004] 大文字小文字", "search();");
const FIND_BASE = {
  ...BASE,
  "docs/spec/note.md": findSpec(`題で探す。${FOLD}`),
  "src/note.test.ts": lines(findTest, ...keptTests),
};
const listed = (changed, base = FIND_BASE, entries = ["NOTE-001 単体"]) =>
  compare({ "docs/spec/untested.txt": lines(...entries), ...changed }, {}, base).problems;
const refused = (...reasons) => [
  "docs/spec/untested.txt:1 NOTE-001（docs/spec/note.md:5）は、変更前の仕様にある番号で、一覧に足せる条件を満たしていません: " +
    `${reasons.join("。")}。テストを戻すか足して、この行を消してください`,
];
const lost = (...names) => `変更前のテストが残っていません（${names.map((name) => `src/note.test.ts「${name}」`).join("、")}）`;

test("前の仕様にある番号は、テストを消していると、テストの無い文の一覧に足せない", () => {
  const removed = { "src/note.test.ts": lines(...keptTests) };
  const gone = refused(lost("[NOTE-001] 検索"));
  // 文とテストの両方を消す
  assert.deepEqual(listed({ "docs/spec/note.md": findSpec("題で探す。"), ...removed }), gone);
  // 文を今ある別の番号へ動かす
  assert.deepEqual(listed({ "docs/spec/note.md": findSpec("題で探す。", `本文を保存する。${FOLD}`), ...removed }), gone);
  // 文を新しい番号へ動かす（新しい番号も一覧に足す）
  assert.deepEqual(
    listed({ "docs/spec/note.md": findSpec("題で探す。", undefined, FOLD), ...removed }, FIND_BASE, ["NOTE-001 単体", "NOTE-004 単体"]),
    gone,
  );
  // 同じ短い文が、ほかの新しい番号に増える
  assert.deepEqual(
    listed({
      "docs/spec/note.md": findSpec("題で探す。", undefined, `本文で探す。${FOLD}`),
      "src/note.test.ts": lines(...keptTests, testCase("[NOTE-004] 本文の検索", "searchBody();")),
    }),
    gone,
  );
  // 同じ短い文が、前からほかの番号にある
  const shared = { ...FIND_BASE, "docs/spec/note.md": findSpec(`題で探す。${FOLD}`, `本文を保存する。${FOLD}`) };
  assert.deepEqual(listed({ "docs/spec/note.md": findSpec("題で探す。", `本文を保存する。${FOLD}`), ...removed }, shared), gone);
});

test("分けた番号のテストを付け替えたときは、元の番号を一覧に足せる（分けた文に主語を補える）", () => {
  const retitled = { "src/note.test.ts": lines(movedTest, ...keptTests) };
  for (const fourth of [FOLD, `題の検索では、${FOLD}`]) {
    assert.deepEqual(listed({ "docs/spec/note.md": findSpec("題で探す。", undefined, fourth), ...retitled }), [], fourth);
  }
  // テストを別のファイルへ移す
  assert.deepEqual(
    listed({
      "docs/spec/note.md": findSpec("題で探す。", undefined, FOLD),
      "src/note.test.ts": lines(...keptTests),
      "src/search.test.ts": lines(movedTest),
    }),
    [],
  );
});

test("テストの中身を変えたとき、同じ中身のテストの数が減ったとき、中身を読めないときは、一覧に足せない", () => {
  const spec4 = findSpec("題で探す。", undefined, FOLD);
  assert.deepEqual(
    listed({ "docs/spec/note.md": spec4, "src/note.test.ts": lines(movedTest.replace("search();", "search(1);"), ...keptTests) }),
    refused(lost("[NOTE-001] 検索")),
  );
  // 同じ番号に、中身が同じテストが 2 つある
  const second = testCase("[NOTE-001] 検索の結果", "search();");
  const twice = { ...FIND_BASE, "src/note.test.ts": lines(findTest, second, ...keptTests) };
  assert.deepEqual(
    listed({ "docs/spec/note.md": spec4, "src/note.test.ts": lines(movedTest, ...keptTests) }, twice),
    refused(lost("[NOTE-001] 検索の結果")),
  );
  assert.deepEqual(listed({ "docs/spec/note.md": spec4, "src/note.test.ts": lines(movedTest, movedTest, ...keptTests) }, twice), []);
  // ほかの番号に、中身が同じテストがある
  const same = testCase("[NOTE-002] 保存", "search();");
  const across = { ...FIND_BASE, "src/note.test.ts": lines(findTest, same, keptTests[1]) };
  assert.deepEqual(
    listed({ "docs/spec/note.md": spec4, "src/note.test.ts": lines(same, keptTests[1]) }, across),
    refused(lost("[NOTE-001] 検索")),
  );
  assert.deepEqual(listed({ "docs/spec/note.md": spec4, "src/note.test.ts": lines(findTest, keptTests[1]) }, across), []);
  // 中身を読めないテストは、残っていると判断しない
  const broken = {
    ...FIND_BASE,
    "src/note.test.ts": lines(...keptTests),
    "src/search.test.ts": 'it("[NOTE-001] 検索", () => {\n  const a = "閉じていない;\n});\n',
  };
  assert.deepEqual(
    listed({ "docs/spec/note.md": spec4 }, broken),
    refused("変更前のテストの中身を読めないため、残っていると判断できません（src/search.test.ts「[NOTE-001] 検索」）"),
  );
});

test("前の仕様にある番号は、文が減っていないか、前の同じ番号に無い文があると、一覧に足せない", () => {
  const retitled = { "src/note.test.ts": lines(movedTest, ...keptTests) };
  const unchanged = "文が減っていません";
  const added = (text) => `変更前のこの番号に無い文があります（「${text}」）`;
  assert.deepEqual(listed(retitled), refused(unchanged));
  assert.deepEqual(
    listed({ "docs/spec/note.md": findSpec(`題で探す。${FOLD}順に並べる。`), ...retitled }),
    refused(unchanged, added("順に並べる")),
  );
  assert.deepEqual(listed({ "docs/spec/note.md": findSpec("題で探す。順に並べる。"), ...retitled }), refused(added("順に並べる")));
  // 3 つの条件を、どれも満たさない
  assert.deepEqual(
    listed({ "docs/spec/note.md": findSpec(`題で探す。${FOLD}順に並べる。`), "src/note.test.ts": lines(...keptTests) }),
    refused(unchanged, added("順に並べる"), lost("[NOTE-001] 検索")),
  );
});

test("前にテストが無かった番号は、一覧に載っていればそのままにでき、足すには文を減らす必要がある", () => {
  const untested = { ...FIND_BASE, "src/note.test.ts": lines(...keptTests) };
  const onList = { ...untested, "docs/spec/untested.txt": "NOTE-001 単体\n" };
  assert.deepEqual(listed({}, onList), []);
  assert.deepEqual(listed({ "docs/spec/note.md": findSpec("題で探す。") }, onList), []);
  assert.deepEqual(listed({}, untested), refused("文が減っていません"));
});

test("文の多い項目の一覧に、番号を足すことと数を増やすことはできない", () => {
  const added = compare({ "docs/spec/long-items.txt": "NOTE-001 4\nNOTE-002 6\n" }, {}, SPLIT_BASE);
  assert.deepEqual(added.problems, [
    "docs/spec/long-items.txt:1 NOTE-001 を一覧に足すことはできません。項目を 3 文以下に分けて、この行を消してください",
    "docs/spec/long-items.txt:2 NOTE-002 の数を 4 から 6 に増やすことはできません。足した文は新しい番号の項目にして、数を戻してください",
  ]);
  assert.deepEqual(compare({ "docs/spec/long-items.txt": "" }, {}, SPLIT_BASE).problems, []);
});

test("比べる先に一覧のファイルが無いときと、main への PR は、一覧に足した番号を確かめない", () => {
  const changed = { "docs/spec/long-items.txt": "NOTE-001 4\n", "docs/spec/untested.txt": "NOTE-001 単体\n" };
  const { "docs/spec/long-items.txt": _long, "docs/spec/untested.txt": _untested, ...first } = BASE;
  assert.deepEqual(compare(changed, {}, first).problems, []);
  const grown = { "docs/spec/long-items.txt": "NOTE-001 4\n" };
  assert.deepEqual(compare(grown, { target: "main" }).problems, []);
  assert.equal(compare(grown, { target: "next" }).problems.length, 1);
});

// ---- コマンド ----

function cli(root, args = [], env = {}) {
  const clean = { ...process.env, GITHUB_ACTIONS: "", GITHUB_STEP_SUMMARY: "", PR_AUTHOR: "", PR_BASE: "", PR_HEAD: "" };
  delete clean.PR_BODY;
  return spawnSync(process.execPath, [SCRIPT, "--base", "HEAD", "--root", root, ...args], {
    encoding: "utf8",
    env: { ...clean, ...env },
  });
}

test("コマンドは、本文を環境変数かファイルで受け取り、コマンドとして解釈しない", () => {
  const root = repo({ "docs/spec/note.md": spec("題を 200 文字まで付ける。") });
  const marker = join(root, "executed");
  const hostile = `## 変わった動き\n\nなし（$(touch ${marker}) \`touch ${marker}\` <b>@someone</b>）`;

  const summaryFile = join(root, ".summary.md");
  const failed = cli(root, [], { PR_BODY: hostile, GITHUB_STEP_SUMMARY: summaryFile });
  assert.equal(failed.status, 1);
  assert.match(failed.stderr, /エラー: 仕様とテストの差分の検査に問題があります（1 件）\n- PR の本文の 3 行目/);
  assert.match(failed.stdout, /### 文が変わり、テストの中身が変わっていない番号（1 件）/);
  assert.match(readFileSync(summaryFile, "utf8"), /^## 仕様とテストの差分/);
  assert.throws(() => readFileSync(marker), /ENOENT/);

  const bodyFile = join(root, ".body.md");
  writeFileSync(bodyFile, body(...table("| 題の上限 | NOTE-001 |")));
  const ok = cli(root, ["--body", bodyFile], { PR_BODY: hostile });
  assert.equal(ok.status, 0, ok.stderr);

  const local = cli(root);
  assert.equal(local.status, 0, local.stderr);
  assert.match(local.stdout, /PR の本文が渡されていないため、節「## 変わった動き」は確かめていません。/);
  assert.equal(cli(root, [], { PR_BODY: "" }).status, 1);
});

test("コマンドは、比べる先が無いときと本文のファイルが読めないときに、分かるメッセージで終わる", () => {
  const root = repo();
  const missing = cli(root, ["--body", join(root, "無い.md")]);
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /無い\.md を読めません/);
  const unknown = spawnSync(process.execPath, [SCRIPT, "--base", "origin/none", "--root", root], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "" },
  });
  assert.equal(unknown.status, 1);
  assert.match(unknown.stderr, /git merge-base origin\/none HEAD が失敗しました/);
});

test("コマンドは、環境変数 PR_AUTHOR と PR_BASE で対象外の PR を見分ける", () => {
  const root = repo({ "src/note.ts": "export const note = 2;\n" });
  assert.equal(cli(root, [], { PR_BODY: "" }).status, 1);
  for (const [env, note] of [
    [{ PR_AUTHOR: "dependabot[bot]" }, /dependabot.*は対象外/],
    [{ PR_BASE: "main" }, /main への PR.*は対象外/],
  ]) {
    const result = cli(root, [], { PR_BODY: "", ...env });
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, note);
  }
});

test("コマンドは、環境変数 PR_HEAD の作業ブランチの名前を、--config の設定ファイルの形と比べる", () => {
  const root = repo({ "src/note.ts": "export const note = 2;\n" });
  const base = new URL("./lib/spec-config.mjs", import.meta.url).href;
  const file = join(root, ".spec-config.mjs");
  writeFileSync(
    file,
    lines(`import { SPEC_CONFIG as base } from ${JSON.stringify(base)};`, "export const SPEC_CONFIG = { ...base, uncheckedHeadBranches: [/^bundle\\//] };"),
  );
  const ok = cli(root, ["--config", file], { PR_BODY: "", PR_HEAD: "bundle/1" });
  assert.equal(ok.status, 0, ok.stderr);
  assert.match(ok.stdout, /bundle\/1 からの PRは対象外/);
  assert.equal(cli(root, ["--config", file], { PR_BODY: "", PR_HEAD: "fix/1" }).status, 1);
  assert.equal(cli(root, [], { PR_BODY: "", PR_HEAD: "bundle/1" }).status, 1);
});

test("比べる先のブランチが先に進んでいても、分かれた後のブランチの変更だけを比べる", () => {
  const root = repo();
  const git = (...args) =>
    execFileSync("git", ["-C", root, "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", ...args], {
      stdio: "pipe",
    });
  git("branch", "target");
  git("checkout", "--quiet", "target");
  write(root, { "docs/spec/note.md": spec("題を付ける。", "本文を自動で保存する。"), "src/note.ts": "export const note = 3;\n" });
  git("commit", "--quiet", "-am", "advance");
  git("checkout", "--quiet", "-b", "feature", "HEAD~1");
  write(root, { "docs/spec/note.md": spec("題を 200 文字まで付ける。") });
  git("commit", "--quiet", "-am", "feature");

  const { diff } = compareRepository({ root, base: "target" });
  assert.deepEqual(diff.changed, ["NOTE-001"]);
});

test("Summary の上限の大きさを超えるときは、行の区切りで打ち切り、手元のコマンドを案内する", () => {
  assert.equal(fitSummary("短い", 100), "短い");
  const fitted = fitSummary(Array.from({ length: 100 }, (_, i) => `- ${i} 行目`).join("\n"), 400);
  assert.ok(Buffer.byteLength(fitted) <= 400);
  assert.match(fitted, /^- 0 行目\n- 1 行目\n[\s\S]*ここで打ち切りました。全体は `node scripts\/spec-diff\.mjs --base <比べる先>` で読んでください。\n$/);
});
