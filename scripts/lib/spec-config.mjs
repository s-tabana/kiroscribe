// 仕様の検査（check-spec-coverage.mjs・spec-diff.mjs・spec-report.mjs）の、リポジトリごとの設定。
// ほかのリポジトリで使うときは、このファイルを書き換える。

export const SPEC_CONFIG = {
  specDir: "docs/spec",
  pendingFile: "docs/spec/pending.txt",
  retiredFile: "docs/spec/retired.txt",
  longItemsFile: "docs/spec/long-items.txt",
  untestedFile: "docs/spec/untested.txt",
  checklistFile: "docs/release-checklist.md",

  /** 専用のワークフローで実行するテストのファイル・そのワークフロー・そのテストに付ける属性 */
  liveApi: {
    testFile: "crates/core/tests/live_api.rs",
    workflow: ".github/workflows/live-api.yml",
    ignoreAttribute: '#[ignore = "live-api.yml で流す"]',
    testTarget: "live_api",
  },

  /**
   * テストの置き場所。area は層（"e2e"・"tauri"・"other"）。
   * readers は [ファイルのパスの形, 読み取り方（"rust"・"script"）] で、先に合ったものを使う。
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
  sampleTestFiles: ["scripts/check-spec-coverage.test.mjs", "scripts/spec-diff.test.mjs"],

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
