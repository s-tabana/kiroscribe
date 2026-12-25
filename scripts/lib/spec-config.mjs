// 仕様の検査（check-spec-coverage.mjs・spec-diff.mjs・spec-report.mjs・device-checks.mjs）の、このリポジトリの設定。
// 決められることと、ほかのリポジトリでの使い方は、docs/development.md の「検査の設定」と「ほかのリポジトリでの利用」にある。

export const SPEC_CONFIG = {
  specDir: "docs/spec",
  pendingFile: "docs/spec/pending.txt",
  retiredFile: "docs/spec/retired.txt",
  longItemsFile: "docs/spec/long-items.txt",
  untestedFile: "docs/spec/untested.txt",
  checklistFile: "docs/release-checklist.md",

  /** テストの層（testRoots の area に書く名前）→ 対応の一覧（spec-report.mjs）に出す名前 */
  areas: { other: "内部", tauri: "本体の命令", e2e: "画面操作" },

  /**
   * 求めるテストの区分。キーは、未対応の一覧（pendingFile）に書く名前。
   * - kinds: この区分のテストを求める、確かめ方の種類。項目にどれかがあれば、areas のどれかの層のテストを 1 つ以上求める
   * - within: kinds の代わりに書く、もとの区分。もとの区分のテストはあるが areas の層のテストが無い項目を、未対応の一覧に載せるときに使う
   * - label・place: メッセージに出す、テストの名前と置き場所（place は省ける）
   * - declared: true なら、この区分のテストが、自動テストの種類の無い項目を参照しているときに失敗にする
   * - everyRun: false なら、CI が毎回は動かさないテストの区分。件数の要約で、この区分の種類だけの項目を分けて出す
   */
  testGroups: {
    test: { kinds: ["単体", "結合"], areas: ["other", "tauri"], label: "テスト", declared: true },
    tauri: { within: "test", areas: ["tauri"], label: "本体のコマンドの層のテスト", place: "src-tauri/" },
    e2e: { kinds: ["E2E"], areas: ["e2e"], label: "E2E のテスト", place: "e2e/" },
  },
  /** checklistFile に手順を書いて、実機で確かめる種類 */
  checklistKind: "手動",
  /**
   * 実機で試した記録と、試していない手順の一覧（device-checks.mjs）。正規表現は、1 つめのかっこ（キャプチャ）の中を読む。
   * - recordFile: 試した結果の記録
   * - heading: checklistFile の見出しの文（# を除く）のうち、手順の名前にする部分。先頭の番号と末尾の時間は、名前に入れない
   * - specs: 手順に対応する仕様の番号を書く行。「対応する仕様は」は、v0.5.19 までのタグの文書にある形
   * - versionTag: 版のタグの名前のうち、版の番号の部分
   * - versionFile・version: 今の版の番号を書いたファイルと、その中の番号の部分
   */
  deviceCheck: {
    recordFile: "docs/device-checks.csv",
    heading: /^(?:[A-Z]-\d+\. )?(.+?)(?:（[^（）]*\d ?分[^（）]*）)?$/,
    specs: /^対応(?:: |する仕様は )(.+)$/,
    versionTag: /^v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?)$/,
    versionFile: "package.json",
    version: /^ {2}"version": "([^"]+)"/m,
  },
  /** 何も求めない種類。ほかの種類と一緒には書けない */
  unverifiedKind: "未検証",

  /** 対応の一覧の先頭に出す、確かめ方の種類とテストの層の説明 */
  reportNote:
    "「確かめ方」の単体・結合は内部の自動テスト、E2E は実際の画面を操作する自動テスト、手動は実機での確認です。" +
    "テストの先頭の語は置き場所で、内部（部品や部品の組み合わせ）・本体の命令（画面からの命令を受ける層）・画面操作（E2E）です。",

  /** 専用のワークフローで実行するテストのファイル・そのワークフロー・そのテストに付ける属性 */
  liveApi: {
    testFile: "crates/core/tests/live_api.rs",
    workflow: ".github/workflows/live-api.yml",
    ignoreAttribute: '#[ignore = "live-api.yml で流す"]',
    testTarget: "live_api",
  },

  /**
   * テストの置き場所。area は層。
   * readers は [ファイルのパスの形, 読み取り方, 層] で、先に合ったものだけを使う。層は省けて、省くと area の層になる。
   * 読み取り方は、"rust"・"script"・"kotlin"・"bash" か、読み取りの関数（形は test-readers.mjs の readerOf）。
   */
  testRoots: [
    { dir: "crates", area: "other", readers: [[/\.rs$/, "rust"]] },
    { dir: "src-tauri", area: "tauri", readers: [[/\.rs$/, "rust"]] },
    { dir: "src", area: "other", readers: [[/\.test\.tsx?$/, "script"]] },
    { dir: "scripts", area: "other", readers: [[/\.test\.mjs$/, "script"]] },
    {
      dir: "e2e",
      area: "e2e",
      readers: [
        [/\.rs$/, "rust"],
        [/\.[cm]?[jt]sx?$/, "script"],
      ],
    },
  ],

  /** 中の番号が検査に渡す見本のため、テストとして読まないファイル */
  sampleTestFiles: [
    "scripts/check-spec-coverage.test.mjs",
    "scripts/device-checks.test.mjs",
    "scripts/spec-diff.test.mjs",
    "scripts/spec-settings.test.mjs",
    "scripts/test-readers.test.mjs",
  ],

  /** 製品のコードの置き場所 */
  productDirs: ["src", "src-tauri", "crates", "browser-extension"],

  /** 製品のコードの置き場所の中で、テストだけのファイル */
  testOnlyPaths: [
    /\.test\.[cm]?[jt]sx?$/,
    /(^|\/)tests?\//,
    /(^|\/)ipc_tests(\/|\.rs$)/,
    /(^|\/|_)tests\.rs$/,
  ],

  /** PR の本文の節を確かめない、取り込み先のブランチと作成者 */
  uncheckedBaseBranches: ["main"],
  uncheckedAuthors: ["dependabot[bot]"],
};
