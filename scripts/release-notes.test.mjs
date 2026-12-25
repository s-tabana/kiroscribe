import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join, posix } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { createTestKey, signForTest } from "./lib/minisign-fixture.mjs";
import { buildLatestJson } from "./make-latest-json.mjs";
import { checkPullRequest, extractReleaseNotes, releaseNotesForCommit, writeReleaseNotes } from "./release-notes.mjs";

const SCRIPT = fileURLToPath(new URL("./release-notes.mjs", import.meta.url));
const repo = "s-tabana/kiroscribe";
const sha = "a".repeat(40);
const env = { GITHUB_REPOSITORY: repo, GITHUB_SHA: sha };
const pr = {
  number: 123,
  base: { ref: "main", repo: { full_name: repo } },
  merged_at: "2026-12-01T00:00:00Z",
  merge_commit_sha: sha,
  body: "## リリースノート\n- 更新しました。",
};
const api = (...pages) => () => JSON.stringify(pages);

for (const before of ["1. 手順", "- 項目", "> 引用", "[^1]: 注"]) {
  test(`[REL-017] 節の前で「${before}」に続く字下げしたコメントをタグと区別する`, () => {
    const indent = before === "- 項目" ? " " : "  ";
    const intro = "## 概要\n" + before + "\n" + indent + "<!-- 注 -->\n続き\n\n";
    assert.equal(extractReleaseNotes(intro + pr.body), "- 更新しました。");
  });
}

for (const [name, input, expected = input] of [
  ["空行を挟む連番", "1. 項目1\n\n2. 項目2"],
  ["番号付きリストの入れ子", "3. 親\n   1. 子\n\n4. 次"],
  ["字下げしたコードの空行", "    code1\n\n    code2"],
  ["リンクを含む項目の行末の空白", "- [#12](https://example.com/12) の修正 "],
  ["画像の代替テキスト", '<img src="a.png" alt="<!-- 例 -->">'],
  ["リンク先の属性値", '<a href="https://example.com/<!--x-->">リンク</a>'],
  ["行内の属性値", '文 <a href="https://example.com" title="<!-- x -->">リンク</a> 続き'],
  ["コードの言語名", '<pre lang="<!-- x -->js">code</pre>'],
  ["一重引用符の属性値", "<pre title='><!-- x -->'>文</pre>"],
  ["複数行の属性値", '<pre title="例\n<!-- 注 -->">本文</pre>'],
  ["最初の見出しで終了", "- 変更\n## 確認結果\n内部\n# 完了条件\n内部", "- 変更"],
  ["入れ子の後の段落と区切り線", "- 改善\n  - 詳細\n\n  続きの説明です。\n---\n- 変更"],
  ["入れ子の後の項目内の見出し", "- 改善\n  - 詳細\n\n  ## 小見出し\n- 変更"],
  ["番号を含む下線形式の見出し", "- 変更\n\n手順は次のとおりです。\n2. を押します。\n---\n非公開", "- 変更"],
  ["字下げしたコード直後に始まる番号付きリスト", "    例\n2. 項目\n   ## 詳細\n   説明"],
  ["字下げしたコード直後の番号付きリストと区切り線", "    例\n2. 項目\n続き\n---\n- 変更"],
  ["複数行のコードスパン", "例 `abc\n本文 <!-- メモ --> 続き\ndef`"],
  ["バックスラッシュ 2 個の後のコードスパン", "\\\\`<!-- 例 -->`"],
  ["空白とタブで字下げしたコード", " \t<!-- 例 -->"],
  ["項目の先頭のコード", "-     <!-- 例 -->"],
  ["項目内のコードに続く文書直下の見出し", "- 改善\n続き\n  ```\n  a\n## 確認\n  ```\n非公開", "- 改善\n続き\n  ```\n  a"],
  ["項目内のコードの空行", "- 項目\n  ```\n  a\n\n  b\n  ```"],
  ["小見出しの直後の区切り線", "### 更新\n---\n- 改善"],
  ["大文字の HTML タグと空行", "<PRE>\n\n## 例\n</PRE>\n続き"],
  ["1 行の pre の直後の見出し", "<pre>a</pre>\n## 確認\n非公開", "<pre>a</pre>"],
  ["引用の中の見出し", "> ## 確認\n> 例\n\n- 続き"],
  ["項目内の引用の中のコード", "- > ```\n  > ## 確認\n  > ```"],
]) {
  test(`[REL-017] 公開範囲（${name}）`, () => {
    assert.equal(extractReleaseNotes("## リリースノート\n\n" + input), expected);
  });
}

function assertComment(body, line) {
  assert.throws(() => extractReleaseNotes(body), {
    message: `${line} 行目: HTML コメントを消すか、「## リリースノート」の節の外に書いてください`,
  });
}

