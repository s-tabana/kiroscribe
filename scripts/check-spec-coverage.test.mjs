import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkCoverage,
  checkRepository,
  checklistIds,
  collectSpec,
  formatSummary,
  itemSentences,
  parseLongItems,
  parsePending,
  parseProcedures,
  parseRetired,
  parseSpecFile,
  parseUntested,
  scanTestFiles,
  scanTests,
  splitSentences,
} from "./check-spec-coverage.mjs";

const SCRIPT = fileURLToPath(new URL("./check-spec-coverage.mjs", import.meta.url));

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

/** 仕様一覧の項目を、検査に渡す形（ID → 項目）にする */
function spec(lines, file = "docs/spec/note.md") {
  const { items, problems } = collectSpec([parseSpecFile(file, lines.join("\n"))]);
  assert.deepEqual(problems, []);
  return items;
}

/** 1 つのファイルの中身から、テストを本体と一緒に読む */
const readTests = (file, text) => scanTestFiles([file], () => text, { bodies: true });
const scanRust = (text) => readTests("crates/a/src/lib.rs", text);
const scanScript = (text) => readTests("src/a.test.ts", text);

const ref = (ids, area = "other") => ({ file: `${area}/x.test.ts`, line: 1, name: "テスト", ids, area });
const pend = (id, kind, section = "理由") => ({ id, kind, section, line: 1 });

// ---- 仕様一覧の読み取り ----

test("項目の行から、ID・種類・印・文を読む", () => {
  const { items, problems } = parseSpecFile(
    "docs/spec/note.md",
    [
      "# NOTE: ノート",
      "",
      "ノートの作成と編集。",
      "",
      "- **NOTE-001** ［単体・E2E］ 新しいノートを作る。",
      "- **NOTE-002** ［結合・手動］〔見直し予定〕 いまはこう動く。",
      "- **NOTE-003** ［単体］〔実装待ち〕 決まった振る舞い。",
      "  - **実装待ち**: いまの状態。",
      "- **NOTE-004** ［未検証］ 確かめていない。",
    ].join("\r\n"),
  );
  assert.deepEqual(problems, []);
  assert.deepEqual(
    items.map(({ id, kinds, marks, line }) => ({ id, kinds, marks, line })),
    [
      { id: "NOTE-001", kinds: ["単体", "E2E"], marks: [], line: 5 },
      { id: "NOTE-002", kinds: ["結合", "手動"], marks: ["見直し予定"], line: 6 },
      { id: "NOTE-003", kinds: ["単体"], marks: ["実装待ち"], line: 7 },
      { id: "NOTE-004", kinds: ["未検証"], marks: [], line: 9 },
    ],
  );
  assert.equal(items[0].text, "新しいノートを作る。");
});

test("項目の行の形・ID の形・種類・印の誤りを、行の番号を添えて知らせる", () => {
  const cases = [
    ["- **NOTE-001** 種類がない。", /note\.md:1 項目の行の形が違います/],
    ["- **NOTE-001**［単体］空白がない。", /項目の行の形が違います/],
    ["- **NOTE-1** ［単体］ 番号が 3 桁でない。", /ID の形が違います: NOTE-1/],
    ["- **note-001** ［単体］ 小文字。", /ID の形が違います: note-001/],
    ["- **REC-001** ［単体］ 別の領域の ID。", /REC-001 は note\.md の項目ではありません/],
    ["- **NOTE-001** ［単体・目視］ 知らない種類。", /NOTE-001 の種類「目視」は使えません/],
    ["- **NOTE-001** ［単体,結合］ 区切りが違う。", /種類「単体,結合」は使えません/],
    ["- **NOTE-001** ［単体・単体］ 同じ種類。", /同じ種類が 2 回/],
    ["- **NOTE-001** ［未検証・単体］ 未検証と一緒。", /「未検証」は、ほかの種類と一緒には書けません/],
    ["- **NOTE-001** ［単体］〔要確認〕 知らない印。", /印「〔要確認〕」は使えません/],
  ];
  for (const [line, expected] of cases) {
    const { problems } = parseSpecFile("docs/spec/note.md", line);
    assert.equal(problems.length, 1, line);
    assert.match(problems[0], expected);
  }
});

test("ファイルをまたいだ ID の重複を見つける", () => {
  const { items, problems } = collectSpec([
    parseSpecFile("docs/spec/note.md", "- **NOTE-001** ［単体］ A。\n- **NOTE-001** ［単体］ B。"),
    parseSpecFile("docs/spec/rec.md", "- **REC-001** ［単体］ C。"),
  ]);
  assert.equal(items.size, 2);
  assert.equal(items.get("NOTE-001").text, "A。");
  assert.deepEqual(problems, ["docs/spec/note.md:2 NOTE-001 が重複しています（docs/spec/note.md:1 にもあります）"]);
});

// ---- テストの拾い方 ----

test("Rust: テストの関数の直前に続くコメントから ID を拾う", () => {
  const tests = scanRust(
    [
      "/// 説明。[NOTE-000] 本体のコードのコメントは拾わない",
      "pub fn production() {}",
      "",
      "#[cfg(test)]",
      "mod tests {",
      "    // [NOTE-001][NOTE-002]",
      "    #[test]",
      "    fn two_ids() {}",
      "",
      "    /// 本物の資格情報マネージャーを使う。",
      "    // [KEY-004]",
      "    #[cfg(windows)]",
      "    #[test]",
      "    fn doc_comment_then_ids_then_cfg() {}",
      "",
      "    /// [TRN-006] 説明の中に書いてもよい",
      '    #[tokio::test(flavor = "multi_thread")]',
      "    async fn tokio_test() {}",
      "",
      "    #[test]",
      "    fn untagged() {}",
      "",
      "    // [NOTE-003]",
      "    fn helper_is_not_a_test() {}",
      "",
      "    // [NOTE-004]",
      "    #[test]",
      "    #[ignore]",
      "    fn ignored_tests_do_not_count() {}",
      "",
      "    // [NOTE-005]",
      "",
      "    #[test]",
      "    fn blank_line_breaks_the_comment() {}",
      "}",
    ].join("\n"),
  );
  assert.deepEqual(
    tests.map(({ name, ids, line }) => ({ name, ids, line })),
    [
      { name: "two_ids", ids: ["NOTE-001", "NOTE-002"], line: 8 },
      { name: "doc_comment_then_ids_then_cfg", ids: ["KEY-004"], line: 14 },
      { name: "tokio_test", ids: ["TRN-006"], line: 18 },
      { name: "untagged", ids: [], line: 21 },
      { name: "blank_line_breaks_the_comment", ids: [], line: 34 },
    ],
  );
});

test("vitest・node:test: テストの名前から ID を拾う", () => {
  const tests = scanScript(
    [
      'describe("[NOTE-000] describe の名前は拾わない", () => {',
      '  it("[NOTE-001] 1 つの項目", async () => {});',
      "  it('[NOTE-002][REC-001] 2 つの項目', () => {});",
      "  test(`[NOTE-003] テンプレートの文字列`, () => {});",
      '  it("ID のないテスト", () => {});',
      '  it.each([["a", 1], ["b (2)", 2]])("[NOTE-004] 表のテスト %s", () => {});',
      '  test.each(cases)("[NOTE-005] 表（変数）", () => {});',
      '  it.skip("[NOTE-006] 動かさないテストは数えない", () => {});',
      '  test.todo("[NOTE-007] これから書くテストも数えない");',
      '  // it("[NOTE-008] コメントにしたテストは数えない", () => {});',
      "  it(name, () => {});",
      '  expect(submit("[NOTE-009] テストでない呼び出し")).toBe(true);',
      '  it.only("[NOTE-010] only は数える", () => {});',
      '  it("かっこ ) や引用符 \\" を含む名前 [NOTE-011]", () => {});',
      "});",
    ].join("\n"),
  );
  assert.deepEqual(
    tests.map(({ ids, line }) => [line, ...ids]),
    [
      [2, "NOTE-001"],
      [3, "NOTE-002", "REC-001"],
      [4, "NOTE-003"],
      [5],
      [6, "NOTE-004"],
      [7, "NOTE-005"],
      [13, "NOTE-010"],
      [14, "NOTE-011"],
    ],
  );
  assert.equal(tests[0].name, "[NOTE-001] 1 つの項目");
});

