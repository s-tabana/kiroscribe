// 言語ごとのテストの読み取りの確認。見本の番号を含むため、仕様とテストの対応の検査では読まない（設定の sampleTestFiles）

import assert from "node:assert/strict";
import { test } from "node:test";
import { loadConfig } from "./lib/spec-settings.mjs";
import { readerOf } from "./lib/test-readers.mjs";

const config = loadConfig();

/** 行の並びをテストのファイルとして読む。本体（body）も付ける */
function read(reader, lines, file = "sample") {
  const text = lines.join("\n");
  const { scan, bodies } = readerOf(reader);
  const tests = scan(text, file, config);
  const found = bodies(tests, text, file);
  return tests.map((entry, index) => ({ ...entry, body: found[index] }));
}

/** 「行 名前 番号…」の並び */
const summary = (tests) => tests.map(({ line, name, ids }) => [line, name, ...ids].join(" "));

// ---- Rust ----

test("Rust: 日本語などの文字を含む関数名のテストを、名前の全体で読む", () => {
  const tests = read("rust", [
    "// [NOTE-001]",
    "#[test]",
    "fn 空の一覧は0件() {",
    "    assert_eq!(count(), 0);",
    "}",
    "",
    "/// [NOTE-002] 途中で日本語に変わる",
    "#[tokio::test]",
    "async fn save_して_reload・再表示() {}",
    "",
    "#[test]",
    "fn café_menu() {}",
    "",
    "fn 補助の関数() {}",
  ]);
  assert.deepEqual(summary(tests), ["3 空の一覧は0件 NOTE-001", "9 save_して_reload・再表示 NOTE-002", "12 café_menu"]);
  assert.equal(tests[0].body, "#[test]fn(){assert_eq!(count(),0);}");
});

test("Rust: 複数の行に書いた属性と、fn と同じ行に書いた属性のテストを読み、#[ignore] は数えない", () => {
  const source = [
    "// [NOTE-001]",
    "#[test]",
    "#[should_panic(",
    '    expected = "空の一覧は ] を含まない"',
    ")]",
    "fn 上限を超えると止まる() {",
    "    add();",
    "}",
    "// [NOTE-002]",
    "#[tokio::test(",
    '    flavor = "multi_thread",',
    ")]",
    "async fn 並べて保存する() {}",
    "// [NOTE-003]",
    "#[test] fn 同じ行() {}",
    "fn 同じ行の次の補助() {}",
    "// [NOTE-004]",
    "#[tokio::test] #[allow(unused)] pub(crate) async fn 属性を並べる() {}",
    "#[test] #[ignore] fn 同じ行で動かさない() {}",
    "#[test]",
    "#[ignore =",
    '    "手で動かす"',
    "]",
    "fn 複数の行で動かさない() {}",
    "// [NOTE-005]",
    "#[cfg(",
    "    unix",
    ")] #[test] fn 閉じかっこの行に続ける() {}",
    "const SAMPLE: &str = r#\"",
    "#[test] fn 文字列の中() {}",
    '\"#;',
  ];
  const tests = read("rust", source);
  assert.deepEqual(summary(tests), [
    "6 上限を超えると止まる NOTE-001",
    "13 並べて保存する NOTE-002",
    "15 同じ行 NOTE-003",
    "18 属性を並べる NOTE-004",
    "28 閉じかっこの行に続ける NOTE-005",
  ]);
  assert.deepEqual(
    tests.map(({ body }) => body),
    [
      '#[test]#[should_panic(expected="空の一覧は]を含まない")]fn(){add();}',
      '#[tokio::test(flavor="multi_thread",)]asyncfn(){}',
      "#[test]fn(){}",
      "#[tokio::test]#[allow(unused)]pub(crate)asyncfn(){}",
      "#[cfg(unix)]#[test]fn(){}",
    ],
  );
});

test("Rust: 専用のワークフローで実行するテストは、決まった属性を 1 行で書いたものだけを数える", () => {
  const { testFile, ignoreAttribute } = config.liveApi;
  const tests = read(
    "rust",
    ["#[test]", ignoreAttribute, "fn own_line() {}", `#[test] ${ignoreAttribute} fn same_line() {}`, `#[test] ${ignoreAttribute}`, "fn shared_line() {}"],
    testFile,
  );
  assert.deepEqual(summary(tests), ["3 own_line"]);
});