for (const [name, input, line] of [
  ["コメント直後の文と区切り線", "<!-- #12 --> 設定が変わります。\n---\n- 変更", 3],
  ["コメント直後の文の前後", "- 項目\n<!-- 注 --> 説明\n次の段落", 4],
  ["短いコメントの後の文", "<!--> 本文が消える\n- 次の項目", 3],
  ["項目中の短いコメント", "- 項目\n  <!---> 項目の続き\n- 次", 4],
  ["末尾の短いコメント", "<!--> 本文", 3],
  ["行内 HTML とコメント", '- <a title="`">a</a> <!-- x --> <a title="`">b</a>', 3],
  ["分類のコメント", "- 項目1\n\n<!-- 分類 -->\n\n- 項目2", 5],
  ["番号が続く項目", "1. 項目1\n\n<!-- 分類 -->\n\n2. 項目2", 5],
  ["入れ子を含む連番", "3. 親\n   1. 子\n\n<!-- 注 -->\n\n4. 次", 6],
  ["字下げしたコードの間", "    code1\n\n<!-- メモ -->\n\n    code2", 5],
  ["項目間の見出しを含むコメント", "- 変更\n<!--\n## メモ\n-->\n- 変更2", 4],
  ["項目間の短いコメント", "- 改善\n\n<!-->\n\n- 修正", 5],
  ["項目の末尾と項目間のコメント", "- 項目1 <!-- 注 -->\n<!-- メモ -->\n- 項目2", 3],
  ["項目内のコメント行", "- 項目1\n  <!-- メモ -->\n- 項目2", 4],
  ["項目末尾の複数行のコメント", "- 項目1<!--\nメモ\n-->\n- 項目2", 3],
  ["項目の説明の前", "- 項目1\n- <!-- メモ --> 説明\n- 項目3", 4],
  ["引用内の HTML ブロック", "> <pre><!-- x --></pre>\n> 続き", 3],
  ["引用内で終わるコメント", "> <!-- unclosed\n\n行1<br>行2", 3],
  ["項目内で終わるコメント", "- <!-- unclosed\n\n<kbd>Ctrl</kbd>", 3],
  ["属性値とコメント", "<pre title='><!-- x -->'><!-- y -->文</pre>", 3],
  ["リンクの後のコメント", "- [#12](https://example.com/12) の修正 <!-- メモ -->", 3],
  ["自動リンクのパス", "https://example.com<!-- x -->/evil", 3],
  ["自動リンク同士の結合", "https://example.com/<!-- 注 -->https://example.org", 3],
  ["自動リンクのドメイン", "https://example.com<!-- x -->.evil.example", 3],
  ["www", "www.example.com<!-- x -->/evil", 3],
  ["メール", "user@example.com<!-- x -->.evil.example", 3],
  ["画像の代替テキスト", "![図<!-- x -->](https://example.com/a.png)", 3],
  ["表の自動リンク", "| URL | 内容 |\n| --- | --- |\n| https://example.com<!-- x -->/evil | 例 |", 5],
  ["複数のコメント", "文<!-- 注 -->字\n\nhttps://example.com<!-- 注 -->/path\n\n文<!-- 注 -->字", 3],
  ["段落の分割", "文の前<!--\nメモ\n-->文の後", 3],
  ["同じ行の閉じ記号", "### 見出し ###<!-- x -->", 3],
  ["表の区切り", "| a | b |\n| ---<!-- x --> | --- |", 4],
  ["見出し", "<!-- メモ --> ## 完了条件", 3],
  ["リンク", "- <!-- x --> [#12](https://example.com/12) の修正", 3],
  ["引用", '<img src="a.png">\n<!-- 例 -->\n> 引用\n## 引用の見出し', 4],
  ["コードスパン", "<!-- 注 --> `コード`", 3],
  ["強調", "<!-- 注 --> **説明**", 3],
  ["閉じていないタグの次の行", "<pre>\n<a\n<!-- 注 -->\n</pre>", 5],
  ["属性値の次の行", '<pre title="<!-- 例 -->">\n<!-- 注 --></pre>', 4],
  ["画像の間", '<img src="a.png">\n\n<!-- 注 -->\n\n<img src="b.png">', 5],
  ["複数行の項目", "- 変更 <!-- 注 -->\n  詳細", 3],
  ["引用の途中", "> <!-- 注 --> 説明\n> 続き", 3],
  ["改行を含むコメント", "<pre>a<!--\n-->b</pre>", 3],
  ["同じ行の複数のコメント", "1. a\n\n<!-- 注 --><!-- 補足 -->\n\n5. b", 5],
  ["字下げしたコメント", "1. 手順\n  <!-- 注 -->\n2. 次", 4],
  ["表の列数とコメント", "文<!-- 注 -->\n\n前文\n| --- | --- |\n| :--- | ---: |", 3],
]) {
  test(`[REL-018] 節内の最初のコメントの行を示す（${name}）`, () => {
    assertComment("## リリースノート\n\n" + input, line);
  });
}

test("[REL-018] 空のコメントの後に文があっても閉じたコメントとして扱う", () => {
  const body = "本文\n<!----> 後続";
  assertComment("## リリースノート\n" + body, 3);
  assert.throws(() => extractReleaseNotes(body), /1 行目.*節がありません/);
});

test("[REL-018] 同じ HTML ブロックの最初のコメントの行を示す", () => {
  assertComment("## リリースノート\n<pre>\n<!-- x -->\n<!-- y -->\n</pre>", 3);
});

test("[REL-018] リンクと画像の参照に含まれるコメントを拒否する", () => {
  const definitions = "\n\n[foo<!-- x -->]: https://right.example/a.png\n[foo]: https://wrong.example/b.png";
  for (const ref of ["[foo<!-- x -->]", "[foo<!-- x -->][]", "![foo<!-- x -->]"]) {
    assertComment("## リリースノート\n" + ref + definitions, 2);
  }
});

test("[REL-018] 番号付きリストでも最初のコメントの行を示す", () => {
  const body = "## リリースノート\n1. a <!-- 注 -->\n\n<!-- 分類 -->\n\n5. b";
  assertComment(body, 2);
});

test("[REL-022] タグの後の空行を挟んで同じ項目や脚注が続く場合はタグの前に空行を求める", () => {
  for (const [before, tag, after] of [
    ["- 項目", '<img src="a.png">', "  ## 確認\n非公開"],
    ["- 親\n  - 子", "<br>", "  確認\n  ---\n非公開"],
    ["- 項目", "<br>", "  補足\n\n  ## 確認\n非公開"],
    ["- 項目", "</pre>", "   ~~~\n## 確認\n非公開"],
    ["[^1]: 注", '<img src="a.png">', "    補足\n- 次"],
  ]) {
    const body = ["## リリースノート", before, tag, "", after].join("\n");
    assert.throws(() => extractReleaseNotes(body),
      new RegExp((before.split("\n").length + 2) + " 行目.*HTML のタグの前に空行を入れてください"));
  }
  assertComment('## リリースノート\n[^1]: 注\n<img src="a.png">\n\n    <!-- 例 -->\n- 次', 5);
  const title = "## リリースノート\n";
  const tag = '- 項目\n<img src="a.png">\n\n';
  for (const indent of ["    ", "\t"]) {
    const code = indent + "<!-- 例 -->\n- 次";
    assertComment(title + tag + code, 5);
    assert.throws(() => extractReleaseNotes(title + tag + indent + "例\n- 次"),
      /3 行目.*HTML のタグの前に空行を入れてください/);
    const separated = tag.replace("\n<img", "\n\n<img") + code;
    assert.equal(extractReleaseNotes(title + separated), separated);
  }
  for (const text of ["    補足", "  <br>", "      <!-- コード -->"]) {
    assert.throws(() => extractReleaseNotes(title + tag + text), /3 行目.*HTML のタグの前に空行を入れてください/);
    const separated = tag.replace("\n<img", "\n\n<img") + text;
    assert.equal(extractReleaseNotes(title + separated), separated);
  }
  for (const text of ["- 次", "普通の文", " 直接の段落"]) {
    assert.equal(extractReleaseNotes(title + tag + text), tag + text);
  }
});