/** 仮のリポジトリを作る。files は { 相対パス: 中身 } */
function makeRepo(files) {
  const root = mkdtempSync(join(tmpdir(), "kiroscribe-spec-"));
  dirs.push(root);
  for (const [path, content] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), content);
  }
  return root;
}

/** 番号 NOTE-001〜009 の項目のある仮のリポジトリを調べ、結び付かない番号の「ファイル:行 番号」を返す */
function unboundIn(files) {
  const root = makeRepo({
    "docs/spec/note.md": `# NOTE: ノート\n\n${Array.from({ length: 9 }, (_, i) => `- **NOTE-00${i + 1}** ［単体］ 保存する。`).join("\n")}\n`,
    ...files,
  });
  return checkRepository({ root }).problems.flatMap((problem) => {
    const match = /^(\S+:\d+) 番号 \[([A-Z]+-\d+)\] が、どのテストにも結び付いていません/.exec(problem);
    return match ? [`${match[1]} ${match[2]}`] : [];
  });
}

test("JavaScript のテストのファイルの、どのテストにも結び付かない番号を、ファイルと行を示して失敗にする", () => {
  const found = unboundIn({
    "src/a.test.ts": [
      "// [NOTE-001] ファイルの説明",
      'describe("[NOTE-002] 組の名前", () => {',
      "  // [NOTE-003] テストの上のコメント",
      '  it("[NOTE-003] 名前にもある", () => {',
      '    expect(render()).toBe("[NOTE-004] 本体の期待値"); // [NOTE-005] 本体のコメント',
      "  });",
      '  it.each([["[NOTE-006] 表の値"]])("%s", () => {});',
      '  // it("[NOTE-007] コメントにしたテスト", () => {});',
      '  it.skipIf(a).each(cases)("[NOTE-008] 読み取れない形", () => {});',
      "});",
      'const sample = "[NOTE-009] テストの外の文字列";',
      'const other = "[SHA-256][AAA-001] は仕様の接頭辞ではない";',
    ].join("\n"),
  });
  assert.deepEqual(found, [
    "src/a.test.ts:1 NOTE-001",
    "src/a.test.ts:2 NOTE-002",
    "src/a.test.ts:3 NOTE-003",
    "src/a.test.ts:7 NOTE-006",
    "src/a.test.ts:8 NOTE-007",
    "src/a.test.ts:9 NOTE-008",
    "src/a.test.ts:11 NOTE-009",
  ]);
});

test("結び付かない番号の失敗の文は、番号をテストの名前へ移すことを示す", () => {
  const root = makeRepo({
    "docs/spec/note.md": "# NOTE: ノート\n\n- **NOTE-001** ［単体］ 保存する。\n",
    "src/a.test.ts": 'describe("[NOTE-001] 組", () => {\n  it("[NOTE-001] 保存する", () => {});\n});\n',
  });
  const { problems } = checkRepository({ root });
  assert.equal(problems.length, 1);
  assert.match(problems[0], /^src\/a\.test\.ts:1 番号 \[NOTE-001\] が、どのテストにも結び付いていません。番号をテストの名前/);
  assert.match(problems[0], /describe の名前/);
  assert.match(problems[0], /角かっこを外してください/);
});