// ---- JavaScript・TypeScript ----

test("Playwright・vitest: 組・準備・手順の宣言は数えず、テストの宣言だけを数える", () => {
  const tests = read("script", [
    'test.describe("[NOTE-001] 組", () => {',
    '  test.beforeEach("[NOTE-002] 準備", async () => {});',
    '  test("[NOTE-003] 開く", async () => {',
    '    await test.step("[NOTE-004] 手順", async () => {});',
    "  });",
    '  test.only("[NOTE-005] これだけ動かす", async () => {});',
    '  test.fail("[NOTE-006] 失敗することを確かめる", async () => {});',
    '  test.fixme("[NOTE-007] 直すまで動かさない", async () => {});',
    "});",
    'test.describe.serial("[NOTE-008] 順番に動かす組", () => {});',
    'test.describe.skip("[NOTE-009] 動かさない組", () => {});',
    'test.describe.each([1, 2])("[NOTE-010] 表の組 %i", () => {});',
    'it.concurrent.each([1, 2])("[NOTE-011] 表 %i", () => {});',
    'it.skipIf(isWindows)("[NOTE-012] 条件で動かさない", () => {});',
    'it.for([1, 2])("[NOTE-013] 表 %i", () => {});',
    'test.sequential("[NOTE-014] 順番に動かす", () => {});',
  ]);
  assert.deepEqual(
    tests.map(({ line, ids }) => [line, ...ids].join(" ")),
    ["3 NOTE-003", "6 NOTE-005", "7 NOTE-006", "13 NOTE-011", "14 NOTE-012", "15 NOTE-013", "16 NOTE-014"],
  );
});

test("vitest: 型引数を付けた it・test のテストを読み、名前の番号を数える", () => {
  const tests = read("script", [
    'it.each<[string, unknown]>([["a", 1]])("[NOTE-001] 表 %s", (name) => {});',
    'test.each<{ a: Map<string, number> }>(cases)("[NOTE-002] 入れ子の型引数", () => {});',
    "it.each<(value: string) => Promise<void>>(cases)(\"[NOTE-003] 型引数の中の関数の型\", () => {});",
    'it.each<[">", \'(\', `)${string}`]>(cases)("[NOTE-004] 型引数の中の文字列", () => {});',
    "it.each<{",
    "  // > ( のあるコメント",
    "  a: string; /* > ) */",
    "  b: (number | string)[];",
    "}>(cases)(",
    '  "[NOTE-005] 改行とコメント",',
    "  () => {},",
    ");",
    "it.each<[string]> (cases)",
    '  ("[NOTE-006] 型引数の後ろの空白と改行", () => {});',
    "it.each<[string]>",
    "  // 表",
    '  (cases)("[NOTE-007] 型引数の後ろのコメント", () => {});',
    'test<{ page: Page }>("[NOTE-008] 修飾の語が無い", async () => {});',
    'it.concurrent.only.each<Row>(cases)("[NOTE-009] 修飾の語の組み合わせ", () => {});',
    'it.for<Row>(cases)("[NOTE-010] for", () => {});',
    'it<Context>("[NOTE-011] it の型引数", () => {});',
  ], "a.test.ts");
  assert.deepEqual(
    tests.map(({ line, ids }) => [line, ...ids].join(" ")),
    [
      "1 NOTE-001",
      "2 NOTE-002",
      "3 NOTE-003",
      "4 NOTE-004",
      "5 NOTE-005",
      "13 NOTE-006",
      "15 NOTE-007",
      "18 NOTE-008",
      "19 NOTE-009",
      "20 NOTE-010",
      "21 NOTE-011",
    ],
  );
  assert.equal(tests[0].body, 'it.each<[string,unknown]>([["a",1]])(,(name)=>{})');
  assert.ok(tests.every(({ body }) => body !== null));
});

test("vitest: 型引数の形は、.tsx と改行が CRLF のファイルでも読む", () => {
  const tests = read("script", [
    'it.each<[string, Array<number>]>(cases)("[NOTE-001] 画面", () => {\r',
    "  render(<List<string> items={[]}>[ (</List>);\r",
    "});\r",
    "it.each<[string]>\r",
    '(cases)("[NOTE-002] 改行", () => {});\r',
  ], "a.test.tsx");
  assert.deepEqual(summary(tests), ["1 [NOTE-001] 画面 NOTE-001", "4 [NOTE-002] 改行 NOTE-002"]);
  assert.ok(tests.every(({ body }) => body !== null));
});