test("[REL-017] 説明の次の行から始まる表は後続の見出しまで残す", () => {
  const table = "次のとおりです。\n| 版 | 内容 |\n| --- | --- |\n| 1 | 例 |";
  for (const suffix of ["", "\n---\n- 続き"]) {
    const notes = table + suffix;
    assert.equal(extractReleaseNotes("## リリースノート\n" + notes + "\n## 確認\n内部"), notes);
  }
});

test("[REL-023] 列数の合わない表の直後に表が続く場合は区切り行を示す", () => {
  const invalid = "| a `|` b | c |\n| --- | --- |\n| `x | y` | z |";
  const table = "| 版 | 内容 |\n| --- | :-: |\n| 1 | 例 |";
  for (const suffix of ["確認\n---\n内部", "---\n\n# 付録\n内部"]) {
    const body = ["## リリースノート", "", invalid, table, suffix].join("\n");
    assert.throws(() => extractReleaseNotes(body),
      /4 行目.*表の前に空行を入れ、見出しの行と区切りの行の列の数を合わせてください/);
  }
  const aligned = invalid.replace("| --- | --- |", "| :--- | ---: |");
  assert.throws(() => extractReleaseNotes(pr.body + "\n\n" + aligned + "\n" + table), /5 行目.*表の前/);
  const pair = invalid + "\n" + table;
  const intro = "## 概要\n\n" + pair + "\n\n";
  assert.equal(extractReleaseNotes(intro + pr.body), "- 更新しました。");
  const body = "## リリースノート\n" + pair + "\n## 確認\n" + pair;
  assert.throws(() => extractReleaseNotes(body), /3 行目.*表の前/);
  assert.throws(() => extractReleaseNotes(intro + body), /12 行目.*表の前/);
  const ambiguous = pr.body + "\n\n前文\n| --- | --- |\n| :--- | ---: |\n内部\n---\n後続";
  assert.throws(() => extractReleaseNotes(ambiguous), /5 行目.*表の前/);
  const plain = ":--:\n" + table;
  assert.equal(extractReleaseNotes("## リリースノート\n" + plain), plain);
  const notes = invalid + "\n\n" + table;
  assert.equal(extractReleaseNotes("## リリースノート\n" + notes), notes);
  assert.equal(extractReleaseNotes(pr.body + "\n## 確認\n" + invalid + "\n" + table), "- 更新しました。");
});

test("[REL-025] main 向けでは桁数が増える変更も版を下げる変更も検査する", () => {
  for (const [base, version] of [["0.5.9", "0.5.10"], ["0.5.9", "0.5.8"]]) {
    assert.throws(() => checkPullRequest({ ...pr, body: null }, base, version), /節がありません/);
  }
});

test("[REL-017] 次の第 2 レベルの見出しまでを読み、コードブロック内の見出しは無視する", () => {
  for (const fence of ["````", "~~~~"]) {
    const example = [fence + "md", fence.slice(1), "## リリースノート", fence + "説明", "## 例", fence];
    const notes = ["### 更新", "##見出しではない", ...example, "- 本文"];
    const body = [...example, "## リリースノート", "", ...notes, "", "## 検査", "非公開"].join("\n");
    assert.equal(extractReleaseNotes(body), notes.join("\n"));
  }
});