test("結び付かない番号の失敗の文は、読み取れない書き方のときに書き換える形を示す", () => {
  const root = makeRepo({
    "docs/spec/note.md": "# NOTE: ノート\n\n- **NOTE-001** ［単体］ 保存する。\n",
    "src/a.test.ts": 'it("[NOTE-001] 保存する", () => {});\nit.skipIf(a).each(cases)("[NOTE-001] 読み取れない形", () => {});\n',
  });
  const { problems } = checkRepository({ root });
  assert.equal(problems.length, 1, problems.join("\n"));
  assert.match(problems[0], /番号がすでにテストの名前か直前のコメントにあるときは、検査がテストの書き方を読み取れていません/);
  assert.ok(problems[0].includes('JavaScript は it("名前", …) か it.each(表)("名前", …) の形に書き換えてください'), problems[0]);
  assert.match(problems[0], /Rust は、#\[test\] の付いた関数にして、番号をその直前のコメントに書いてください/);
});

test("名前の文字列に続きがあるテストは、名前より後の番号を失敗にする", () => {
  const found = unboundIn({
    "src/a.test.ts": [
      'it("[NOTE-001] 保存したノートは" + "[NOTE-002] 残る", () => {',
      '  log("[NOTE-003]");',
      "});",
      'it.each(cases)("%s は" /* 続き */ + "[NOTE-004] 残る", () => {});',
      'it("[NOTE-005] コメントを挟む" /* , */ // )',
      "  , () => {",
      '  log("[NOTE-006]");',
      "});",
      'test("[NOTE-007] 本体が無い" /* 後で書く */);',
      'it("行のコメントに区切り" // a, b)',
      '  + "[NOTE-008]", () => {});',
    ].join("\n"),
  });
  assert.deepEqual(found, [
    "src/a.test.ts:1 NOTE-002",
    "src/a.test.ts:2 NOTE-003",
    "src/a.test.ts:4 NOTE-004",
    "src/a.test.ts:11 NOTE-008",
  ]);
});

test("本体の終わりを読めないテストは、名前より後の番号を失敗にする", () => {
  const found = unboundIn({
    "src/a.test.ts": [
      "if (!s) /'/.test(s);",
      'it("[NOTE-001] 保存する", () => {',
      "  // 1(",
      '  log("[NOTE-002]");',
      "});",
      'it.each`a`("[NOTE-003] 読み取れない形", () => {});',
      "// 2)",
      'it.skip("[NOTE-004] 動かさない", () => {',
      '  log("[NOTE-005]");',
      "});",
    ].join("\n"),
  });
  assert.deepEqual(found, ["src/a.test.ts:4 NOTE-002", "src/a.test.ts:6 NOTE-003", "src/a.test.ts:9 NOTE-005"]);
});

test("番号を直前のコメントに書く言語では、直前のコメントと本体のほかの番号を失敗にする", () => {
  const found = unboundIn({
    "crates/a/tests/a.rs": [
      "// [NOTE-001] 離れたコメント",
      "",
      "// [NOTE-002]",
      "#[test]",
      "fn save() {",
      '    assert_eq!(label(), "[NOTE-003]"); // [NOTE-004]',
      "}",
      "// [NOTE-005] 補助の関数のコメント",
      "fn helper() {}",
      "#[rstest]",
      "// [NOTE-006] 読み取れない属性",
      "fn table() {}",
    ].join("\n"),
  });
  assert.deepEqual(found, ["crates/a/tests/a.rs:1 NOTE-001", "crates/a/tests/a.rs:8 NOTE-005", "crates/a/tests/a.rs:11 NOTE-006"]);
});

test("数えないと決めている宣言の番号は、結び付かない番号にしない。ほかにテストが無ければ、テストが無い失敗になる", () => {
  const root = makeRepo({
    "docs/spec/note.md": "# NOTE: ノート\n\n- **NOTE-001** ［単体］ 保存する。\n- **NOTE-002** ［単体］ 消す。\n",
    "src/a.test.ts": [
      'it.skip("[NOTE-001] 動かさない", () => {',
      '  log("[NOTE-001]");',
      "});",
      'test.todo("[NOTE-001] これから書く");',
      'test.fixme("[NOTE-001] 直すまで動かさない", async () => {});',
      'it.skip.each<Row>(cases)("[NOTE-001] 表", () => {});',
      'it("[NOTE-002] 消す", () => {});',
    ].join("\n"),
    "crates/a/tests/a.rs": '// [NOTE-001]\n#[test]\n#[ignore = "[NOTE-001] 手で動かす"]\nfn save() {}\n',
  });
  const { problems } = checkRepository({ root });
  assert.equal(problems.length, 1, problems.join("\n"));
  assert.match(problems[0], /^NOTE-001［単体］を参照するテストがありません/);
});

test("テストの置き場所で層を分ける（e2e/・src-tauri/・それ以外）。テストでないファイルと node_modules は読まない", () => {
  const root = makeRepo({
    "crates/core/src/notes.rs": "// [NOTE-001]\n#[test]\nfn core_test() {}\n",
    "src-tauri/src/commands.rs": "// [NOTE-002]\n#[tokio::test]\nasync fn command_test() {}\n",
    "src/App.test.tsx": 'it("[NOTE-003] 画面", () => {});\n',
    "src/App.tsx": 'it("[NOTE-004] テストのファイルではない", () => {});\n',
    "scripts/check.test.mjs": 'test("[NOTE-005] スクリプト", () => {});\n',
    "e2e/specs/notes.e2e.ts": 'it("[NOTE-006] 実アプリ", async () => {});\n',
    "e2e/tests/launch.rs": "// [NOTE-007]\n#[test]\nfn e2e_in_rust() {}\n",
    "e2e/node_modules/pkg/index.test.js": 'it("[NOTE-008] 依存関係のテスト", () => {});\n',
    "target/debug/x.rs": "// [NOTE-009]\n#[test]\nfn build_output() {}\n",
  });
  assert.deepEqual(
    scanTests(root).map((found) => `${found.area} ${found.file} ${found.ids.join(",")}`),
    [
      "other crates/core/src/notes.rs NOTE-001",
      "tauri src-tauri/src/commands.rs NOTE-002",
      "other src/App.test.tsx NOTE-003",
      "other scripts/check.test.mjs NOTE-005",
      "e2e e2e/specs/notes.e2e.ts NOTE-006",
      "e2e e2e/tests/launch.rs NOTE-007",
    ],
  );
});

test("この検査自身のテストの見本は数えない。項目の本物のテストが無ければ不合格", () => {
  const sample = 'it("[NOTE-002] B", () => {});\n';
  const root = coveredRepo({ "src/App.test.tsx": "", "scripts/check-spec-coverage.test.mjs": sample });
  assert.deepEqual(
    scanTests(root).map(({ file }) => file),
    ["crates/core/src/notes.rs"],
  );
  assert.deepEqual(checkRepository({ root }).problems, [
    "NOTE-002［単体・E2E］を参照するテストがありません（docs/spec/note.md:4）",
  ]);
});

test("実 API テストは専用のワークフローで実行する属性のものを数える", () => {
  const liveApiTest = '// [CMP-020]\n#[tokio::test]\n#[ignore = "live-api.yml で流す"]\nasync fn live_api() {}\n';
  const ignoredTest = "// [NOTE-001]\n#[test]\n#[ignore]\nfn ignored() {}\n";
  const root = makeRepo({
    "crates/core/tests/live_api.rs": `${liveApiTest}\n${ignoredTest}`,
    "crates/core/tests/other.rs": liveApiTest,
  });
  assert.deepEqual(
    scanTests(root).map(({ file, ids }) => ({ file, ids })),
    [{ file: "crates/core/tests/live_api.rs", ids: ["CMP-020"] }],
  );
});

// ---- 未対応の一覧・欠番・チェックリスト ----

test("未対応の一覧: 「ID 区分」の行を、見出しごとに読む", () => {
  const { entries, problems } = parsePending(
    [
      "# コメント",
      "## E2E のテスト待ち",
      "NOTE-001 e2e",
      "NOTE-002 e2e   # 行の途中からのコメント",
      "",
      "## コマンドの層",
      "REC-003 test",
      "REC-001 tauri",
    ].join("\n"),
  );
  assert.deepEqual(problems, []);
  assert.deepEqual(entries, [
    { id: "NOTE-001", kind: "e2e", section: "E2E のテスト待ち", line: 3 },
    { id: "NOTE-002", kind: "e2e", section: "E2E のテスト待ち", line: 4 },
    { id: "REC-003", kind: "test", section: "コマンドの層", line: 7 },
    { id: "REC-001", kind: "tauri", section: "コマンドの層", line: 8 },
  ]);
});

test("未対応の一覧: 形の違う行と、同じ行の重複を知らせる", () => {
  const { entries, problems } = parsePending("NOTE-001\nNOTE-002 unit\nnote-003 e2e\nNOTE-004 e2e 余分\nNOTE-005 e2e\nNOTE-005 e2e\nNOTE-005 test\n");
  assert.deepEqual(
    entries.map((entry) => `${entry.id} ${entry.kind}`),
    ["NOTE-005 e2e", "NOTE-005 test"],
  );
  assert.equal(problems.length, 5);
  assert.match(problems[0], /pending\.txt:1 行の形が違います（「ID 区分」。区分は test・tauri・e2e のどれか）: NOTE-001/);
  assert.match(problems[4], /pending\.txt:6 NOTE-005 e2e が 2 回書かれています/);
});

test("欠番の一覧とチェックリストから ID を読む", () => {
  const retired = parseRetired("# 欠番\nNOTE-021\nREC-022  # 統合した\nnot an id\n");
  assert.deepEqual([...retired.ids], ["NOTE-021", "REC-022"]);
  assert.equal(retired.problems.length, 1);

  const ids = checklistIds("対応: REL-001、REL-002\n| A-1 | 5 分 | [KEY-004] |\nA-12 や UTF-8、XREL-0011 は ID の形ではない。SHA-256 は形だけ同じ\n");
  assert.deepEqual([...ids], ["REL-001", "REL-002", "KEY-004", "SHA-256"]);
});

const CHECKLIST = [
  "# チェックリスト",
  "",
  "## 準備（10 分）",
  "",
  "PC を用意する。",
  "",
  "### A-1. 起動（操作 3 分、待ち時間 約 65 分）",
  "",
  "1. 起動する（NOTE-009）。",
  "",
  "対応: NOTE-001、NOTE-002",
  "対応: NOTE-002・NOTE-003",
  "",
  "#### 後片付け",
  "",
  "消す。",
  "",
  "#### 索引の作り直し",
  "",
  "```text",
  "## 見出しではない",
  "対応: NOTE-008",
  "```",
  "",
  "対応: NOTE-004",
  "",
  "#### 控え",
  "",
  "残す。",
  "",
  "## 公開の直後",
  "",
  "見る。",
  "",
];

test("チェックリストを、「対応」の行がある節ごとに、名前・番号・文に分ける", () => {
  for (const newline of ["\n", "\r\n"]) {
    const procedures = parseProcedures(CHECKLIST.join(newline));
    assert.deepEqual(
      procedures.map(({ name, title, line, ids }) => ({ name, title, line, ids })),
      [
        { name: "起動", title: "A-1. 起動（操作 3 分、待ち時間 約 65 分）", line: 7, ids: ["NOTE-001", "NOTE-002", "NOTE-003"] },
        { name: "索引の作り直し", title: "索引の作り直し", line: 18, ids: ["NOTE-004"] },
      ],
    );
    // 「対応」の行の無い小見出しの節は、それを含む手順の文にする。「対応」の行のある小見出しの節は、別の手順にする
    assert.deepEqual(
      procedures.map(({ body }) => body.filter(Boolean)),
      [
        ["1. 起動する（NOTE-009）。", "後片付け", "消す。", "控え", "残す。"],
        ["```text", "## 見出しではない", "対応: NOTE-008", "```"],
      ],
    );
  }
});

// ---- 検査 ----

test("すべての項目にテストとチェックリストがそろっていれば合格し、件数を数える", () => {
  const items = spec([
    "- **NOTE-001** ［単体］ A。",
    "- **NOTE-002** ［単体・E2E］ B。",
    "- **NOTE-003** ［結合・手動］ C。",
    "- **NOTE-004** ［手動］ D。",
    "- **NOTE-005** ［未検証］ E。",
    "- **NOTE-006** ［E2E］〔見直し予定〕 F。",
  ]);
  const { problems, summary } = checkCoverage({
    items,
    tests: [
      ref(["NOTE-001", "NOTE-002"]),
      ref(["NOTE-002", "NOTE-006"], "e2e"),
      ref(["NOTE-003"], "tauri"),
      ref([]),
    ],
    checklist: new Set(["NOTE-003", "NOTE-004"]),
  });
  assert.deepEqual(problems, []);
  assert.deepEqual(
    { ...summary, pendingSections: undefined },
    {
      total: 6,
      automated: 4,
      covered: 4,
      pendingIds: 0,
      pendingLines: { test: 0, tauri: 0, e2e: 0 },
      pendingSections: undefined,
      manual: 2,
      manualOnly: 1,
      unverified: 1,
      review: 1,
      waiting: 0,
      tests: 4,
      taggedTests: 3,
    },
  );
});

test("テストのない項目・E2E のない項目・チェックリストにない項目は不合格", () => {
  const items = spec([
    "- **NOTE-001** ［単体］ A。",
    "- **NOTE-002** ［単体・E2E］ B。",
    "- **NOTE-003** ［結合・手動］ C。",
    "- **NOTE-004** ［E2E］ D。",
  ]);
  const { problems, summary } = checkCoverage({
    items,
    // E2E のテストからの参照だけでは、単体・結合のテストの代わりにならない。逆も同じ
    tests: [ref(["NOTE-001"], "e2e"), ref(["NOTE-002", "NOTE-003", "NOTE-004"])],
  });
  assert.deepEqual(problems, [
    "NOTE-001［単体］を参照するテストがありません（docs/spec/note.md:1）",
    "NOTE-002［単体・E2E］を参照する E2E のテスト（e2e/ の下）がありません（docs/spec/note.md:2）",
    "NOTE-003［結合・手動］が、実機チェックリスト（docs/release-checklist.md）に載っていません",
    "NOTE-004［E2E］を参照する E2E のテスト（e2e/ の下）がありません（docs/spec/note.md:4）",
  ]);
  assert.equal(summary.covered, 0);
});

test("仕様一覧にない ID を参照するテスト・チェックリスト・未対応の一覧は不合格", () => {
  const items = spec(["- **NOTE-001** ［単体］ A。", "- **NOTE-002** ［単体］ B。"]);
  const { problems } = checkCoverage({
    items,
    tests: [ref(["NOTE-001", "NOTE-002", "NOTE-099"])],
    pending: [pend("REC-001", "test")],
    // SHA-256 のように、仕様の接頭辞でないものは ID とみなさない
    checklist: new Set(["NOTE-002", "NOTE-077", "SHA-256"]),
  });
  assert.deepEqual(problems, [
    "other/x.test.ts:1 テスト「テスト」が、仕様一覧にない ID [NOTE-099] を参照しています",
    "docs/spec/pending.txt:1 REC-001 は仕様一覧にありません（一覧から消してください）",
    "docs/release-checklist.md に NOTE-002 が載っていますが、仕様一覧の種類に「手動」がありません",
    "docs/release-checklist.md が、仕様一覧にない ID NOTE-077 を参照しています",
  ]);
});

test("未対応の一覧に載っている項目は、テストがなくても合格にする", () => {
  const items = spec([
    "- **NOTE-001** ［結合］ まだテストがない。",
    "- **NOTE-002** ［単体・結合・E2E］ 単体のテストだけある。",
    "- **NOTE-003** ［E2E］ E2E だけの項目。",
    "- **NOTE-004** ［単体］ そろっている。",
  ]);
  const { problems, summary } = checkCoverage({
    items,
    tests: [ref(["NOTE-002", "NOTE-004"])],
    pending: [
      pend("NOTE-001", "test", "コマンドの層"),
      pend("NOTE-002", "tauri", "コマンドの層"),
      pend("NOTE-002", "e2e", "E2E"),
      pend("NOTE-003", "e2e", "E2E"),
    ],
  });
  assert.deepEqual(problems, []);
  assert.equal(summary.covered, 1);
  assert.equal(summary.pendingIds, 3);
  assert.deepEqual(summary.pendingLines, { test: 1, tauri: 1, e2e: 2 });
  assert.deepEqual(summary.pendingSections, [
    { name: "コマンドの層", count: 2 },
    { name: "E2E", count: 2 },
  ]);
});

test("未対応の一覧に載っているのに、もうテストがある項目は不合格（一覧から消し忘れ）", () => {
  const items = spec([
    "- **NOTE-001** ［結合］ A。",
    "- **NOTE-002** ［単体・結合］ B。",
    "- **NOTE-003** ［単体・E2E］ C。",
  ]);
  const { problems } = checkCoverage({
    items,
    tests: [ref(["NOTE-001", "NOTE-003"]), ref(["NOTE-002"], "tauri"), ref(["NOTE-003"], "e2e")],
    pending: [pend("NOTE-001", "test"), pend("NOTE-002", "tauri"), pend("NOTE-003", "e2e")],
  });
  assert.deepEqual(problems, [
    "NOTE-001 は未対応の一覧（test）に載っていますが、参照するテストがあります。一覧から消してください",
    "NOTE-002 は未対応の一覧（tauri）に載っていますが、src-tauri/ のテストからの参照があります。一覧から消してください",
    "NOTE-003 は未対応の一覧（e2e）に載っていますが、e2e/ のテストからの参照があります。一覧から消してください",
  ]);
});

test("未対応の一覧の区分が、項目の種類やテストの状況と合わなければ不合格", () => {
  const items = spec([
    "- **NOTE-001** ［手動］ 手動だけ。",
    "- **NOTE-002** ［単体］ E2E の種類がない。",
    "- **NOTE-003** ［単体］ テストが 1 つもないのに tauri。",
    "- **NOTE-004** ［単体］ test と tauri の両方。",
    "- **NOTE-005** ［手動］ 手動だけなのに、テストが参照している。",
  ]);
  const { problems } = checkCoverage({
    items,
    tests: [ref(["NOTE-002", "NOTE-005"])],
    pending: [
      pend("NOTE-001", "test"),
      pend("NOTE-002", "e2e"),
      pend("NOTE-003", "tauri"),
      pend("NOTE-004", "test"),
      pend("NOTE-004", "tauri"),
    ],
    checklist: new Set(["NOTE-001", "NOTE-005"]),
  });
  assert.deepEqual(problems, [
    "NOTE-001 は未対応の一覧（test）に載っていますが、種類に「単体」「結合」がありません",
    "NOTE-002 は未対応の一覧（e2e）に載っていますが、種類に「E2E」がありません",
    "NOTE-003［単体］を参照するテストがありません（docs/spec/note.md:3）",
    "NOTE-004 が、未対応の一覧に test と tauri の両方で載っています（どちらか一方にしてください）",
    "NOTE-005［手動］をテストが参照しています。仕様一覧の種類に「単体」か「結合」を足してください",
  ]);
});

test("〔実装待ち〕の印の付いた項目は、未対応の一覧に載っていなければ不合格", () => {
  const items = spec([
    "- **NOTE-001** ［単体］〔実装待ち〕 実装とテストがそろった。",
    "- **NOTE-002** ［単体・結合］〔実装待ち〕 まだ。",
  ]);
  const { problems, summary } = checkCoverage({
    items,
    tests: [ref(["NOTE-001", "NOTE-002"])],
    pending: [pend("NOTE-002", "tauri")],
  });
  assert.deepEqual(problems, [
    "NOTE-001 に〔実装待ち〕の印がありますが、未対応の一覧に載っていません（実装とテストがそろったら、印を外してください）",
  ]);
  assert.equal(summary.waiting, 2);
});

test("欠番にした ID を項目に使っていれば不合格", () => {
  const items = spec(["- **NOTE-001** ［単体］ A。"]);
  const { problems } = checkCoverage({ items, tests: [ref(["NOTE-001"])], retired: new Set(["NOTE-001", "NOTE-002"]) });
  assert.deepEqual(problems, ["NOTE-001 は欠番です（docs/spec/retired.txt）。項目には新しい番号を使ってください"]);
});

test("--strict では、未対応の一覧に残っている行をすべて不足として数える", () => {
  const items = spec(["- **NOTE-001** ［結合］ A。", "- **NOTE-002** ［単体・E2E］ B。", "- **NOTE-003** ［単体］ C。"]);
  const input = {
    items,
    tests: [ref(["NOTE-002", "NOTE-003"])],
    pending: [pend("NOTE-001", "test"), pend("NOTE-002", "tauri"), pend("NOTE-002", "e2e")],
  };
  assert.deepEqual(checkCoverage(input).problems, []);
  assert.deepEqual(checkCoverage({ ...input, strict: true }).problems, [
    "NOTE-001 が未対応です（参照するテストがない）",
    "NOTE-002 が未対応です（src-tauri/ のテストからの参照がない）",
    "NOTE-002 が未対応です（e2e/ のテストからの参照がない）",
  ]);
});

test("件数の要約を Markdown の表にする", () => {
  const items = spec(["- **NOTE-001** ［単体］ A。", "- **NOTE-002** ［E2E・手動］ B。"]);
  const { summary } = checkCoverage({
    items,
    tests: [ref(["NOTE-001"])],
    pending: [pend("NOTE-002", "e2e", "E2E のテスト待ち")],
    checklist: new Set(["NOTE-002"]),
  });
  const table = formatSummary(summary);
  assert.match(table, /^\| 仕様とテストの対応 \| 件数 \|\n\| --- \| ---: \|\n\| 仕様の項目 \| 2 \|\n/);
  assert.match(table, /\| テストあり（求めるテストがすべてそろっている項目） \| 1 \|/);
  assert.match(table, /\| 未対応（未対応の一覧に載っている項目） \| 1 \|/);
  assert.match(table, /\| 手動（実機チェックリストで確かめる項目） \| 1 \|/);
  assert.match(table, /\| 未対応の理由 \| 行数 \|\n\| --- \| ---: \|\n\| E2E のテスト待ち \| 1 \|\n$/);
});

// ---- コマンド ----

/** 仕様 3 項目（単体 / 単体・E2E / 手動）と、それに合うテスト・一覧・チェックリストを持つ仮のリポジトリ */
function coveredRepo(overrides = {}) {
  return makeRepo({
    "docs/spec/README.md": "# 仕様一覧\n\n- **ここは項目として読まない** ［単体］ 説明の例。\n",
    "docs/spec/note.md": "# NOTE\n\n- **NOTE-001** ［単体］ A。\n- **NOTE-002** ［単体・E2E］ B。\n",
    "docs/spec/rel.md": "# REL\n\n- **REL-001** ［手動］ C。\n",
    "docs/spec/pending.txt": "## E2E のテスト待ち\nNOTE-002 e2e\n",
    "docs/spec/retired.txt": "# 欠番\n",
    "docs/release-checklist.md": "# チェックリスト\n\n対応: REL-001\n",
    "crates/core/src/notes.rs": "// [NOTE-001]\n#[test]\nfn a() {}\n",
    "src/App.test.tsx": 'it("[NOTE-002] B", () => {});\n',
    ...overrides,
  });
}

test("リポジトリを調べる: 仕様一覧・テスト・未対応の一覧・チェックリストを読んで突き合わせる", () => {
  const ok = checkRepository({ root: coveredRepo() });
  assert.deepEqual(ok.problems, []);
  assert.equal(ok.summary.total, 3);
  assert.equal(ok.summary.covered, 1);
  assert.equal(ok.summary.pendingIds, 1);

  const strict = checkRepository({ root: coveredRepo(), strict: true });
  assert.deepEqual(strict.problems, ["NOTE-002 が未対応です（e2e/ のテストからの参照がない）"]);

  // e2e/ にテストができたら、一覧から消すまで不合格
  const withE2e = coveredRepo({ "e2e/notes.spec.ts": 'it("[NOTE-002] B", async () => {});\n' });
  assert.match(checkRepository({ root: withE2e }).problems[0], /NOTE-002 は未対応の一覧（e2e）に載っていますが/);

  // 一覧もチェックリストもなければ、足りないものをすべて知らせる
  const bare = coveredRepo({ "docs/spec/pending.txt": "", "docs/release-checklist.md": "" });
  assert.equal(checkRepository({ root: bare }).problems.length, 2);
});

test("種類「手動」の番号が、チェックリストにあっても、どの手順の「対応」の行にも無ければ不合格", () => {
  const missing = "REL-001［手動］が、実機チェックリスト（docs/release-checklist.md）のどの手順の「対応」の行にもありません。確かめる手順の「対応」の行に足してください";
  const problemsOf = (...checklist) => checkRepository({ root: coveredRepo({ "docs/release-checklist.md": checklist.join("\n") }) }).problems;
  assert.deepEqual(problemsOf("# 一覧", "", "## 起動", "", "起動する（REL-001）。"), [missing]);
  assert.deepEqual(problemsOf("# 一覧", "", "## 起動", "", "```", "対応: REL-001", "```"), [missing]);
  assert.deepEqual(problemsOf("対応: REL-001", "", "## 起動"), [missing]);
  assert.deepEqual(problemsOf("# 一覧", "", "## 起動", "", "起動する。", "", "対応: REL-001"), []);
});

test("チェックリストの手順の名前が重複していれば不合格", () => {
  const checklist = ["## A-1. 起動（5 分）", "", "対応: REL-001", "", "## A-2. 起動", "", "対応: REL-001"].join("\n");
  assert.deepEqual(checkRepository({ root: coveredRepo({ "docs/release-checklist.md": checklist }) }).problems, [
    "docs/release-checklist.md:5 手順「起動」が重複しています（1 行目にもあります）。どちらかの見出しの文を変えてください",
  ]);
});

test("コマンドとして実行すると、要約を標準出力に書き、未対応の一覧は減らすだけにするよう伝える", () => {
  const root = coveredRepo();
  const summaryFile = join(root, "summary.md");
  const ok = spawnSync(process.execPath, [SCRIPT, "--root", root], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "", GITHUB_STEP_SUMMARY: summaryFile },
  });
  assert.equal(ok.status, 0, ok.stderr);
  assert.match(ok.stdout, /\| 仕様の項目 \| 3 \|/);
  assert.match(ok.stdout, /未対応の項目が 1 件あります（docs\/spec\/pending\.txt）。この一覧は減らすだけにしてください。/);
  // ジョブの Summary にも同じ表を出す
  const written = readFileSync(summaryFile, "utf8");
  assert.match(written, /^### 仕様とテストの対応\n\n\| 仕様とテストの対応 \| 件数 \|/);
  assert.match(written, /\| 未対応（未対応の一覧に載っている項目） \| 1 \|/);
});