test("vitest: 型引数の形でも、テストでない宣言と、比較の「<」は数えない", () => {
  const tests = read("script", [
    'test.describe.each<Row>(cases)("[NOTE-001] 表の組", () => {});',
    'it.skip.each<Row>(cases)("[NOTE-002] 動かさない", () => {});',
    "for (let it = 0; it<limit; it += 1) run(it);",
    'if (test<limit && rest > ("[NOTE-003]")) {}',
    'if (test<limit || rest > ("[NOTE-005]")) {}',
    'it.each<[string](cases)("[NOTE-004] 閉じていない型引数", () => {});',
  ], "a.test.ts");
  assert.deepEqual(tests, []);
});

test("vitest: 表のコメントと正規表現に引用符やかっこがある it.each も、テストとして読む", () => {
  const tests = read("script", [
    "it.each([",
    "  // don't trim",
    '  "a",',
    '])("[NOTE-001] 引用符 %s", (value) => {});',
    "it.each([",
    "  // 1) 最初の行",
    '  "a",',
    '])("[NOTE-002] 閉じかっこ %s", (value) => {});',
    "it.each([",
    "  /* ( の開き */",
    '  "a",',
    '])("[NOTE-003] 開きかっこ %s", (value) => {});',
    'it.each([/"/, /\\)/])("[NOTE-004] 正規表現 %s", (value) => {});',
    "it.each<RegExp>([",
    "  /'/, // )",
    '])("[NOTE-005] 型引数 %s", (value) => {});',
  ], "a.test.ts");
  assert.deepEqual(
    tests.map(({ line, ids }) => [line, ...ids].join(" ")),
    ["1 NOTE-001", "5 NOTE-002", "9 NOTE-003", "13 NOTE-004", "14 NOTE-005"],
  );
  assert.ok(tests.every(({ body }) => body !== null));
});

test("Rust: テストの属性と同じ行のコメントの番号を、直前のコメントの番号と同じように読む", () => {
  const tests = read("rust", [
    "#[test] // [NOTE-001]",
    "fn save() {}",
    "// [NOTE-002]",
    "#[tokio::test] /// [NOTE-003]",
    "#[should_panic] // [NOTE-004]",
    "fn remove() {}",
    "#[tokio::test(",
    '    flavor = "multi_thread",',
    ")] // [NOTE-005]",
    "async fn list() {}",
    'const URL: &str = "a"; // [NOTE-006]',
    "#[test]",
    "fn open() {} // [NOTE-007]",
  ]);
  assert.deepEqual(summary(tests), ["2 save NOTE-001", "6 remove NOTE-002 NOTE-003 NOTE-004", "10 list NOTE-005", "13 open"]);
});

// ---- Kotlin ----

test("Kotlin: @Test の付いた関数を、注釈の並べ方・名前の書き方によらず読む", () => {
  const tests = read("kotlin", [
    "package sample",
    "",
    "class CartTest {",
    "    // [NOTE-001][NOTE-002]",
    "    @Test fun addsAnItem() {}",
    "",
    "    /**",
    "     * かごを空にする。",
    "     * [NOTE-003]",
    "     */",
    "    @Test",
    '    @Config(name = "a) fun b(", sizes = [1, 2])',
    "    fun `clears the cart, twice`() {}",
    "",
    "    /* [NOTE-004] */",
    "    @Config(sizes = [1])",
    "    // [NOTE-005]",
    "    @org.junit.Test",
    "    internal suspend fun 合計は0円() {}",
    "",
    "    @Test(expected = IllegalStateException::class) fun untagged() = fails()",
    "}",
    "@Test fun topLevel() {}",
  ]);
  assert.deepEqual(summary(tests), [
    "5 addsAnItem NOTE-001 NOTE-002",
    "13 clears the cart, twice NOTE-003",
    "19 合計は0円 NOTE-004 NOTE-005",
    "21 untagged",
    "23 topLevel",
  ]);
});

