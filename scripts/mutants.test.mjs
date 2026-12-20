import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { checkShard, plan, readReport, summarize } from "./mutants.mjs";

function workspace(t) {
  const dir = mkdtempSync(join(tmpdir(), "kiroscribe-mutants-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

const sample = {
  total_mutants: 4, caught: 1, missed: 1, timeout: 1, unviable: 1,
  outcomes: [
    { summary: "Success", scenario: "Baseline" },
    { summary: "CaughtMutant" },
    { summary: "Timeout" },
    { summary: "Unviable" },
    {
      summary: "MissedMutant",
      scenario: {
        Mutant: {
          file: "crates/core/src/test.rs",
          name: "crates/core/src/test.rs:23:4: replace > with >= in test",
          span: { start: { line: 23 } },
        },
      },
    },
  ],
};

test("除外後の件数を30件ごとに最大4組に分ける", () => {
  assert.deepEqual(plan(3, 0).shards, []);
  assert.match(plan(3, 0).summary, /除外 3 件、対象 0 件/);
  assert.deepEqual(plan(31, 30).shards, ["0/1"]);
  assert.match(plan(31, 30).summary, /除外 1 件、対象 30 件/);
  assert.deepEqual(plan(31, 31).shards, ["0/2", "1/2"]);
  assert.deepEqual(plan(90, 90).shards, ["0/3", "1/3", "2/3"]);
  assert.deepEqual(plan(121, 121).shards, ["0/4", "1/4", "2/4", "3/4"]);
  assert.throws(() => plan(1, 2));
});

test("Rust の変更がなければ cargo を呼ばず、確認結果を表示する", (t) => {
  const dir = workspace(t);
  const output = join(dir, "output");
  const summary = join(dir, "summary");
  writeFileSync(join(dir, "core.diff"), "");
  const script = fileURLToPath(new URL("./mutants.mjs", import.meta.url));
  const result = spawnSync(process.execPath, [script], {
    env: { RUNNER_TEMP: dir, GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: summary, PATH: dir },
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(readFileSync(output, "utf8"), "shards=[]\n");
  assert.match(readFileSync(summary, "utf8"), /対象の変更なし/);
});

test("未検出と時間切れでは失敗せず、ツールや差分のエラーでは失敗する", () => {
  for (const status of [0, 2, 3, 1, 5, 6, 70, 137, null]) {
    const result = checkShard(() => ({ status }));
    assert.equal(result.failed, ![0, 2, 3].includes(status));
    assert.equal(result.attempts, 1);
  }
});

test("変異前に失敗したテスト名を残し、再実行は同じ分割で1回に限る", () => {
  for (const second of [0, 2, 3, 4, 5]) {
    const result = checkShard((n) => ({
      status: n === 1 ? 4 : second,
      log: `test module::case_${n} ... FAILED\ntest other ... ok\n`,
    }));
    assert.equal(result.attempts, 2);
    assert.equal(result.failed, [4, 5].includes(second));
    assert.match(result.lines.join("\n"), /module::case_1.*\n.*再実行/);
    if (second === 4) assert.match(result.lines.join("\n"), /module::case_2/);
  }
});

test("分割の時間上限では、残りとビルド不可を合計し、変異ごとの時間切れを別に示す", (t) => {
  const file = join(workspace(t), "outcomes.json");
  writeFileSync(file, JSON.stringify(sample));
  const result = checkShard(() => ({ status: 124 }));
  assert.equal(result.failed, false);
  assert.match(result.lines.join(""), /打ち切り/);
  const { lines, warnings } = readReport(file, 7, result.status);
  assert.match(lines[0], /試行 4 件 \/ 対象 7 件、検出 1 件、未検出 1 件/);
  assert.match(lines[1], /時間切れ 1 件、確認不可 4 件（ビルド不可 1 件、未完了 3 件）/);
  assert.match(lines[2], /test.rs:23:4: replace > with >=/);
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /^::warning file=crates\/core\/src\/test.rs,line=23::/);
  assert.throws(() => readReport(file, 7, 2), /不足/);
});

test("欠落、破損、件数不一致の結果を受け付けない", (t) => {
  const file = join(workspace(t), "outcomes.json");
  for (const status of [0, 2, 3, 124]) assert.throws(() => readReport(file, 4, status), /ありません/);
  writeFileSync(file, "{");
  assert.throws(() => readReport(file, 4, 0), SyntaxError);
  assert.throws(() => summarize({ ...sample, caught: 2 }, 4));
  assert.throws(() => summarize({ ...sample, outcomes: [] }, 4));
  assert.throws(() => summarize({ ...sample, caught: 2, missed: 0 }, 4));
});

test("ファイル名と変異の内容から別の注釈を挿入できない", () => {
  const data = structuredClone(sample);
  const mutant = data.outcomes.at(-1).scenario.Mutant;
  mutant.file = "test,foo:bar%0A.rs";
  mutant.name = "test\r\n::error::`危険`";
  const { lines, warnings } = summarize(data, 4);
  assert.match(warnings[0], /test%2Cfoo%3Abar%250A.rs,line=23::test%0D%0A/);
  assert.doesNotMatch(lines.at(-1), /[\r\n]/);
});