test("コマンドとして実行し、問題があれば終了コード 1 で一覧を出す。--strict は未対応も問題にする", () => {
  const root = coveredRepo({ "src/App.test.tsx": 'it("[NOTE-009] 書き間違い", () => {});\n' });
  const env = { ...process.env, GITHUB_ACTIONS: "", GITHUB_STEP_SUMMARY: "" };
  const bad = spawnSync(process.execPath, [SCRIPT, "--root", root], { encoding: "utf8", env });
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /エラー: 仕様とテストの対応に問題があります（2 件）/);
  assert.match(bad.stderr, /- src\/App\.test\.tsx:1 テスト「\[NOTE-009\] 書き間違い」が、仕様一覧にない ID \[NOTE-009\] を参照しています/);
  assert.match(bad.stderr, /- NOTE-002［単体・E2E］を参照するテストがありません/);

  const strict = spawnSync(process.execPath, [SCRIPT, "--root", coveredRepo(), "--strict"], { encoding: "utf8", env });
  assert.equal(strict.status, 1);
  assert.match(strict.stderr, /問題があります（1 件）〔--strict: 未対応の一覧を見逃さない〕\n- NOTE-002 が未対応です/);

  const unknown = spawnSync(process.execPath, [SCRIPT, "--unknown"], { encoding: "utf8", env });
  assert.equal(unknown.status, 1);
  assert.match(unknown.stderr, /使い方: node scripts\/check-spec-coverage\.mjs \[--strict\] \[--root <リポジトリのルート>\]/);
});

