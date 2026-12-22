import assert from "node:assert/strict";
import { spawnSync, execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, renameSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { addedLines, changedLines } from "./mutants-diff.mjs";
import { checkShard, collect, execute, main, plan, readReport, summarize } from "./mutants.mjs";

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

test("除外後の件数を30件ごとに最大256組に分ける", () => {
  assert.deepEqual(plan(3, 0).shards, []);
  assert.match(plan(3, 0).summary, /除外 3 件、対象 0 件/);
  assert.deepEqual(plan(31, 30).shards, ["0/1"]);
  assert.match(plan(31, 30).summary, /除外 1 件、対象 30 件/);
  assert.deepEqual(plan(31, 31).shards, ["0/2", "1/2"]);
  assert.deepEqual(plan(90, 90).shards, ["0/3", "1/3", "2/3"]);
  assert.deepEqual(plan(121, 121).shards, ["0/5", "1/5", "2/5", "3/5", "4/5"]);
  for (const selected of [7680, 7681]) {
    const { shards } = plan(selected, selected);
    assert.equal(shards.length, 256);
    assert.equal(shards.at(-1), "255/256");
  }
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

test("未検出と時間切れでは失敗せず、ツールや差分のエラーでは失敗する", async () => {
  for (const status of [0, 2, 3, 1, 5, 6, 70, 124, 137, null]) {
    const result = await checkShard(() => ({ status }));
    assert.equal(result.failed, ![0, 2, 3].includes(status));
    assert.equal(result.attempts, 1);
  }
});

test("変異前に失敗したテスト名を残し、再実行は同じ分割で1回に限る", async () => {
  for (const second of [0, 2, 3, 4, 5]) {
    const result = await checkShard((n) => ({
      status: n === 1 ? 4 : second,
      log: `test module::case_${n} ... FAILED\ntest other ... ok\n`,
    }));
    assert.equal(result.attempts, 2);
    assert.equal(result.failed, [4, 5].includes(second));
    assert.match(result.lines.join("\n"), /module::case_1.*\n.*再実行/);
    if (second === 4) assert.match(result.lines.join("\n"), /module::case_2/);
  }
});

test("分割の時間上限では、残りとビルド不可を合計し、変異ごとの時間切れを別に示す", async (t) => {
  const file = join(workspace(t), "outcomes.json");
  writeFileSync(file, JSON.stringify(sample));
  const result = await checkShard(() => ({ status: 124, interrupted: true }));
  assert.equal(result.failed, false);
  assert.match(result.lines.join(""), /打ち切り/);
  const { lines, warnings } = readReport(file, 7, result.interrupted);
  assert.match(lines[0], /試行 4 件 \/ 対象 7 件、検出 1 件、未検出 1 件/);
  assert.match(lines[1], /時間切れ 1 件、確認不可 4 件（ビルド不可 1 件、未完了 3 件）/);
  assert.match(lines[2], /test.rs:23:4: replace > with >=/);
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /^::warning file=crates\/core\/src\/test.rs,line=23::/);
  assert.throws(() => readReport(file, 7, false), /不足/);
});

test("欠落、破損、件数不一致の結果を受け付けない", (t) => {
  const file = join(workspace(t), "outcomes.json");
  for (const interrupted of [false, true]) assert.throws(() => readReport(file, 4, interrupted), /ありません/);
  writeFileSync(file, "{");
  assert.throws(() => readReport(file, 4, false), SyntaxError);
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
  assert.equal(lines.at(-1), "- `test  ::error::ˋ危険ˋ`");
});

test("注釈の行番号は正の整数に限る", () => {
  const data = structuredClone(sample);
  for (const line of [0, 1.5]) {
    data.outcomes.at(-1).scenario.Mutant.span.start.line = line;
    assert.throws(() => summarize(data, 4), /行番号/);
  }
});

test("負数、対象超過、余分な明細と内訳の矛盾を拒否する", () => {
  assert.throws(() => summarize({ ...sample, caught: -1, timeout: 3 }, 4), /件数/);
  assert.throws(() => summarize(sample, 3), /件数/);
  assert.throws(() => summarize({ ...sample, total_mutants: 5, outcomes: [...sample.outcomes, {}] }, 5));
  assert.throws(() => summarize({ ...sample, outcomes: [...sample.outcomes, {}] }, 4), /試行件数/);
  for (const kind of ["CaughtMutant", "Timeout", "Unviable", "MissedMutant"]) {
    const data = structuredClone(sample);
    data.outcomes.find((o) => o.summary === kind).summary = "unknown";
    assert.throws(() => summarize(data, 4), /内訳/);
  }
  assert.throws(() => summarize({ ...sample, caught: 2, timeout: 0 }, 4), /内訳/);
});

function job(t, shard = "") {
  const dir = workspace(t);
  const diff = join(dir, "core.diff");
  writeFileSync(diff, "@@ -0,0 +1,1 @@\n+fn example() {}\n");
  const env = {
    RUNNER_TEMP: dir, BASE_SHA: "abcdef1234", GITHUB_BASE_REF: "next",
    GITHUB_OUTPUT: join(dir, "output"), GITHUB_STEP_SUMMARY: join(dir, "summary"),
    SHARD: shard, DEADLINE: Math.floor(Date.now() / 1000) + 300,
  };
  const log = [];
  t.mock.method(console, "log", (line) => log.push(line));
  t.mock.method(console, "error", (line) => log.push(line));
  const args = ["-p", "kiroscribe-core", "--in-diff", diff, "--no-shuffle"];
  if (shard) args.push("--shard", shard);
  const list = ["mutants", "--list", "--json", "--jobs", "2", ...args];
  const calls = [];
  async function run(...responses) {
    const status = await main(env, (argv, deadline, capture) => {
      calls.push(argv);
      const reply = responses.shift();
      return typeof reply === "function" ? reply(argv, deadline, capture) : reply;
    });
    assert.equal(responses.length, 0);
    const summary = readFileSync(env.GITHUB_STEP_SUMMARY, "utf8");
    assert.match(summary, /^### .*\n\n比較先 `next`（`abcdef1`）/);
    assert.match(summary, /Linux でコンパイル対象外/);
    const tokens = new Set();
    for (let i = 0; i < calls.length; i++) {
      const token = log[2 * i].split("::stop-commands::")[1];
      assert.ok(token);
      tokens.add(token);
      assert.equal(log[2 * i + 1], `\n::${token}::`);
    }
    assert.equal(tokens.size, calls.length);
    return { status, summary, log: log.slice(calls.length * 2) };
  }
  return { env, run, args, list, calls };
}

const candidates = (count) => ({ status: 0, stdout: JSON.stringify(Array(count).fill({})) });

test("一覧取得の期限は開始から180秒後に設定する", async (t) => {
  const now = Date.now();
  t.mock.method(Date, "now", () => now);
  const result = await job(t).run((args, deadline) => {
    assert.equal(deadline, now + 180_000);
    return candidates(0);
  });
  assert.equal(result.status, 0);
});

test("計測期限が数値でなければ計測を始めない", async (t) => {
  const { env, run, calls } = job(t, "0/1");
  env.DEADLINE = "invalid";
  const result = await run(candidates(4));
  assert.equal(calls.length, 1);
  assert.match(result.summary, /計測期限が不正/);
});

test("空出力で候補なしと全件除外を区別し、除外後の件数で分割する", async (t) => {
  for (const [total, selected, shards] of [[0, 0, []], [2, 0, []], [31, 30, ["0/1"]]]) {
    const { env, run, calls, list } = job(t);
    const replies = total ? [candidates(total), selected ? candidates(selected) : { status: 0, stdout: "" }]
      : [{ status: 0, stdout: " \n" }];
    const { status, summary } = await run(...replies);
    assert.equal(status, 0);
    assert.deepEqual(calls, [[...list, "--no-config"], ...(total ? [list] : [])]);
    assert.ok(summary.includes(`候補 ${total} 件、除外 ${total - selected} 件、対象 ${selected} 件`));
    assert.equal(summary.includes("変異の候補はありません"), !total);
    assert.equal(readFileSync(env.GITHUB_OUTPUT, "utf8"), `shards=${JSON.stringify(shards)}\n`);
  }
});

test("一覧の異常終了、不正な JSON、配列以外、起動失敗では集計に失敗する", async (t) => {
  for (const reply of [
    { status: 1, stdout: "" }, { status: 0, stdout: "{" }, { status: 0, stdout: "{}" },
    { status: 0, interrupted: true, stdout: "" }, () => { throw new Error("起動失敗"); },
  ]) {
    assert.equal((await job(t).run(reply)).status, 1);
  }
});

function attempt(status, report, interrupted = false, log = "test api::check ... FAILED\n") {
  return (args) => {
    const dir = join(args[args.indexOf("--output") + 1], "mutants.out");
    mkdirSync(join(dir, "log"), { recursive: true });
    if (status === 4) writeFileSync(join(dir, "log/baseline.log"), log);
    if (report) writeFileSync(join(dir, "outcomes.json"), JSON.stringify(report));
    return { status, interrupted };
  };
}

test("変異前のビルド失敗、テスト失敗、段階が不明な失敗を区別する", async (t) => {
  for (const [phases, label] of [
    [["Build"], "ビルド失敗"],
    [["Build", "Test"], "テスト失敗"],
    [[], "確認の失敗"],
  ]) {
    const baseline = { scenario: "Baseline", summary: "Failure", phase_results: phases.map((phase) => ({ phase })) };
    const fail = attempt(4, { outcomes: [baseline] }, false, "");
    const { status, summary } = await job(t, "0/1").run(candidates(4), fail, fail);
    assert.equal(status, 1);
    for (const n of [1, 2]) assert.ok(summary.includes(`変異前の${label}（${n}回目）`));
    assert.equal(summary.includes("テスト名は確認不可"), label === "テスト失敗");
  }
});

test("同じ分割を再実行し、2回目の結果だけを集計して警告する", async (t) => {
  const { env, list, args, calls, run } = job(t, "1/2");
  const { status, summary, log } = await run(candidates(4), attempt(4), attempt(3, sample));
  assert.equal(status, 0);
  assert.deepEqual(calls, [list, ...[1, 2].map((n) => [
    "mutants", ...args, "--output", join(env.RUNNER_TEMP, `attempt-${n}`),
    "--annotations", "none", "--jobs", "2", "--jobserver-tasks", "4", "--timeout", "120",
    "--test-package", "kiroscribe-core", "--cargo-arg=--locked",
  ])]);
  assert.match(summary, /api::check[\s\S]*再実行しました[\s\S]*試行 4 件 \/ 対象 4 件/);
  assert.deepEqual(log, summarize(sample, 4).warnings);
});

test("再実行前に期限を過ぎた場合は初回の結果を使わず、起動しなかったと表示する", async (t) => {
  const { run, calls, env } = job(t, "0/1");
  const { status, summary } = await run(candidates(4), (args) => {
    t.mock.method(Date, "now", () => env.DEADLINE * 1000);
    return attempt(4, sample)(args);
  });
  assert.equal(calls.length, 2);
  assert.equal(status, 1);
  assert.match(summary, /api::check[\s\S]*期限.*再実行できません/);
  assert.doesNotMatch(summary, /再実行しました|試行 4 件/);
});

test("打ち切りは終了コードに依存せず、完了分を警告し、結果の欠落では失敗する", async (t) => {
  for (const exit of [124, 137, null, 4]) {
    const { status, summary, log } = await job(t, "0/1").run(candidates(7), attempt(exit, sample, true));
    assert.equal(status, 0);
    assert.match(summary, /打ち切[\s\S]*未完了 3 件[\s\S]*test.rs:23/);
    assert.deepEqual(log, summarize(sample, 7).warnings);
  }
  const missing = await job(t, "0/1").run(candidates(7), attempt(null, null, true));
  assert.equal(missing.status, 1);
  assert.match(missing.summary, /打ち切[\s\S]*対象 7 件[\s\S]*outcomes.json/);
});

test("計測の異常終了と再実行の失敗をジョブに反映する", async (t) => {
  for (const exit of [0, 2, 3, 1, 4, 5, 6, 70, 124, 137, null]) {
    const attempts = exit === 4 ? [attempt(4), attempt(4)] : [attempt(exit, sample)];
    const { status, summary } = await job(t, "0/1").run(candidates(4), ...attempts);
    assert.equal(status, [0, 2, 3].includes(exit) ? 0 : 1);
    if (exit === 4) assert.match(summary, /2回目.*api::check/);
  }
});

test("期限で残った未完了の件数を分割の番号を付けたファイルに書き、件数が分からなければ書かない", async (t) => {
  for (const [responses, expected] of [
    [[candidates(7), attempt(null, sample, true)], "3"],
    [[candidates(4), attempt(0, sample)], "0"],
    [[candidates(7), attempt(null, null, true)], undefined],
    [[candidates(4), attempt(1, sample)], undefined],
  ]) {
    const { env, run } = job(t, "2/5");
    await run(...responses);
    const file = join(env.RUNNER_TEMP, "incomplete", "shard-2");
    if (expected === undefined) assert.equal(existsSync(file), false);
    else assert.equal(readFileSync(file, "utf8"), expected);
  }
});

test("分割ごとの未完了を合計し、件数の無い分割があれば以上を付けて番号を示す", (t) => {
  const shards = ["0/3", "1/3", "2/3"];
  for (const [files, count, details] of [
    [["0", "0", "0"], "0 件", /分割 0\/3: 0 件\n- 分割 1\/3: 0 件\n- 分割 2\/3: 0 件/],
    [["3", "0", "12"], "15 件", /分割 0\/3: 3 件\n- 分割 1\/3: 0 件\n- 分割 2\/3: 12 件/],
    [["3", undefined, "12"], "15 件以上", /分割 2\/3: 12 件\n\n件数の分からない分割 1\/3\n/],
    [[], "0 件以上", /件数の分からない分割 0\/3、1\/3、2\/3/],
  ]) {
    const dir = workspace(t);
    const env = {
      RUNNER_TEMP: dir, SHARDS: JSON.stringify(shards),
      GITHUB_OUTPUT: join(dir, "output"), GITHUB_STEP_SUMMARY: join(dir, "summary"),
    };
    // 成果物が1件も無いときは、フォルダが作られない。
    if (files.length) mkdirSync(join(dir, "incomplete"));
    for (const [index, value] of files.entries()) {
      if (value !== undefined) writeFileSync(join(dir, "incomplete", `shard-${index}`), value);
    }
    collect(env);
    assert.equal(readFileSync(env.GITHUB_OUTPUT, "utf8"), `count=${count}\n`);
    const summary = readFileSync(env.GITHUB_STEP_SUMMARY, "utf8");
    assert.ok(summary.includes(`合計 ${count}\n`));
    assert.match(summary, details);
    assert.equal(summary.includes("件数の分からない"), count.endsWith("以上"));
  }
});

test("SHARDS を指定して起動すると、未完了の件数を合計して出力する", (t) => {
  const dir = workspace(t);
  const output = join(dir, "output");
  mkdirSync(join(dir, "incomplete"));
  writeFileSync(join(dir, "incomplete", "shard-0"), "3");
  const script = fileURLToPath(new URL("./mutants.mjs", import.meta.url));
  const result = spawnSync(process.execPath, [script], {
    env: {
      RUNNER_TEMP: dir, SHARDS: JSON.stringify(["0/1"]),
      GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: join(dir, "summary"), PATH: dir,
    },
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(readFileSync(output, "utf8"), "count=3 件\n");
});

function repository(t) {
  const cwd = workspace(t);
  const git = (...args) => execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
  git("init", "-q");
  git("config", "core.autocrlf", "false");
  const src = join(cwd, "crates/core/src");
  mkdirSync(src, { recursive: true });
  function snapshot() {
    git("add", "-A");
    return git("write-tree");
  }
  return { cwd, git, src, snapshot };
}

test("差分の見出しと追加行の数が一致しなければ拒否する", () => {
  assert.throws(() => addedLines("--- /dev/null\n+++ b/test.rs\n@@ -0,0 +1,2 @@\n+fn test() {}\n"), /差分の行数/);
});

test("日本語のパスと変更後の行番号を保ち、削除行と隣接行を含めない", (t) => {
  const { cwd, src, snapshot } = repository(t);
  const file = join(src, "日本語.rs");
  writeFileSync(file, "fn other() {}\n// old\nfn unchanged() {}\nfn before() {}\n");
  const base = snapshot();
  writeFileSync(file, "fn other() {}\n// new\nfn unchanged() {}\nfn after() {}\n");
  const diff = changedLines(`${base}..${snapshot()}`, cwd);
  assert.match(diff, /^\+\+\+ b\/crates\/core\/src\/日本語.rs$/m);
  assert.match(diff, /@@ -1,0 \+2,1 @@\n\+\/\/ new\n@@ -2,0 \+4,1 @@\n\+fn after/);
  assert.doesNotMatch(diff, /other|old|unchanged|before/);
});

test("削除だけと名前変更だけなら空の差分にし、テストの追加は残す", (t) => {
  const { cwd, src, snapshot } = repository(t);
  const file = join(src, "old.rs");
  writeFileSync(file, "fn other() {}\n// note\n");
  const base = snapshot();
  writeFileSync(file, "fn other() {}\n");
  const deleted = snapshot();
  assert.equal(changedLines(`${base}..${deleted}`, cwd), "");
  const dest = join(src, "new.rs");
  renameSync(file, dest);
  const renamed = snapshot();
  assert.equal(changedLines(`${deleted}..${renamed}`, cwd), "");
  writeFileSync(dest, "fn other() {}\n#[test] fn check() {}\n");
  assert.match(changedLines(`${renamed}..${snapshot()}`, cwd), /\+#\[test\] fn check/);
});

test("外部の差分ツール、変換、色、接頭辞、名前変更の設定に左右されない", (t) => {
  const { cwd, src, git, snapshot } = repository(t);
  const file = join(src, "first.rs");
  writeFileSync(join(cwd, ".gitattributes"), "*.rs diff=rust\n");
  writeFileSync(file, "fn retained_function() {}\n");
  const base = snapshot();
  renameSync(file, join(src, "second.rs"));
  writeFileSync(join(src, "second.rs"), "fn retained_function() {}\n// new\n");
  const range = `${base}..${snapshot()}`;
  const expected = changedLines(range, cwd);
  assert.match(expected, /\+\/\/ new/);
  assert.doesNotMatch(expected, /retained_function/);
  for (const [key, value] of [
    ["diff.external", "unused-diff"], ["diff.rust.textconv", "unused-convert"],
    ["color.ui", "always"], ["diff.renames", "false"], ["diff.mnemonicPrefix", "true"],
    ["diff.noprefix", "true"],
  ]) {
    git("config", key, value);
    assert.equal(changedLines(range, cwd), expected, key);
  }
});

// 専用セッションとプロセスグループへのシグナル送信は Linux の計測ジョブでのみ使う。
if (process.platform === "linux") {
  test("別グループで SIGINT を無視する孫を猶予後に SIGKILL で停止する", async (t) => {
    const signals = [];
    const kill = process.kill;
    t.mock.method(process, "kill", (pid, signal) => {
      signals.push({ pid, signal, time: Date.now() });
      return kill(pid, signal);
    });
    const deadline = Date.now() + 500;
    // ジョブ制御で孫を別グループに分け、強制終了が働かなくても4秒で終了させる。
    const result = await execute(["-c", `
      set -m
      trap 'exit 0' INT
      (trap '' INT; exec sleep 4) &
      echo "$$ $!"
      wait
    `], deadline, true, "bash", 300);
    const [child, grandchild] = result.stdout.trim().split(" ").map(Number);
    assert.equal(result.interrupted, true);
    const interrupt = signals.find(({ pid, signal }) => pid === -child && signal === "SIGINT");
    const force = signals.find(({ pid, signal }) => pid === -grandchild && signal === "SIGKILL");
    assert.ok(interrupt && force);
    assert.ok(force.time - interrupt.time >= 300);
    assert.equal(spawnSync("ps", ["-s", String(child)]).status, 1);
  });

  test("既定の猶予内に SIGINT 後の処理を終えた子は正常終了する", async () => {
    const result = await execute(["-e", `
      const timer = setTimeout(() => process.exit(1), 5000);
      process.on("SIGINT", () => {
        clearTimeout(timer);
        setTimeout(() => console.log("完了"), 1000);
      });
    `], Date.now() + 500, true, process.execPath);
    assert.equal(result.interrupted, true);
    assert.equal(result.status, 0);
    assert.equal(result.stdout.trim(), "完了");
  });

  test("子の標準出力と標準エラーをコマンドの停止と再開の間に出し、再開後に警告する", (t) => {
    const dir = workspace(t);
    // 計測の子が終了した後も、孫が標準エラーに書き込む。
    writeFileSync(join(dir, "cargo"), `#!/bin/bash
set -eu
if [[ $2 == --list ]]; then
  echo '[{},{},{},{}]'
  echo 'list diagnostic' >&2
  exit 0
fi
while [[ $1 != --output ]]; do shift; done
mkdir "$2/mutants.out"
echo '${JSON.stringify(sample)}' > "$2/mutants.out/outcomes.json"
echo 'measurement'
echo 'diagnostic' >&2
printf '%1048576s\\n' '' >&2
(sleep 0.1; echo 'last diagnostic') >&2 &
exit 2
`, { mode: 0o755 });
    const script = fileURLToPath(new URL("./mutants.mjs", import.meta.url));
    const result = spawnSync(process.execPath, [script], {
      env: {
        PATH: `${dir}:${process.env.PATH}`, RUNNER_TEMP: dir, SHARD: "0/1",
        DEADLINE: Math.floor(Date.now() / 1000) + 30, GITHUB_STEP_SUMMARY: join(dir, "summary"),
      },
      encoding: "utf8", maxBuffer: 2 * 1024 * 1024, timeout: 10_000,
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stderr.length, 0);
    const [start, list, listing, run, measurement] = result.stdout.split(/^::stop-commands::(.+)\n/m);
    assert.equal(start, "");
    assert.equal(listing, `list diagnostic\n\n::${list}::\n`);
    const tail = `\n::${run}::\n${summarize(sample, 4).warnings[0]}\n`;
    assert.ok(measurement.endsWith(tail));
    // 子の標準出力と標準エラーの間では読み取り順を指定しない。
    const output = measurement.slice(0, -tail.length);
    assert.ok(output.includes("measurement\n"));
    const diagnostic = output.replace("measurement\n", "");
    assert.ok(diagnostic === `diagnostic\n${" ".repeat(1024 * 1024)}\nlast diagnostic\n`);
  });

  test("期限でグループを停止し、子の終了と出力の読み取りを待つ", async () => {
    const result = await execute(["-e", `
      const child = require("node:child_process").spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"]);
      process.on("SIGINT", () => {});
      child.on("exit", (_, signal) => { console.log(signal); process.exitCode = 137; });
    `], Date.now() + 1000, true, process.execPath);
    assert.equal(result.interrupted, true);
    assert.equal(result.status, 137);
    assert.equal(result.stdout.trim(), "SIGINT");
  });
}