test("Kotlin: 離れたコメントと行末のコメントの番号は読まない", () => {
  const tests = read("kotlin", [
    "class CartTest {",
    "    // [NOTE-001]",
    "",
    "    @Test fun blankLineBreaksTheComment() {}",
    "    val size = 1 // [NOTE-002]",
    "    @Test fun afterATrailingComment() { // [NOTE-003]",
    "    }",
    "    // [NOTE-004]",
    "    val limit = 2",
    "    @Test fun afterAnotherDeclaration() {}",
    "}",
  ]);
  assert.deepEqual(summary(tests), ["4 blankLineBreaksTheComment", "6 afterATrailingComment", "10 afterAnotherDeclaration"]);
});

test("Kotlin: @Ignore の付いたテスト、コメントと文字列の中の @Test、テストでない関数は数えない", () => {
  const tests = read("kotlin", [
    "class CartTest {",
    "    // [NOTE-001]",
    "    @Ignore @Test fun ignored() {}",
    "    @Test",
    '    @Ignore("直すまで動かさない")',
    "    fun ignoredWithReason() {}",
    "    // @Test fun commentedOut() {}",
    "    /* @Test fun outer() {} /* @Test fun inner() {} */ @Test fun stillComment() {} */",
    '    private val code = """',
    "        @Test fun inRawString() {}",
    '    """',
    '    private val line = "@Test fun inString() {}"',
    "    @Before fun setUp() {}",
    "    @Test val notAFunction = 1",
    "    @TestOnly fun helper() {}",
    "    private fun helper(): Int = run { return@run 1 }",
    "    @Test fun counted() {}",
    "}",
    '@Ignore("まとめて動かさない")',
    "class OldCartTest(val name: String) : Base({ name }) {",
    "    // [NOTE-002]",
    "    @Test fun inAnIgnoredClass() {}",
    "}",
    "class NextTest { @Test fun afterTheIgnoredClass() {} }",
  ]);
  assert.deepEqual(summary(tests), ["17 counted", "24 afterTheIgnoredClass"]);
});

test("Kotlin の本体: 文字列の ${…} と \"\"\"、入れ子のコメント、文字の中のかっこは数えず、コメントと名前を除く", () => {
  const [first, second, third] = read("kotlin", [
    "class CartTest {",
    "    @Test fun strings() {",
    '        val a = "}${if (ok) "{" else "}${1}"}{"',
    '        val b = """{"n": "${items.map { "}" }}"} \\"""" // }',
    '        val c = $$"""}${literal} $${"}".length} "quoted""""',
    "        val d = listOf('}', '\\'', '\\u007B', '\"') /* } /* } */ } */",
    '        val e = "\\"}" + `odd } name`',
    '        val f = "${names["}"] ?: "https://example.com"}"',
    "    }",
    "",
    "    @Test fun next() {}",
    "    @Test /* 説明 */ fun `renamed next`() {}",
    "}",
  ]);
  assert.equal(
    first.body,
    '@Testfun(){vala="}${if(ok)"{"else"}${1}"}{"valb="""{"n":"${items.map{"}"}}"}\\""""' +
      'valc=$$"""}${literal}$${"}".length}"quoted""""vald=listOf(\'}\',\'\\\'\',\'\\u007B\',\'"\')vale="\\"}"+`odd}name`' +
      'valf="${names["}"]?:"https://example.com"}"}',
  );
  assert.equal(second.body, "@Testfun(){}");
  assert.equal(third.body, second.body);
});

test("Kotlin の本体: `= 式` のテストは、次の宣言か外側の閉じかっこの手前までを読む", () => {
  const tests = read("kotlin", [
    "class CartTest {",
    "    @Test fun call() = withCart { cart ->",
    "        cart.add(1)",
    "    }",
    "",
    "    @Test fun oneLine() = check(1)",
    "    @Test fun chained(): Unit =",
    "        listOf(1, 2)",
    "            .map { it + 1 }",
    "            // 途中のコメント",
    '            .forEach { println("}") }',
    "",
    "    /** 次の宣言の説明 */",
    "    private val limit = 3",
    "    @Test fun branches() = if (ok) {",
    "        check(1)",
    "    }",
    "    else check(2)",
    '    @Test fun text() = check("a (b") + "c { d"',
    "    companion object { const val MAX = 1 }",
    "    @Test fun anonymous() =",
    "        object : Runner { override fun run() {} }.run()",
    "    @Test fun last() = check(4) }",
  ]);
  assert.deepEqual(
    tests.map(({ name, body }) => `${name} ${body}`),
    [
      "call @Testfun()=withCart{cart->cart.add(1)}",
      "oneLine @Testfun()=check(1)",
      'chained @Testfun():Unit=listOf(1,2).map{it+1}.forEach{println("}")}',
      "branches @Testfun()=if(ok){check(1)}elsecheck(2)",
      'text @Testfun()=check("a(b")+"c{d"',
      "anonymous @Testfun()=object:Runner{overridefunrun(){}}.run()",
      "last @Testfun()=check(4)",
    ],
  );
});