test("[REL-004][REL-020] 取り込み先、マージ日時、コミットが一致する PR を全ページから選ぶ", () => {
  const others = [
    { ...pr, base: { ...pr.base, ref: "next" } },
    { ...pr, base: { ...pr.base, repo: { full_name: "other/repo" } } },
    { ...pr, merged_at: null },
    { ...pr, merge_commit_sha: "b".repeat(40) },
  ];
  assert.equal(releaseNotesForCommit(env, api(others, [pr])), "- 更新しました。");
  assert.throws(() => releaseNotesForCommit(env, api(others)), /0 件/);
  assert.throws(() => releaseNotesForCommit(env, api([pr], [pr])), /2 件.*#123, #123/);
  assert.throws(() => releaseNotesForCommit(env, api([{ ...pr, body: {} }])), TypeError);
  assert.throws(() => releaseNotesForCommit(env, () => { throw new Error("HTTP 403"); }), /HTTP 403/);
});

test("[REL-021][REL-025] 見出しの欠落と空の節は配布前と main 向けの版変更時に拒否する", () => {
  for (const body of [null, "## 利用者向けの変更\n- 更新", "## リリースノート案\n本文",
    "```\n## リリースノート\n本文\n```", "## リリースノート", "## リリースノート\r\n \t\r\n## 検査\r\n結果"]) {
    const invalid = { ...pr, body };
    assert.throws(() => releaseNotesForCommit(env, api([invalid])), /リリースノート/);
    assert.throws(() => checkPullRequest(invalid, "0.2.0", "0.3.0"), /リリースノート/);
    assert.doesNotThrow(() => checkPullRequest(invalid, "0.2.0", "0.2.0"));
    assert.doesNotThrow(() => checkPullRequest({ ...invalid, base: { ref: "next" } }, "0.2.0", "0.3.0"));
  }
});

test("[REL-004][REL-019][REL-005] タグと手動の両方で、シェルの記号を含む本文をそのまま公開用と latest.json に使う", (t) => {
  const dir = tempDir(t);
  const notes = "- $(echo test) `echo test` '引用' \"引用\"\n\n- 2 行目";
  const body = ("## リリースノート\n" + notes + "\n").replaceAll("\n", "\r\n");
  checkPullRequest({ ...pr, body }, "0.2.0", "0.3.0");
  const signature = signForTest(createTestKey(), Buffer.from("installer"), { file: "app.exe", version: "0.3.0" });
  for (const event of ["push", "workflow_dispatch"]) {
    const output = join(dir, event, "notes.md");
    assert.throws(() => writeReleaseNotes(output, env, api([{ ...pr, body: null }])), /節がありません/);
    assert.equal(existsSync(output), false);
    writeReleaseNotes(output, { ...env, GITHUB_EVENT_NAME: event }, (command, args, options) => {
      assert.equal(command, "gh");
      assert.deepEqual(args, ["api", `repos/${repo}/commits/${sha}/pulls`, "--paginate", "--slurp"]);
      assert.ok(!options.shell);
      return JSON.stringify([[{ ...pr, body }]]);
    });
    const result = readFileSync(output, "utf8");
    assert.equal(result, notes);
    const mldsa65 = { statement: "c3RhdGVtZW50", signatures: ["c2lnbmF0dXJl"] };
    const latest = buildLatestJson({ version: "0.3.0", installer: "app.exe", signature, mldsa65, notes: result, repo });
    assert.equal(latest.notes, result);
  }
});

// このリポジトリの YAML の字下げに合わせ、指定したキーの子だけを読む。
function workflow(name) {
  return readFileSync(new URL(`../.github/workflows/${name}.yml`, import.meta.url), "utf8")
    .replaceAll("\r\n", "\n").replace(/^ *#.*$| +#.*$/gm, "").replace(/^ *\n/gm, "");
}

const tokenReference = /GH_TOKEN|GITHUB_TOKEN|github\s*(?:\.\s*token|\[\s*["']token["']\s*\])|\bsecrets\b|\btoken\s*:/i;

function block(source, key) {
  const lines = source.split("\n");
  const start = lines.indexOf(key + ":");
  assert.notEqual(start, -1, key);
  const children = [];
  for (const line of lines.slice(start + 1)) {
    if (!line.startsWith("  ")) break;
    children.push(line.slice(2));
  }
  return children.join("\n");
}

function steps(job) {
  return block(job, "steps").split(/^- /m).slice(1)
    .map((step) => step.trimEnd().replace(/\n  /g, "\n"));
}

function value(source, key) {
  return source.split("\n").find((line) => line.startsWith(key + ": "))?.slice(key.length + 2);
}

function requiredStep(job, pattern) {
  const matches = steps(job).filter((step) => pattern.test(step));
  assert.equal(matches.length, 1, pattern.source);
  assert.equal(value(matches[0], "continue-on-error"), undefined);
  assert.equal(value(matches[0], "if"), undefined);
  return matches[0];
}

function commandsOf(step) {
  assert.equal(value(step, "shell"), "bash");
  assert.equal(value(step, "run"), "|");
  return block(step.replace("run: |", "run:"), "run").replace(/\\\n +/g, " ");
}

test("[REL-025] 開いている PR の編集でも main 向けなら版と本文を検査する", () => {
  const check = workflow("release-notes-check");
  assert.equal(block(check, "on"), "pull_request:\n  types: [opened, synchronize, reopened, edited]");
  assert.equal(block(check, "permissions"), "contents: read");
  const job = block(block(check, "jobs"), "check");
  assert.doesNotMatch(job, /^permissions:/m);
  assert.equal(value(job, "if"), "github.event.pull_request.state == 'open'");
  assert.equal(value(job, "runs-on"), "ubuntu-latest");
  assert.equal(value(job, "timeout-minutes"), "10");
  assert.equal(value(block(job, "concurrency"), "group"), "release-notes-check-${{ github.event.pull_request.number }}");
  assert.equal(value(block(job, "concurrency"), "cancel-in-progress"), "true");
  assert.doesNotMatch(check, /GITHUB_EVENT_PATH:|working-directory:/);
  assert.doesNotMatch(check, /continue-on-error:|secrets\.|npm install/);
  assert.equal(steps(job).length, 5);
  const [skip, checkout, setup, install, run] = steps(job);
  assert.equal(value(skip, "if"), "github.base_ref != 'main'");
  assert.match(value(skip, "run"), /^echo /);
  for (const step of [checkout, setup, install, run]) assert.equal(value(step, "if"), "github.base_ref == 'main'");
  assert.match(value(checkout, "uses"), /^actions\/checkout@[\da-f]{40}$/);
  assert.equal(value(block(checkout, "with"), "fetch-depth"), "2");
  assert.deepEqual(block(checkout, "with").split("\n").sort(), ["fetch-depth: 2", "persist-credentials: false"]);
  assert.doesNotMatch(check, tokenReference);
  assert.equal(block(setup, "with"), "node-version: 22");
  assert.match(value(setup, "uses"), /^actions\/setup-node@[\da-f]{40}$/);
  assert.equal(value(install, "run"), "npm ci --ignore-scripts");
  assert.doesNotMatch(install, /env:|token/i);
  assert.equal(check.match(/npm ci/g)?.length, 1);
  assert.equal(value(run, "run"), "node scripts/release-notes.mjs --check-pr");
  assert.doesNotMatch(check + workflow("ci") + workflow("release"), /github\.event\.pull_request\.body/);
});

test("[REL-004][REL-020] ビルド前に一度だけ抽出し、公開と再公開には確認したファイルを使う", () => {
  const release = workflow("release").replaceAll("${NOTES_FILE}", "$NOTES_FILE");
  assert.equal(block(release, "permissions"), "contents: read");
  const jobs = block(release, "jobs");
  const preflight = block(jobs, "preflight");
  assert.equal(value(preflight, "timeout-minutes"), "10");
  const installer = block(jobs, "installer-e2e");
  assert.doesNotMatch(installer, /^permissions:/m);
  assert.equal(steps(preflight).length, 7);
  const checkout = requiredStep(preflight, /^uses: actions\/checkout@[\da-f]{40}$/m);
  assert.equal(block(checkout, "with"), "persist-credentials: false");
  const build = block(jobs, "build");
  const publish = block(jobs, "release");
  for (const job of [preflight, installer, build, publish]) {
    assert.equal(value(job, "if"), undefined);
    assert.equal(value(job, "continue-on-error"), undefined);
  }
  assert.deepEqual(block(preflight, "permissions").split("\n").sort(), ["contents: read", "pull-requests: read"]);
  assert.equal(value(installer, "needs"), "preflight");
  assert.deepEqual(value(publish, "needs").slice(1, -1).split(/, */).sort(), ["build", "installer-e2e", "preflight"]);
  assert.equal(release.match(/release-notes\.mjs/g)?.length, 1);
  const extract = requiredStep(preflight, /release-notes\.mjs/);
  assert.doesNotMatch(release.replace(/^jobs:\n(?:  .*\n?)*/m, ""), tokenReference);
  const tokenLine = "GH_TOKEN: ${{ github.token }}";
  assert.doesNotMatch(preflight.replace(tokenLine, "").replace(tokenLine, ""), tokenReference);
  const setup = requiredStep(preflight, /^uses: actions\/setup-node@[\da-f]{40}$/m);
  assert.equal(block(setup, "with"), "node-version: 22");
  const tag = requiredStep(preflight, /^id: tag$/m);
  assert.equal(value(block(tag, "env"), "GH_TOKEN"), "${{ github.token }}");
  assert.deepEqual(steps(preflight).filter((step) => tokenReference.test(step)), [tag, extract]);
  const install = requiredStep(preflight, /npm ci/);
  assert.equal(value(install, "run"), "npm ci --ignore-scripts");
  assert.doesNotMatch(install, /env:|token/i);
  assert.ok(steps(preflight).indexOf(install) < steps(preflight).indexOf(extract));
  assert.equal(value(block(extract, "env"), "GH_TOKEN"), "${{ github.token }}");
  assert.equal(commandsOf(extract),
    'node scripts/release-notes.mjs --output "$NOTES_FILE"\ncat "$NOTES_FILE" >> "$GITHUB_STEP_SUMMARY"');
  const upload = requiredStep(preflight, /^uses: actions\/upload-artifact@[\da-f]{40}$/m);
  assert.ok(steps(preflight).indexOf(extract) < steps(preflight).indexOf(upload));
  const artifact = value(block(preflight, "outputs"), "notes");
  assert.ok(artifact);
  assert.equal(artifact, "release-notes-${{ github.run_attempt }}");
  assert.equal(value(block(upload, "with"), "name"), artifact);
  assert.equal(value(block(upload, "with"), "path"), "${{ env.NOTES_FILE }}");
  assert.equal(value(block(upload, "with"), "if-no-files-found"), "error");
  const download = requiredStep(publish, /name: \$\{\{ needs\.preflight\.outputs\.notes \}\}/);
  assert.match(value(download, "uses"), /^actions\/download-artifact@[\da-f]{40}$/);
  assert.equal(value(block(download, "with"), "path"), posix.dirname(value(block(release, "env"), "NOTES_FILE")));
  const latest = requiredStep(publish, /node scripts\/make-latest-json\.mjs/);
  const github = requiredStep(publish, /gh release create/);
  assert.ok(steps(publish).indexOf(download) < steps(publish).indexOf(latest));
  assert.match(commandsOf(latest), /^node scripts\/make-latest-json\.mjs .* --notes "\$NOTES_FILE" /m);
  const commands = commandsOf(github);
  assert.match(commands, /^ *gh release create .* --notes-file "\$NOTES_FILE" /m);
  assert.match(commands, /^ *gh release edit .* --notes-file "\$NOTES_FILE" /m);
  assert.equal(publish.match(/--notes-file "\$NOTES_FILE"/g)?.length, 2);

  // 定義、抽出、表示、保存、更新通知、新規公開、再公開以外での参照や再定義を検出する。
  assert.equal(value(block(release, "env"), "NOTES_FILE"), "release-assets/release-notes.md");
  assert.equal(release.match(/\bNOTES_FILE\b/g)?.length, 7);
  assert.equal(release.match(/release-assets\/release-notes\.md/g)?.length, 1);
});

test("[REL-015] 署名の鍵を読むジョブは依存関係の取得もビルドもせず、ビルドするジョブは鍵を読まない", () => {
  const release = workflow("release");
  const jobs = block(release, "jobs");
  const build = block(jobs, "build");
  const publish = block(jobs, "release");

  assert.equal(value(build, "runs-on"), "windows-latest");
  assert.equal(block(build, "permissions"), "contents: read");
  assert.doesNotMatch(build, /\bsecrets\b|^environment:/m);
  assert.match(build, /npm run tauri build -- --config scripts\/tauri\.ci\.conf\.json$/m);
  assert.match(build, /node e2e\/check-release-binary\.mjs target\/release\/kiroscribe\.exe$/m);

  assert.equal(value(publish, "runs-on"), "ubuntu-26.04");
  assert.equal(value(publish, "environment"), "update-signing");
  assert.doesNotMatch(publish, /\b(npm|npx|cargo (build|test|install)|pip3?|apt(-get)?|rust-toolchain|rust-cache)\b/);
  assert.equal(release.match(/^\s*environment:/gm)?.length, 1);

  // 追加の署名の秘密鍵は、署名するステップと、鍵があることを確かめるステップだけが読む
  const reading = steps(publish).filter((step) => step.includes("secrets.UPDATE_MLDSA65_PRIVATE_KEY"));
  assert.equal(reading.length, 2);
  const sign = requiredStep(publish, /update_signature\.py sign/);
  assert.ok(reading.includes(sign));
  assert.match(commandsOf(sign), /^printf '%s' "\$UPDATE_MLDSA65_PRIVATE_KEY" \| python3 scripts\/update_signature\.py sign /m);

  // ビルドしたジョブのインストーラを、SHA-256 を照合してから使う
  const artifact = value(block(build, "outputs"), "installer");
  assert.equal(artifact, "installer-${{ github.run_attempt }}");
  const download = requiredStep(publish, /name: \$\{\{ needs\.build\.outputs\.installer \}\}/);
  const installer = requiredStep(publish, /^id: installer$/m);
  assert.equal(value(block(installer, "env"), "SHA256"), "${{ needs.build.outputs.sha256 }}");
  assert.match(commandsOf(installer), /\| sha256sum -c -$/m);
  const published = requiredStep(publish, /node scripts\/check-published-installer\.mjs/);
  const order = [download, installer, published, sign].map((step) => steps(publish).indexOf(step));
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
});

test("[REL-012][REL-029][REL-013] 公開の前後に両方の署名を確かめ、公開後に確かめられなければプレリリースに戻す", () => {
  const publish = block(block(workflow("release"), "jobs"), "release");
  const latest = requiredStep(publish, /node scripts\/make-latest-json\.mjs/);
  const github = requiredStep(publish, /gh release create/);
  const verify = requiredStep(publish, /node scripts\/verify-published-release\.mjs/);
  const order = [latest, github, verify].map((step) => steps(publish).indexOf(step));
  assert.deepEqual(order, [...order].sort((a, b) => a - b));

  // 公開の前の検査は、失敗がそのままステップの失敗になる形で呼ぶ
  const before = commandsOf(latest);
  assert.match(before,
    /^node scripts\/verify-update-signature\.mjs +--file "\$INSTALLER" --signature "\$INSTALLER\.sig" --config src-tauri\/tauri\.conf\.json$/m);
  assert.match(before,
    /^python3 scripts\/update_signature\.py check .* --manifest "\$LATEST_JSON"$/m);

  const after = commandsOf(verify);
  assert.match(after,
    /^ *python3 scripts\/update_signature\.py check .* --manifest release-assets\/published\/latest\.json \|\| ok=false$/m);
  assert.match(after,
    /^if \[ "\$ok" != true \]; then\n(?:  .*\n)*?  gh release edit "\$TAG" --prerelease\n  exit 1\nfi$/m);
});

test("ジョブの名前は、すべてのワークフローで重ならない", () => {
  const files = readdirSync(new URL("../.github/workflows/", import.meta.url))
    .filter((file) => file.endsWith(".yml"));
  const names = files.flatMap((file) => {
    const jobs = block(workflow(file.replace(/\.yml$/, "")), "jobs");
    return [...jobs.matchAll(/^([\w-]+):$/gm)]
      .map(([, id]) => value(block(jobs, id), "name") ?? id);
  });
  assert.ok(names.includes("Windows（テスト・インストーラ）"));
  assert.deepEqual(names.filter((name, index) => names.indexOf(name) !== index), []);
});

function copyScript(t) {
  const cwd = tempDir(t);
  const script = join(cwd, "release-notes.mjs");
  copyFileSync(SCRIPT, script);
  mkdirSync(join(cwd, "lib"));
  for (const file of ["cli.mjs", "notes.mjs"]) {
    copyFileSync(new URL("./lib/" + file, import.meta.url), join(cwd, "lib", file));
  }
  return { cwd, script };
}

test("依存関係の破損では元の例外を示す", (t) => {
  const { cwd, script } = copyScript(t);
  for (const name of ["micromark", "micromark-extension-gfm"]) {
    const dir = join(cwd, "node_modules", name);
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "package.json"), JSON.stringify({ type: "module", main: "index.js" }));
    writeFileSync(join(dir, "index.js"), name === "micromark" ? "export const broken = ;" : "");
  }
  const result = spawnSync(process.execPath, [script, "--preview"], { cwd, encoding: "utf8" });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /SyntaxError/);
  assert.doesNotMatch(result.stderr, /npm install/);
});

test("依存関係がない場合は全コマンドでインストール方法だけを示す", (t) => {
  const { cwd, script } = copyScript(t);
  for (const args of [["--preview"], ["--check-pr"], ["--output", "notes.md"]]) {
    const result = spawnSync(process.execPath, [script, ...args], {
      cwd, encoding: "utf8", env: { ...process.env, PATH: cwd, GITHUB_ACTIONS: "" },
    });
    assert.equal(result.status, 1);
    assert.equal(result.stderr.trimEnd(),
      "エラー: micromark を読み込めません。npm install（CI では npm ci --ignore-scripts）を実行してください");
    assert.equal(existsSync(join(cwd, "notes.md")), false);
  }
});

test("引数が足りなければ、使い方を添えて終了コード 1 にする", () => {
  const result = spawnSync(process.execPath, [SCRIPT], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "" },
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /--output/);
  assert.match(result.stderr, /使い方/);
});

test("GitHub Actions の中では、エラーを注釈（::error::）として出す", () => {
  const result = spawnSync(process.execPath, [SCRIPT], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "true" },
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /^::error::引数が足りません: --output%0A使い方: /);
});