// ---- 本物の API のテストを実行するワークフロー ----

const LIVE_API_RS = '#[tokio::test]\n#[ignore = "live-api.yml で流す"]\nasync fn live() {}\n';
const LIVE_API_PROBLEM = /^\.github\/workflows\/live-api\.yml .*--test live_api と --include-ignored/;
const BUILD_STEP = "      - run: cargo test -p core --test live_api --locked --no-run";

/** 専用のワークフローで実行するテストがある仮のリポジトリ。steps は live-api.yml の行 */
function liveApiRepo(steps, newline = "\n") {
  return coveredRepo({
    "crates/core/tests/live_api.rs": LIVE_API_RS,
    ".github/workflows/live-api.yml": ["jobs:", "  live-api:", "    steps:", ...steps, ""].join(newline),
  });
}

function assertLiveApiProblem(root, message) {
  const { problems } = checkRepository({ root });
  assert.equal(problems.length, 1, message);
  assert.match(problems[0], LIVE_API_PROBLEM, message);
}

test("live-api.yml: 専用のワークフローで実行するテストがなければ調べない", () => {
  const plain = "#[tokio::test]\nasync fn plain() {}\n";
  assert.deepEqual(checkRepository({ root: coveredRepo() }).problems, []);
  assert.deepEqual(checkRepository({ root: coveredRepo({ "crates/core/tests/live_api.rs": plain }) }).problems, []);
});