test("Kotlin: 改行が CRLF でも、同じテストと本体になる", () => {
  const lines = ["class A {", "    /**", "     * [NOTE-001] 説明。", "     */", "    @Test", "    fun a() = check(", "        1,", "    )", "    // [NOTE-002]", "    @Test fun b() {}", "}"];
  const pick = (tests) => tests.map(({ name, line, ids, comment, body }) => ({ name, line, ids, comment, body }));
  const lf = pick(read("kotlin", lines));
  assert.deepEqual(summary(lf), ["6 a NOTE-001", "10 b NOTE-002"]);
  assert.deepEqual(pick(read("kotlin", [lines.join("\r\n")])), lf);
});

test("Kotlin: 途中から読めないファイルでも、テストは数え、本体を読めない扱いにする", () => {
  const tests = read("kotlin", [
    "class CartTest {",
    "    @Test fun before() {}",
    "    @Test fun broken() {",
    '        val a = "閉じていない',
    "    }",
    "    // [NOTE-001]",
    "    @Config(sizes = [1]) @Test",
    "    fun after() {}",
    "}",
  ]);
  assert.deepEqual(
    tests.map(({ name, ids, body }) => [name, ids.join(), body]),
    [
      ["before", "", "@Testfun(){}"],
      ["broken", "", null],
      ["after", "NOTE-001", null],
    ],
  );
});

test("Kotlin: `= 式` の途中で読み取りが止まったテストは、本体を読めない扱いにする", () => {
  for (const broken of ['= "閉じていない', '= check(1) + "閉じていない', "= listOf(1])", '=\n        /* 閉じていない']) {
    const tests = read("kotlin", ["class CartTest {", "    @Test fun before() = check(1)", `    @Test fun broken() ${broken}`, "}"]);
    assert.deepEqual(
      tests.map(({ name, body }) => [name, body]),
      [
        ["before", "@Testfun()=check(1)"],
        ["broken", null],
      ],
      broken,
    );
  }
});

// ---- bash ----

test("bash: test_名前() { の形の関数と、直前のコメントの番号を読む", () => {
  const tests = read("bash", [
    "#!/bin/bash",
    "test_first() { check 1; }",
    "",
    "# 導入先が無いときは作る。",
    "# [NOTE-001][NOTE-002]",
    "test_creates_folder() {",
    "  check 2",
    "}",
    "",
    "# [NOTE-003]",
    "",
    "test_blank_line_breaks_the_comment () {",
    "  check 3",
    "}",
    "# [NOTE-004]",
    "function test_日本語の名前()",
    "{",
    "  check 4",
    "}",
    "# [NOTE-005]",
    "helper() { test_first; }",
    "latest_value() { check 5; }",
    "test_first",
    "# test_commented_out() { check 6; }",
  ]);
  assert.deepEqual(summary(tests), [
    "2 test_first",
    "6 test_creates_folder NOTE-001 NOTE-002",
    "12 test_blank_line_breaks_the_comment",
    "16 test_日本語の名前 NOTE-004",
  ]);
});