test("[REL-017] 節が終わった後のタグの空行とコメントは検査しない", () => {
  const after = "\n## 確認\n- 項目\n<br>\n続き\n<!-- 注 -->";
  assert.equal(extractReleaseNotes(pr.body + after), "- 更新しました。");
});

test("[REL-018][REL-024] コメントだけの節は検査と配布の両方で同じ行を示す", () => {
  const invalid = { ...pr, body: "## リリースノート\n\n<!-- 注 -->" };
  const message = "3 行目: HTML コメントを消すか、「## リリースノート」の節の外に書いてください";
  assert.throws(() => checkPullRequest(invalid, "0.5.9", "0.5.10"), { message });
  assert.throws(() => releaseNotesForCommit(env, api([invalid])), {
    message: "PR #123 のリリースノートを確認してください。" + message,
  });
});

test("[REL-018][REL-021] 節の外のコメントは無視し、コードのコメントと見出しは残す", () => {
  const title = "## リリースノート";
  const example = "<!--\n" + title + "\nひな型\n-->";
  const code = "```html\n<!-- 例 -->\n## 例\n```";
  assert.equal(extractReleaseNotes([example, title, "本文", code].join("\n")), "本文\n" + code);
  assertComment([example, title, "本文<!-- 注 -->", code].join("\n"), 6);
  assertComment(pr.body + "\n<!--\n## 例\n-->\n続き", 3);
  assert.throws(() => extractReleaseNotes("<!-- 例 -->" + pr.body), /1 行目.*節がありません.*追加/);
  assertComment(pr.body + "\n<!-- 例", 3);
  assert.equal(extractReleaseNotes(pr.body + "\n## 確認\n非公開"), "- 更新しました。");
  assertComment(pr.body + "\n  <!--\n## 確認\n  -->\n非公開", 3);
  assert.throws(() => extractReleaseNotes(example), /節がありません/);
  assertComment(title + "\n<!-- 例 -->", 2);
  assert.throws(() => extractReleaseNotes(pr.body + "\n## 確認\n" + pr.body), /複数/);
});