test("live-api.yml: 1 行の run: に --test live_api と --include-ignored があれば合格する", () => {
  const run = "cargo test -p core --test live_api --locked -- --include-ignored --nocapture";
  for (const newline of ["\n", "\r\n"]) {
    const root = liveApiRepo([BUILD_STEP, "      - name: テスト", `        run: ${run}`], newline);
    assert.deepEqual(checkRepository({ root }).problems, []);
  }
});

test("live-api.yml: --test live_api の行に --include-ignored がなければ不合格。--strict でも同じ", () => {
  const cases = {
    ビルドだけ: [BUILD_STEP],
    指定なし: [BUILD_STEP, "      - run: cargo test -p core --test live_api --locked -- --nocapture"],
    別の行に指定: [BUILD_STEP, "      - run: cargo test -p core --test other -- --include-ignored"],
  };
  for (const [name, steps] of Object.entries(cases)) assertLiveApiProblem(liveApiRepo(steps), name);

  const { problems } = checkRepository({ root: liveApiRepo([BUILD_STEP]), strict: true });
  assert.equal(problems.filter((problem) => LIVE_API_PROBLEM.test(problem)).length, 1);
});

test("live-api.yml: --test live_api の run: の行がなければ不合格", () => {
  const command = "cargo test -p core --test live_api -- --include-ignored";
  const cases = {
    コメントの行だけ: [`      # run: ${command}`, "      - run: cargo build"],
    複数行のrun: ["      - run: |", `          ${command}`],
    別のテスト対象: ["      - run: cargo test -p core --test live_api_other -- --include-ignored"],
  };
  for (const [name, steps] of Object.entries(cases)) assertLiveApiProblem(liveApiRepo(steps), name);
});

test("live-api.yml: ワークフローがないか読めなければ不合格", () => {
  const missing = coveredRepo({ "crates/core/tests/live_api.rs": LIVE_API_RS });
  assertLiveApiProblem(missing, "ファイルがない");

  // 同じ名前のフォルダを置いて、ファイルとして読めない状態にする
  const unreadable = coveredRepo({
    "crates/core/tests/live_api.rs": LIVE_API_RS,
    ".github/workflows/live-api.yml/keep": "",
  });
  assertLiveApiProblem(unreadable, "読めない");
});

test("仕様一覧のフォルダがない・項目がないときは、分かるメッセージで終わる", () => {
  assert.throws(() => checkRepository({ root: makeRepo({ "README.md": "" }) }), /docs[\\/]spec を読めません/);
  assert.throws(
    () => checkRepository({ root: makeRepo({ "docs/spec/note.md": "# NOTE\n" }) }),
    /docs[\\/]spec に仕様の項目がありません/,
  );
});

// ---- 番号の外の行 ----

/** 仕様のファイルの番号の外の行を「行番号: 文」にする */
const outsideOf = (lines) => parseSpecFile("docs/spec/note.md", lines.join("\n")).outside.map(({ line, text }) => `${line}: ${text}`);

test("番号の外の行: 紹介の段落の後の段落、節の地の文と表、項目の直後の字下げのない行はどれにも入らない", () => {
  assert.deepEqual(
    outsideOf([
      "# NOTE: ノート",
      "",
      "紹介の 1 行目。",
      "紹介の 2 行目。",
      "",
      "2 つ目の段落。",
      "",
      "## 節",
      "",
      "節の地の文。",
      "",
      "| 表 |",
      "| --- |",
      "- 番号のない箇条書き",
      "- **NOTE-001** ［単体］ A。",
      "字下げのない行。",
      "### 詳しい説明",
      "見出しが「説明」でない節の行。",
    ]),
    [
      "6: 2 つ目の段落。",
      "10: 節の地の文。",
      "12: | 表 |",
      "13: | --- |",
      "14: - 番号のない箇条書き",
      "16: 字下げのない行。",
      "18: 見出しが「説明」でない節の行。",
    ],
  );
  // 題の直後の箇条書きと表は、紹介の段落にしない
  assert.deepEqual(outsideOf(["# NOTE", "", "- 箇条書き"]), ["3: - 箇条書き"]);
  assert.deepEqual(outsideOf(["# NOTE", "", "| 表 |"]), ["3: | 表 |"]);
  // 題のないファイルには、紹介の段落がない
  assert.deepEqual(outsideOf(["地の文。"]), ["1: 地の文。"]);
});

