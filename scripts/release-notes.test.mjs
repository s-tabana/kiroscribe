import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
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
  base: { ref: "main", repo: { full_name: repo } },
  merged_at: "2026-12-01T00:00:00Z",
  merge_commit_sha: sha,
  body: "## リリースノート\n- 更新しました。",
};
const api = (...pages) => () => JSON.stringify(pages);

test("[REL-004] 次の第 2 レベルの見出しまでを読み、コードブロック内の見出しは無視する", () => {
  for (const fence of ["````", "~~~~"]) {
    const example = [fence + "md", fence.slice(1), "## リリースノート", fence + "説明", "## 例", fence];
    const notes = ["### 更新", "##見出しではない", ...example, "- 本文"];
    const body = [...example, "## リリースノート", "", ...notes, "", "## 検査", "非公開"].join("\n");
    assert.equal(extractReleaseNotes(body), notes.join("\n"));
  }
});

test("[REL-004] 取り込み先、マージ日時、コミットが一致する PR を全ページから選ぶ", () => {
  const others = [
    { ...pr, base: { ...pr.base, ref: "next" } },
    { ...pr, base: { ...pr.base, repo: { full_name: "other/repo" } } },
    { ...pr, merged_at: null },
    { ...pr, merge_commit_sha: "b".repeat(40) },
  ];
  assert.equal(releaseNotesForCommit(env, api(others, [pr])), "- 更新しました。");
  assert.throws(() => releaseNotesForCommit(env, api(others)), /0 件/);
  assert.throws(() => releaseNotesForCommit(env, api([pr], [pr])), /2 件/);
  assert.throws(() => releaseNotesForCommit(env, () => { throw new Error("HTTP 403"); }), /HTTP 403/);
});

test("[REL-004] 見出しの欠落と空の節は配布前と main 向けの版変更時に拒否する", () => {
  for (const body of [null, "## 利用者向けの変更\n- 更新", "## リリースノート案\n本文",
    "```\n## リリースノート\n本文\n```", "## リリースノート", "## リリースノート\r\n \t\r\n## 検査\r\n結果"]) {
    const invalid = { ...pr, body };
    assert.throws(() => releaseNotesForCommit(env, api([invalid])), /リリースノート/);
    assert.throws(() => checkPullRequest(invalid, "0.2.0", "0.3.0"), /リリースノート/);
    assert.doesNotThrow(() => checkPullRequest(invalid, "0.2.0", "0.2.0"));
    assert.doesNotThrow(() => checkPullRequest({ ...invalid, base: { ref: "next" } }, "0.2.0", "0.3.0"));
  }
});

test("[REL-004][REL-005] タグと手動の両方で、シェルの記号を含む本文をそのまま公開用と latest.json に使う", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "kiroscribe-notes-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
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
    assert.equal(buildLatestJson({ version: "0.3.0", installer: "app.exe", signature, notes: result, repo }).notes, result);
  }
});

test("[REL-004] ビルド前に一度だけ抽出し、公開と再公開には確認したファイルを使う", () => {
  const workflow = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
  const [preflight, publish] = workflow.split("\n  installer-e2e:");
  assert.match(preflight, /node scripts\/release-notes\.mjs --output "\$NOTES_FILE"/);
  assert.match(preflight, /upload-artifact@[\da-f]+[\s\S]*path: \$\{\{ env.NOTES_FILE \}\}/);
  assert.doesNotMatch(publish, /release-notes\.mjs/);
  assert.match(publish, /download-artifact@[\da-f]+[\s\S]*name: \$\{\{ needs.preflight.outputs.notes \}\}/);
  assert.match(publish, /--notes "\$NOTES_FILE"/);
  assert.equal(publish.match(/--notes-file "\$NOTES_FILE"/g)?.length, 2);
  const ci = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
  assert.match(ci, /node scripts\/release-notes\.mjs --check-pr/);
  assert.doesNotMatch(ci + workflow, /github\.event\.pull_request\.body/);
});

test("[REL-004] 引数が足りなければ、使い方を添えて終了コード 1 にする", () => {
  const result = spawnSync(process.execPath, [SCRIPT], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "" },
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /--output/);
  assert.match(result.stderr, /使い方/);
});

test("[REL-004] GitHub Actions の中では、エラーを注釈（::error::）として出す", () => {
  const result = spawnSync(process.execPath, [SCRIPT], {
    encoding: "utf8",
    env: { ...process.env, GITHUB_ACTIONS: "true" },
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /^::error::引数が足りません: --output%0A使い方: /);
});