test("[REL-017] 第 1・第 2 レベルの見出しと下線の見出しで区切る", () => {
  for (const next of ["#", "##", "# 確認", "   ## 確認", "確認\n---", "確認\n==="]) {
    assert.equal(extractReleaseNotes("   ## リリースノート\n本文\n\n" + next + "\n非公開"), "本文");
  }
  const list = "- 更新しました。\n\n   ## 小見出し\n   説明";
  assert.equal(extractReleaseNotes("## リリースノート\n" + list + "\n## 確認"), list);
  assert.equal(extractReleaseNotes("```a`b\n" + pr.body), "- 更新しました。");
  for (const code of ["- ```md\n  ## 例\n  ```", "- 項目\n  ```\n  <!-- 例 -->\n  ```", "> ```\n> <!-- 例 -->\n> ```"]) {
    assert.equal(extractReleaseNotes("## リリースノート\n" + code + "\n## 確認"), code);
  }
  assert.equal(extractReleaseNotes(pr.body + "\n  ```md\n  例\n- 更新\n## 確認"),
    "- 更新しました。\n  ```md\n  例\n- 更新");
});

test("[REL-018] 節名では HTML コメントだけを除き、見出しの末尾の記号は数えない", () => {
  assert.equal(extractReleaseNotes("## リリースノート\n### 更新\n詳細"), "### 更新\n詳細");
  assertComment("## リリースノート\n### 更新<!-- 注 -->\n詳細", 2);
  assert.equal(extractReleaseNotes("## リリースノート <!-- 注 --> ###\n本文"), "本文");
  assert.throws(() => extractReleaseNotes("## リリースノート `<!-- 例 -->`\n本文"), /節がありません/);
  assertComment(pr.body + "\n\n文<!-- 注\n補足 -->末尾", 4);
});