test("bash の本体: 引用符・展開・ヒアドキュメント・case・コメントの中のかっこは数えない。文字列の中の関数は数えない", () => {
  const tests = read("bash", [
    "test_parts() {",
    `  a='}' b="} \${x:-"}"} $(printf ')}' | wc -l)" c=$'\\'}'   # }`,
    "  ((n = (1 << 2) + ${#a}))",
    "  case \"$a\" in",
    "    x|y) echo } ;;",
    "    (*) echo { ;;",
    "  esac",
    "  echo ${a#\\}} {1,2} `echo }` \\}",
    "  cat <<-'EOF' > \"$file\"",
    "\ttest_in_heredoc() {",
    "\t}",
    "\tEOF",
    "  [ -d /x ] || \\",
    "    { echo no; }",
    "  text=$(cat <<EOF",
    "}",
    ")",
    "EOF",
    "  )",
    "}",
    "sample='",
    "test_in_string() {",
    "}'",
    "test_next() {",
    "  :",
    "}",
  ]);
  assert.deepEqual(summary(tests), ["1 test_parts", "24 test_next"]);
  assert.match(tests[0].body, /^\(\)\{a='\}'.*text=\$\(cat<<EOF\}\)EOF\)\}$/);
  assert.doesNotMatch(tests[0].body, /#\}$|#\}\(\(/);
  assert.equal(tests[1].body, "(){:}");
});

test("bash: 途中から読めないファイルでも、テストは数え、本体を読めない扱いにする", () => {
  const tests = read("bash", ["test_a() {", "  :", "}", "test_b() {", '  echo "閉じていない', "}", "test_c() {", "  :", "}"]);
  assert.deepEqual(
    tests.map(({ name, body }) => [name, body]),
    [
      ["test_a", "(){:}"],
      ["test_b", null],
      ["test_c", null],
    ],
  );
});

test("bash: function を付けた形は () を省いても読み、function の無い形は () を求める", () => {
  const tests = read("bash", [
    "# [NOTE-001]",
    "function test_braces_only {",
    "  check 1",
    "}",
    "# [NOTE-002]",
    "function test_波かっこは次の行",
    "{",
    "  check 2",
    "}",
    "test_without_keyword {",
    "  check 3",
    "}",
  ]);
  assert.deepEqual(summary(tests), ["2 test_braces_only NOTE-001", "6 test_波かっこは次の行 NOTE-002"]);
  assert.deepEqual(
    tests.map(({ body }) => body),
    ["function{check1}", "function{check2}"],
  );
});

test("bash: 改行が CRLF でも、行の継続とヒアドキュメントを含めて同じテストと本体になる", () => {
  const lines = [
    "# [NOTE-001]",
    "test_continued() {",
    "  echo \\",
    "    { hi",
    "  [ -d /x ] || \\",
    "    { echo no; }",
    "  echo a\\",
    "{ b",
    '  cat <<-EOF > "$file" \\',
    "    | wc -l",
    "}",
    "\tEOF",
    "}",
    "# [NOTE-002]",
    "function test_next {",
    "  :",
    "}",
  ];
  const pick = (tests) => tests.map(({ name, line, ids, comment, body }) => ({ name, line, ids, comment, body }));
  const lf = pick(read("bash", lines));
  assert.deepEqual(summary(lf), ["2 test_continued NOTE-001", "15 test_next NOTE-002"]);
  assert.ok(lf.every(({ body }) => body !== null));
  assert.deepEqual(pick(read("bash", [lines.join("\r\n")])), lf);
});

// ---- 設定から渡す読み取り ----

test("設定から渡した関数で、リポジトリだけの形のテストを読む。番号は、省くと名前から読む", () => {
  const cases = (text) =>
    text.split("\n").flatMap((line, index) => {
      const [, id, name, body] = /^case (\S+) "([^"]*)"(.*)$/.exec(line) ?? [];
      if (!name) return [];
      return [{ name, line: index + 1, ...(id !== "-" && { ids: [id] }), ...(body && { body }) }];
    });
  const tests = read(cases, ['case NOTE-001 "合計" 1 + 1 = 2', 'case - "[NOTE-002] 件数"', "ほかの行"]);
  assert.deepEqual(summary(tests), ["1 合計 NOTE-001", "2 [NOTE-002] 件数 NOTE-002"]);
  assert.deepEqual(
    tests.map(({ body }) => body),
    ["1+1=2", null],
  );
});

test("設定から渡した関数が、名前と行の番号の無いものを返したときは、ファイルの名前を添えて失敗にする", () => {
  for (const result of [undefined, [{ name: "行が無い" }], [{ line: 1 }]]) {
    assert.throws(() => read(() => result, [""], "cases/a.txt"), /cases\/a\.txt: 設定の読み取りの関数は/);
  }
  assert.equal(readerOf("cobol"), null);
});