test("番号の外の行: 「説明」の節は、表・箇条書き・小見出し・コードブロックを含み、同じ深さの見出しで終わる", () => {
  const parsed = parseSpecFile(
    "docs/spec/note.md",
    [
      "# NOTE",
      "",
      "紹介。",
      "",
      "## 節",
      "",
      "- **NOTE-001** ［単体］ A。",
      "",
      "  項目の続きの行。",
      "",
      "### 説明",
      "",
      "理由の文。",
      "| 表 |",
      "- 箇条書き",
      "#### 小見出し",
      "```text",
      "# コードの中の行は見出しにしない",
      "```",
      "### 次の節",
      "外の行。",
      "## 説明",
      "節の説明。",
    ].join("\r\n"),
  );
  assert.deepEqual(parsed.outside.map(({ line }) => line), [21]);
  assert.deepEqual(parsed.prose.map(({ line }) => line), [3, 13, 14, 15, 17, 18, 19, 23]);
  assert.deepEqual(parsed.items[0].body, [{ text: "  項目の続きの行。", line: 9 }]);
});

test("番号の外の行は、続いている行を 1 件にまとめて失敗にする", () => {
  const root = coveredRepo({
    "docs/spec/note.md": "# NOTE\n\n紹介。\n\n## 節\n\n地の文。\n続きの地の文。\n\n- **NOTE-001** ［単体］ A。\n- **NOTE-002** ［単体・E2E］ B。\n",
  });
  assert.deepEqual(checkRepository({ root }).problems, [
    "docs/spec/note.md:7 番号の付いていない行があります（8 行目まで）: 地の文。。動きを書いた文は番号の付いた項目にし、理由や背景の説明は見出し「説明」の節に移してください",
  ]);
});

// ---- 文の数 ----

const countOf = (lines) => itemSentences([...spec(lines).values()][0]).count;

test("文の数は「。」で数える。かっこ・かぎかっこ・コードの中の「。」は数えない", () => {
  assert.equal(countOf(["- **NOTE-001** ［単体］ A。B。C。"]), 3);
  assert.equal(countOf(["- **NOTE-001** ［単体］ A（B。C。（D。）E。）と「F。「G。」H。」と `I。J` を K。"]), 1);
  assert.deepEqual(splitSentences("A。B"), { sentences: ["A。", "B"], closed: 1 });
});

test("続きの行は、地の文は「。」で数え、箇条書きと表の行は 1 行を 1 文にする。表の見出しと区切りの行は数えない", () => {
  const lines = [
    "- **NOTE-001** ［単体］ A。",
    "  地の文の 1 つ目。地の文の 2 つ目。",
    "  - 箇条書き。2 つの文。",
    "  1. 番号の箇条書き",
    "",
    "  | 見出し | 列 |",
    "  | --- | --- |",
    "  | 行。行。 | a |",
    "  | 行 | b |",
  ];
  assert.equal(countOf(lines), 7);
});

test("4 文以上の番号は、一覧に無ければ失敗にする。3 文までは成功する", () => {
  assert.deepEqual(checkCoverage({ items: spec(["- **NOTE-001** ［単体］ A。B。C。"]), tests: [ref(["NOTE-001"])] }).problems, []);
  assert.deepEqual(checkCoverage({ items: spec(["- **NOTE-001** ［単体］ A。B。C。D。"]), tests: [ref(["NOTE-001"])] }).problems, [
    "docs/spec/note.md:1 NOTE-001 の文が 4 文あります。1 つの番号は 3 文までです。項目を分けて、新しい番号を付けてください",
  ]);
});

test("文の多い項目の一覧: 数が合う間は成功し、増えた・減った・3 文以下・仕様に無い番号は失敗にする", () => {
  const items = spec(["- **NOTE-001** ［単体］ A。B。C。D。E。"]);
  const problems = (entries, target = items) =>
    checkCoverage({ items: target, tests: [ref(["NOTE-001"])], longItems: entries }).problems;
  const listed = (count, id = "NOTE-001") => ({ id, count, line: 9 });
  assert.deepEqual(problems([listed(5)]), []);
  assert.deepEqual(problems([listed(4)]), [
    "docs/spec/long-items.txt:9 NOTE-001（docs/spec/note.md:1）の文の数が、一覧の 4 文より多い 5 文です。足した文は、新しい番号の項目にしてください",
  ]);
  assert.deepEqual(problems([listed(6)]), [
    "docs/spec/long-items.txt:9 NOTE-001（docs/spec/note.md:1）の文の数は 5 文に減りました。一覧の数を 5 に直してください",
  ]);
  assert.deepEqual(problems([listed(5)], spec(["- **NOTE-001** ［単体］ A。B。C。"])), [
    "docs/spec/long-items.txt:9 NOTE-001（docs/spec/note.md:1）の文の数は 3 文になりました。一覧から行を消してください",
  ]);
  assert.deepEqual(problems([listed(5), listed(4, "NOTE-009")]), [
    "docs/spec/long-items.txt:9 NOTE-009 は仕様一覧にありません。一覧から行を消してください",
  ]);
});

test("文の多い項目の一覧と、テストの無い文の一覧の行の形を確かめる", () => {
  const long = parseLongItems("# 説明\nNOTE-001 4\nNOTE-002\nNOTE-003 多い\nNOTE-001 5\n");
  assert.deepEqual(long.entries, [{ id: "NOTE-001", count: 4, line: 2 }]);
  assert.equal(long.problems.length, 3);
  assert.match(long.problems[0], /long-items\.txt:3 行の形が違います。「ID 文の数」/);

  const untested = parseUntested("NOTE-001 単体 # 理由\nNOTE-001 E2E\nNOTE-001 単体\nNOTE-002\nNOTE-003 手動\n");
  assert.deepEqual(untested.entries, [
    { id: "NOTE-001", kind: "単体", line: 1 },
    { id: "NOTE-001", kind: "E2E", line: 2 },
  ]);
  assert.equal(untested.problems.length, 3);
  assert.match(untested.problems[1], /untested\.txt:4 行の形が違います。「ID 種類」（種類は 単体・結合・E2E のどれか）/);
});

// ---- テストの無い文の一覧 ----

const untestedEntry = (id, kind) => ({ id, kind, line: 3 });

test("テストの無い文の一覧に載っている番号と種類は、--strict でもテストを求めない。載っていない種類は求める", () => {
  const items = spec(["- **NOTE-001** ［単体］ A。", "- **NOTE-002** ［単体・E2E］ B。", "- **NOTE-003** ［結合・E2E］ C。"]);
  const input = {
    items,
    tests: [ref(["NOTE-002"])],
    untested: [untestedEntry("NOTE-001", "単体"), untestedEntry("NOTE-002", "E2E"), untestedEntry("NOTE-003", "E2E")],
  };
  for (const strict of [false, true]) {
    const { problems, summary } = checkCoverage({ ...input, strict });
    assert.deepEqual(problems, ["NOTE-003［結合・E2E］を参照するテストがありません（docs/spec/note.md:3）"]);
    assert.equal(summary.covered, 0);
    assert.equal(summary.untested, 3);
    assert.match(formatSummary(summary), /\| テストの無い文の一覧に載っている項目 \| 3 \|\n$/);
  }
});