test("[REL-018] 同じ行のコードスパンではコメントの記号も公開する", () => {
  for (const code of ["`<!-- 例 -->`", "`<!--`", "``a`<!-- 例 -->``"]) {
    const notes = "- " + code + " を表示";
    const body = ["## 概要", code, "## リリースノート", notes, "## 検査", code];
    assert.equal(extractReleaseNotes(body.join("\n")), notes);
    body[3] += "<!-- 注 -->";
    assertComment(body.join("\n"), 4);
  }
});

test("[REL-018] HTML コメントにならない文字列はそのまま残す", () => {
  for (const line of ["文<!--", "\\<!-- 例 -->", "[例](https://example.com/<!--b-->)"]) {
    assert.equal(extractReleaseNotes(pr.body + "\n" + line), "- 更新しました。\n" + line);
  }
});

test("[REL-017] 下線形式の見出しにならない記号と後続の文を残す", () => {
  for (const block of [
    "- 項目\n続き", "> 引用\n続き", "| 版 | 内容 |\n| --- | --- |\n| 1 | a |",
    "版 | 内容\n--- | ---\n1 | a", "</details>", "<br>", "[a]: https://example.com", "***", "- - -", "---",
  ]) {
    for (const rule of ["---", "==="]) {
      const body = [pr.body, "", block, rule, "- 続き"].join("\n");
      assert.equal(extractReleaseNotes(body), ["- 更新しました。", "", block, rule, "- 続き"].join("\n"));
    }
  }
});

test("[REL-017] 項目や引用の直後の区切り線とその後の文を残す", () => {
  for (const line of ["- 項目", "> 引用"]) {
    const notes = [line, "---", "- 続き"].join("\n");
    assert.equal(extractReleaseNotes("## リリースノート\n" + notes), notes);
  }
});

test("[REL-017] 空の項目と段落直後の下線を区別する", () => {
  assert.equal(extractReleaseNotes(pr.body + "\n\n確認\n- \n非公開"), "- 更新しました。");
  for (const item of ["-", "*", "+", "1."]) {
    const notes = [item, "---", "- 続き"].join("\n");
    assert.equal(extractReleaseNotes("## リリースノート\n" + notes), notes);
  }
  assert.equal(extractReleaseNotes(pr.body + "\n続き\n  ## 例\n本文"), "- 更新しました。\n続き\n  ## 例\n本文");
});

test("[REL-022][REL-024] リストや引用と後続の文に挟まれた HTML タグには空行を案内する", () => {
  const title = "## リリースノート\n";
  for (const [before, tag, after, line] of [
    ["- 改善\n  - 詳細", '<img src="a.png">', "説明\n---\n- 修正", 4],
    ["> - 項目", "<br>", "## 確認\n非公開の文", 3],
    ["[^1]: 注", "<br>", "説明\n---\n- 修正", 3],
    ["> > 引用", "<br>", "説明\n---\n- 修正", 3],
    ["> - 項目", "<br>", "説明\n---\n- 修正", 3],
    ["- > 引用", "<br>", "説明\n---\n- 修正", 3],
    ["2. 二番", "<br>", "===\n---\n\n<https://e.com>", 3],
    ["改善しました。続きの文です。\n\n> 続き\n| 1 | `<!--` |", '<img src="a.png">', "[リンク](https://e.com/a_(b))\n---", 6],
    ["- 項目", "<pre>例</pre>", "## 確認\n非公開", 3],
  ]) {
    const notes = before + "\n" + tag;
    assert.throws(() => extractReleaseNotes(title + notes + "\n" + after),
      new RegExp(line + " 行目.*HTML のタグの後に空行を入れてください"));
    assert.equal(extractReleaseNotes(title + notes), notes);
    assert.equal(extractReleaseNotes(title + notes + "\n\n## 確認"), notes);
    assert.equal(extractReleaseNotes(title + notes + "\n \t\n- 続き"), notes + "\n \t\n- 続き");
  }
  assert.equal(extractReleaseNotes(title + "- 項目\n\n<pre>例</pre>\n## 確認"), "- 項目\n\n<pre>例</pre>");
  assert.equal(extractReleaseNotes(title + "- 項目\n## 確認"), "- 項目");
  assertComment(title + "- 項目\n<!-- 注 -->\n## 確認", 3);
});

test("[REL-017] HTML の中の見出しに似た行はそのまま残す", () => {
  for (const tag of ["details", "pre", "div", "table", "textarea"]) {
    const body = [pr.body, "", "<" + tag + ">", "## 例", "</" + tag + ">", "続き"];
    assert.equal(extractReleaseNotes(body.join("\n")), body.join("\n").slice("## リリースノート\n".length));
  }
});

test("[REL-019] 節の前後の空行だけを除き、先頭の字下げと行末の空白を残す", () => {
  for (const notes of ["  - 改善\n  - 修正", "    code 1\n    code 2", "    <!-- 例 -->", "文末  "]) {
    assert.equal(extractReleaseNotes("## リリースノート\n \t\n" + notes + "\n \n## 確認"), notes);
  }
});