test("テストの無い文の一覧: テストができた種類・仕様に無い番号・無い種類・未対応の一覧との重複は失敗にする", () => {
  const items = spec(["- **NOTE-001** ［単体・E2E］ A。", "- **NOTE-002** ［手動］ B。", "- **NOTE-003** ［単体］ C。"]);
  const { problems } = checkCoverage({
    items,
    tests: [ref(["NOTE-001"]), ref(["NOTE-001"], "e2e")],
    pending: [pend("NOTE-003", "test")],
    checklist: new Set(),
    untested: [
      untestedEntry("NOTE-001", "結合"),
      untestedEntry("NOTE-001", "単体"),
      untestedEntry("NOTE-001", "E2E"),
      untestedEntry("NOTE-002", "単体"),
      untestedEntry("NOTE-009", "単体"),
      untestedEntry("NOTE-003", "単体"),
    ],
  });
  assert.deepEqual(problems, [
    "docs/spec/untested.txt:3 NOTE-001 の種類に「結合」がありません（docs/spec/note.md:1）。一覧の行を直すか、消してください",
    "docs/spec/untested.txt:3 NOTE-001 単体 のテストがあります。一覧から行を消してください",
    "docs/spec/untested.txt:3 NOTE-001 E2E のテストがあります。一覧から行を消してください",
    "docs/spec/untested.txt:3 NOTE-002 の種類に「単体」がありません（docs/spec/note.md:2）。一覧の行を直すか、消してください",
    "docs/spec/untested.txt:3 NOTE-009 は仕様一覧にありません。一覧から行を消してください",
    "docs/spec/untested.txt:3 NOTE-003 が、未対応の一覧（docs/spec/pending.txt）にも載っています。どちらか一方にしてください",
    "NOTE-002［手動］が、実機チェックリスト（docs/release-checklist.md）に載っていません",
  ]);
});

test("リポジトリを調べるときは、2 つの一覧のファイルも読む", () => {
  const root = coveredRepo({
    "docs/spec/note.md": "# NOTE\n\n- **NOTE-001** ［単体］ A。B。C。D。\n- **NOTE-002** ［単体・E2E］ B。\n- **NOTE-003** ［単体］ C。\n",
    "docs/spec/long-items.txt": "NOTE-001 4\n",
    "docs/spec/untested.txt": "NOTE-003 単体\n",
  });
  assert.deepEqual(checkRepository({ root }).problems, []);
});

// ---- テストの本体 ----

const bodiesOf = (file, lines, newline = "\n") => readTests(file, lines.join(newline)).map((found) => found.body);

test("テストの本体: 文字列・テンプレート・正規表現・コメントの中のかっこは数えず、コメント・空白・テストの名前は除く", () => {
  const [first, second] = bodiesOf("src/a.test.ts", [
    'it("[NOTE-001] 名前 )", async () => {',
    '  const a = ") } ]"; // ) }',
    "  const b = `) ${\"(\" + `}${1}`} }`;",
    "  const c = /\\)[)/]\\}/g.test(a) ? 1 / 2 : (a) / 3; /* ) } */",
    "  const d = value! / 2;",
    "});",
    'it("次のテスト", () => {});',
  ]);
  assert.equal(
    first,
    'it(,async()=>{consta=")}]";constb=`)${"("+`}${1}`}}`;constc=/\\)[)/]\\}/g.test(a)?1/2:(a)/3;constd=value!/2;})',
  );
  assert.equal(second, "it(,()=>{})");
});

test("テストの本体: JSX の文字の中の引用符とかっこは数えない。it.each は表を含める", () => {
  const [jsx, each] = bodiesOf("src/a.test.tsx", [
    'it("[NOTE-001] 画面", () => {',
    "  render(<Dialog title=\"a)\" onClose={() => close(\")\")}>it's :) {count > 0 && <b>(</b>} <br /></Dialog>);",
    "  const list = items.map((item) => <><li key={item}>{item}</li></>);",
    "  const pick = <T,>(value: T) => value;",
    "});",
    'it.each([["a)", 1]])("[NOTE-002] 表 %s", (name) => {});',
  ]);
  assert.match(jsx, /^it\(,.*constpick=<T,>\(value:T\)=>value;\}\)$/);
  assert.equal(each, 'it.each([["a)",1]])(,(name)=>{})');
});

test("テストの本体: Rust の raw 文字列・文字・ライフタイム・入れ子のコメントの中のかっこは数えない", () => {
  const [first, second] = bodiesOf("crates/a/src/lib.rs", [
    "// [NOTE-001]",
    "#[test]",
    '#[should_panic(expected = "}")]',
    "fn a<'a>() -> Result<(), Box<dyn Error>> {",
    "    /* } /* } */ } */",
    "    let x: &'a str = r#\"}\"}\"#; // }",
    "    let y = ['}', '\\'', '\\u{7d}', b'{'];",
    '    let z = br"}" ;',
    "}",
    "",
    "prop_state_machine! {",
    "    #[test]",
    "    fn machine(sequential 1..25 => Desktop);",
    "}",
  ]);
  assert.equal(
    first,
    "#[test]#[should_panic(expected=\"}\")]fn<'a>()->Result<(),Box<dynError>>{letx:&'astr=r#\"}\"}\"#;lety=['}','\\'','\\u{7d}',b'{'];letz=br\"}\";}",
  );
  assert.equal(second, "#[test]fn(sequential1..25=>Desktop);");
});

test("テストの本体: 改行が CRLF でも同じ本体になる", () => {
  const lines = ['it("[NOTE-001] 続き", () => {', '  const a = "前 \\', '後)";', "});"];
  const lf = bodiesOf("src/a.test.ts", lines);
  const crlf = bodiesOf("src/a.test.ts", lines, "\r\n");
  assert.notEqual(lf[0], null);
  assert.deepEqual(crlf, lf);
});

test("テストの本体: 読めないときは null にする", () => {
  assert.deepEqual(bodiesOf("src/a.test.ts", ['it("[NOTE-001] 閉じていない", () => {', '  const a = "x;', "});"]), [null]);
  assert.deepEqual(bodiesOf("src/a.test.ts", ["const sample = `", '  it("[NOTE-001] 文字列の中", () => {});', "`;"]), [null]);
  assert.deepEqual(bodiesOf("crates/a/src/lib.rs", ["#[test]", "fn a() {", '    let x = "', "}"]), [null]);
});

test("かっこかコードが行の中で閉じていない項目は、その行を示して失敗にする", () => {
  const problemsOf = (...content) =>
    checkCoverage({ items: spec(content), tests: [ref(["NOTE-001"])] }).problems.filter((problem) => problem.includes("閉じていません"));
  const head = "- **NOTE-001** ［単体］ ";
  for (const text of ["A（注。B。C。D。E。", "A「注。B。C。D。E。", "`a を出す。B。C。D。E。"]) {
    const problems = problemsOf(`${head}${text}`);
    assert.equal(problems.length, 1, text);
    assert.match(problems[0], /^docs\/spec\/note\.md:1 NOTE-001 の行で、/);
  }
  assert.match(problemsOf(`${head}A。`, "  B（C。", "  D）。")[0], /^docs\/spec\/note\.md:2 /);
  assert.deepEqual(problemsOf(`${head}A（B。）「C。」\`（\`。`, "  ```", "  f( \"（\"", "  ```", "  | （注） |"), []);
});

test("リポジトリを調べるときは、2 つの一覧の行の形の誤りを知らせる", () => {
  for (const [file, content] of [
    ["docs/spec/long-items.txt", "NOTE-001 四\n"],
    ["docs/spec/untested.txt", "NOTE-001 手動\n"],
  ]) {
    const { problems } = checkRepository({ root: coveredRepo({ [file]: content }) });
    assert.ok(
      problems.some((problem) => problem.startsWith(`${file}:1 行の形が違います`)),
      problems.join("\n"),
    );
  }
});