test("[REL-021] 閉じ忘れたコードブロックと下線形式の節名は拒否する", () => {
  assert.throws(() => extractReleaseNotes(pr.body + "\n```\n## 確認\n非公開"), /3 行目.*閉じ/);
  assert.throws(() => extractReleaseNotes(pr.body + "\n\nリリースノート\n---"), /4 行目.*見出し/);
});

test("[REL-021][REL-024] 節の終わりより前に始まり、文書末尾まで続く閉じ忘れだけを拒否する", () => {
  assertComment(pr.body + "\n<!--\n", 3);
  assert.throws(() => extractReleaseNotes(pr.body + "\n~~~\n"), /3 行目.*閉じ/);
  for (const marker of ["~~~", "<!--"]) {
    assert.throws(() => extractReleaseNotes(marker + "\n" + pr.body), /1 行目.*閉じ/);
    assert.equal(extractReleaseNotes(pr.body + "\n## 確認\n" + marker), "- 更新しました。");
  }
  assert.equal(extractReleaseNotes(pr.body + "\n> ~~~\n> 例\n## 確認"), "- 更新しました。\n> ~~~\n> 例");
  assert.throws(() => extractReleaseNotes("リリースノート\n===\n本文"), /1 行目.*見出し/);
  assert.throws(() => extractReleaseNotes("# リリースノート\n本文"), /節がありません/);
  assert.throws(() => extractReleaseNotes(pr.body + "\n" + pr.body), /3 行目.*複数.*まとめ/);
  assert.throws(() => extractReleaseNotes("概要\n## リリースノート\n"), /2 行目.*本文.*記入/);
  assertComment("概要\n## リリースノート\n<!-- 例 -->", 3);
});

test("[REL-017][REL-019] 見出しの末尾の記号と改行形式、項目内のタブを区別する", () => {
  const notes = "1. 手順\n\n\t説明\n   ## 例";
  assert.equal(extractReleaseNotes("\uFEFF## リリースノート ##\r" + notes + "\r## 確認"), notes);
});

function tempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "kiroscribe-notes-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

// 版の異なる 2 つの親を持つマージ結果を作る。
function mergeFixture(t, version) {
  const cwd = tempDir(t);
  const git = (...args) => execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
  git("init", "-q");
  git("config", "user.name", "Test");
  git("config", "user.email", "test@example.com");
  function tree(value) {
    writeFileSync(join(cwd, "package.json"), JSON.stringify({ version: value }));
    git("add", "package.json");
    return git("write-tree");
  }
  const base = git("commit-tree", tree("0.2.0"), "-m", "main");
  const head = git("commit-tree", tree("0.3.0"), "-m", "PR");
  const merge = git("commit-tree", tree(version), "-p", base, "-p", head, "-m", "merge");
  git("update-ref", "HEAD", merge);
  return { cwd, base };
}

for (const [name, ref, version, body, error] of [
  ["記入済み", "main", "0.3.0", pr.body],
  ["節なし", "main", "0.3.0", "本文", /節がありません/],
  ["空欄", "main", "0.3.0", "## リリースノート", /本文がありません/],
  ["コメントだけ", "main", "0.3.0", "## リリースノート\n<!-- 後で -->", /2 行目: HTML コメントを消すか、「## リリースノート」の節の外に書いてください/],
  ["main が先へ進んだ", "main", "0.3.0", pr.body],
  ["next 向け", "next", "0.3.0", null],
  ["版の変更なし", "main", "0.2.0", null],
]) {
  test(`[REL-025] --check-pr で検査する（${name}）`, (t) => {
    const { cwd, base } = mergeFixture(t, version);
    const event = join(cwd, "event.json");
    const summary = join(cwd, "summary.md");
    const baseSha = name === "main が先へ進んだ" ? sha : base;
    writeFileSync(event, JSON.stringify({ pull_request: { body, base: { ref, sha: baseSha } } }));
    const result = spawnSync(process.execPath, [SCRIPT, "--check-pr"], {
      cwd, encoding: "utf8",
      env: { ...process.env, GITHUB_ACTIONS: "", GITHUB_EVENT_PATH: event, GITHUB_STEP_SUMMARY: summary },
    });
    assert.equal(result.status, error ? 1 : 0, result.stderr);
    if (error) assert.match(result.stderr, error);
    else assert.equal(result.stderr, "");
    if (body === pr.body) assert.equal(readFileSync(summary, "utf8").trim(), "- 更新しました。");
    else assert.equal(existsSync(summary), false);
  });
}

test("[REL-017] --preview は標準入力から公開する文だけを表示する", () => {
  const result = spawnSync(process.execPath, [SCRIPT, "--preview"], {
    input: pr.body + "\n## 確認\n非公開", encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, "- 更新しました。\n");
});

function outputCommand(t, body) {
  const cwd = tempDir(t);
  // gh api の代わりに Node.js で api ファイルを実行する。Windows でもシェルを使わない。
  copyFileSync(process.execPath, join(cwd, process.platform === "win32" ? "gh.exe" : "gh"));
  writeFileSync(join(cwd, "api"), `console.log(process.env.FAKE_PULLS);`);
  const output = join(cwd, "notes.md");
  const result = spawnSync(process.execPath, [SCRIPT, "--output", output], {
    cwd, encoding: "utf8",
    env: {
      ...process.env, ...env, GITHUB_ACTIONS: "",
      PATH: cwd + delimiter + process.env.PATH,
      FAKE_PULLS: JSON.stringify([[{ ...pr, body }]]),
    },
  });
  return { ...result, output };
}

test("[REL-004] --output は公開する文をファイルに書き出す", (t) => {
  const result = outputCommand(t, pr.body);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stderr, "");
  assert.equal(readFileSync(result.output, "utf8"), "- 更新しました。");
});

test("[REL-021] --output は節がないと PR 番号を示し、終了コード 1 で何も書き出さない", (t) => {
  const result = outputCommand(t, "本文");
  assert.equal(result.status, 1);
  assert.match(result.stderr, /PR #123.*節がありません/);
  assert.equal(existsSync(result.output), false);
});

test("本文の編集では Windows の CI を起動しない", () => {
  const ci = workflow("ci");
  assert.doesNotMatch(ci, /\bedited\b|--check-pr/);
});
