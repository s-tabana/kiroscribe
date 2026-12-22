import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { setTimeout as sleep } from "node:timers/promises";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const notice = [
  "検出されなかった箇所は、テストの抜けの候補です。",
  "Linux でコンパイル対象外のコードも未検出に含まれます。",
  "0件でも、テストが十分とは限りません。",
  "呼び出しの省略や定数の変更などは作りません。",
].join("\n");

export function plan(total, selected) {
  if (selected > total) throw new Error("除外後の件数が候補数を超えています");
  // 256 は GitHub Actions の1つの matrix で作れるジョブの上限。
  const count = Math.min(256, Math.ceil(selected / 30));
  return {
    summary: `候補 ${total} 件、除外 ${total - selected} 件、対象 ${selected} 件（${count} 分割）`,
    shards: Array.from({ length: count }, (_, index) => `${index}/${count}`),
  };
}

// ログやソースに含まれる改行と記号を、注釈の引数や Markdown として解釈させない。
function code(text) {
  return "`" + text.replace(/[\r\n]/g, " ").replaceAll("`", "ˋ") + "`";
}

function escapeCommand(text) {
  return text.replaceAll("%", "%25").replaceAll("\r", "%0D").replaceAll("\n", "%0A");
}

export function summarize(data, expected) {
  const { total_mutants: tested, caught, missed, timeout, unviable, outcomes } = data;
  const counts = [tested, caught, missed, timeout, unviable, expected];
  if (
    !counts.every((n) => Number.isSafeInteger(n) && n >= 0) ||
    tested > expected ||
    tested !== caught + missed + timeout + unviable
  ) {
    throw new Error("変異の件数が一致しません");
  }
  const mutations = outcomes.filter((o) => o.scenario !== "Baseline");
  if (mutations.length !== tested) throw new Error("試行件数と結果の件数が一致しません");
  const totals = { CaughtMutant: caught, MissedMutant: missed, Timeout: timeout, Unviable: unviable };
  for (const [kind, count] of Object.entries(totals)) {
    if (mutations.filter((o) => o.summary === kind).length !== count) {
      throw new Error("変異の内訳と明細が一致しません");
    }
  }
  const survivors = mutations.filter((o) => o.summary === "MissedMutant").map((o) => o.scenario.Mutant);

  const lines = [
    `試行 ${tested} 件 / 対象 ${expected} 件、検出 ${caught} 件、未検出 ${missed} 件`,
    `時間切れ ${timeout} 件、確認不可 ${unviable + expected - tested} 件（ビルド不可 ${unviable} 件、未完了 ${expected - tested} 件）`,
  ];
  const warnings = [];
  for (const { name, file, span } of survivors) {
    const line = span.start.line;
    if (!Number.isSafeInteger(line) || line < 1) throw new Error("変異の行番号が不正です");
    const path = escapeCommand(file).replaceAll(",", "%2C").replaceAll(":", "%3A");
    warnings.push(`::warning file=${path},line=${line}::${escapeCommand(name)}`);
    lines.push(`- ${code(name)}`);
  }
  return { lines, warnings, incomplete: expected - tested };
}

function baselinePhase(file) {
  if (!existsSync(file)) return;
  try {
    const data = JSON.parse(readFileSync(file, "utf8"));
    const baseline = data.outcomes?.find((o) => o.scenario === "Baseline");
    if (baseline?.summary === "Failure") return baseline.phase_results?.at(-1)?.phase;
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
  }
}

export async function checkShard(attempt) {
  const lines = [];
  for (let n = 1; n <= 2; n++) {
    const result = await attempt(n);
    if (!result) {
      lines.push(n === 2 ? "期限に達したため再実行できませんでした。" : "計測開始前に期限に達しました。");
      return { lines, attempts: n - 1, failed: true };
    }
    if (n === 2) lines.push("同じ分割を1回再実行しました。");
    const { status, log = "", interrupted = false } = result;
    if (interrupted) {
      lines.push("ジョブの制限時間に備えて計測を打ち切りました。");
    } else if (status === 4) {
      const names = [...log.matchAll(/^test (.+?) \.\.\. FAILED\s*$/gm)].map((m) => code(m[1]));
      if (result.phase === "Build") {
        lines.push(`変異前のビルド失敗（${n}回目）`);
      } else if (result.phase === "Test" || names.length) {
        lines.push(`変異前のテスト失敗（${n}回目） ${names.join("、") || "テスト名は確認不可"}`);
      } else {
        lines.push(`変異前の確認の失敗（${n}回目）`);
      }
      if (n === 1) continue;
    }
    return { lines, status, attempts: n, interrupted, failed: !interrupted && ![0, 2, 3].includes(status) };
  }
}

export function readReport(file, expected, interrupted) {
  if (!existsSync(file)) throw new Error("outcomes.json がありません");
  const data = JSON.parse(readFileSync(file, "utf8"));
  if (!interrupted && data.total_mutants !== expected) throw new Error("変異の結果が不足しています");
  return summarize(data, expected);
}

// cargo-mutants はビルドやテストごとに別のプロセスグループを作る。
// Linux で専用のセッションを作り、親が終了しても残ったグループを確認する。
function activeGroups(session) {
  const ps = spawnSync("ps", ["-s", String(session), "-o", "pgid=,stat="], { encoding: "utf8" });
  if (ps.error) throw ps.error;
  if (ps.stderr || ![0, 1].includes(ps.status)) throw new Error("プロセスグループを確認できません");
  return new Set([...ps.stdout.matchAll(/^\s*(\d+)\s+[^Z\s]/gm)].map((m) => Number(m[1])));
}

function signalGroup(group, signal) {
  try {
    process.kill(-group, signal);
    return true;
  } catch (error) {
    if (error.code !== "ESRCH") throw error;
    return false;
  }
}

export async function execute(args, deadline, capture, command = "cargo", graceMs = 15_000) {
  const child = spawn(command, args, { detached: true, stdio: ["ignore", "pipe", "pipe"] });
  let stdout = "";
  let bytes = 0;
  const limit = 128 * 1024 * 1024;
  if (capture) {
    child.stdout.setEncoding("utf8").on("data", (chunk) => {
      bytes += Buffer.byteLength(chunk);
      if (bytes <= limit) stdout += chunk;
    });
  } else {
    child.stdout.pipe(process.stdout, { end: false });
  }
  // 標準エラーもコマンドの停止と再開の間に収めるため、標準出力に流す。
  child.stderr.pipe(process.stdout, { end: false });

  const closed = once(child, "close");
  const controller = new AbortController();
  const timer = sleep(deadline - Date.now(), null, { signal: controller.signal });
  const finished = await Promise.race([closed, timer]).finally(() => controller.abort());
  const interrupted = !finished && signalGroup(child.pid, "SIGINT");
  if (interrupted) {
    const forceAt = Date.now() + graceMs;
    for (;;) {
      const groups = activeGroups(child.pid);
      if (!groups.size) break;
      if (Date.now() >= forceAt) {
        for (const group of groups) signalGroup(group, "SIGKILL");
      }
      await sleep(100);
    }
  }
  const [status] = await closed;
  if (bytes > limit) throw new Error("変異の一覧が 128 MiB を超えました");
  return { status, stdout, interrupted };
}

async function cargo(executor, args, deadline, capture) {
  const token = randomUUID();
  console.log(`::stop-commands::${token}`);
  try {
    return await executor(["mutants", ...args], deadline, capture);
  } finally {
    console.log(`\n::${token}::`);
  }
}

async function list(executor, args) {
  const { stdout, status, interrupted } = await cargo(executor,
    ["--list", "--json", "--jobs", "2", ...args], Date.now() + 180_000, true);
  if (interrupted || status !== 0) throw new Error(`変異の一覧取得に失敗しました（終了コード ${status}）`);
  const mutants = stdout.trim() ? JSON.parse(stdout) : [];
  if (!Array.isArray(mutants)) throw new Error("変異の一覧を取得できませんでした");
  return mutants.length;
}

async function prepare(env, executor, diff, args) {
  const changed = /^@@ /m.test(readFileSync(diff, "utf8"));
  const total = changed ? await list(executor, [...args, "--no-config"]) : 0;
  const selected = total ? await list(executor, args) : 0;
  const { shards, summary: counts } = plan(total, selected);
  appendFileSync(env.GITHUB_OUTPUT, `shards=${JSON.stringify(shards)}\n`);
  if (!changed) return ["対象の変更なし"];
  if (!total) return ["Rust の変更はありますが、変異の候補はありません。", counts];
  return [counts];
}

async function run(env, executor, args, lines) {
  const expected = await list(executor, args);
  const deadline = Number(env.DEADLINE) * 1000;
  if (!Number.isSafeInteger(deadline)) throw new Error("計測期限が不正です");
  const result = await checkShard(async (n) => {
    if (Date.now() >= deadline) return;
    // 再実行で初回の結果を読み込まないよう、出力先を分ける。
    const output = join(env.RUNNER_TEMP, `attempt-${n}`);
    mkdirSync(output);
    const attempt = await cargo(executor, [
      ...args, "--output", output, "--annotations", "none", "--jobs", "2", "--jobserver-tasks", "4",
      "--timeout", "120", "--test-package", "kiroscribe-core", "--cargo-arg=--locked",
    ], deadline, false);
    if (attempt.status === 4 && !attempt.interrupted) {
      attempt.phase = baselinePhase(join(output, "mutants.out/outcomes.json"));
      const log = join(output, "mutants.out/log/baseline.log");
      if (existsSync(log)) attempt.log = readFileSync(log, "utf8");
    }
    return attempt;
  });
  lines.push(...result.lines);
  try {
    if (result.failed) {
      throw new Error(result.status === undefined ? "計測期限切れ" : `cargo-mutants の終了コード ${result.status}`);
    }
    const file = join(env.RUNNER_TEMP, `attempt-${result.attempts}/mutants.out/outcomes.json`);
    const report = readReport(file, expected, result.interrupted);
    lines.push(...report.lines);
    for (const warning of report.warnings) console.log(warning);
    const dir = join(env.RUNNER_TEMP, "incomplete");
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, `shard-${env.SHARD.split("/")[0]}`), String(report.incomplete));
  } catch (error) {
    lines.push(`対象 ${expected} 件、確認不可 ${expected} 件`);
    throw error;
  }
}

// 分割ごとの未完了の件数を合計する。件数のファイルが無い分割があれば、合計は下限になる。
export function collect(env) {
  const counts = [];
  const unknown = [];
  let sum = 0;
  for (const [index, shard] of JSON.parse(env.SHARDS).entries()) {
    const file = join(env.RUNNER_TEMP, "incomplete", `shard-${index}`);
    if (!existsSync(file)) {
      unknown.push(shard);
      continue;
    }
    const count = JSON.parse(readFileSync(file, "utf8"));
    sum += count;
    counts.push(`- 分割 ${shard}: ${count} 件`);
  }
  const total = `${sum} 件${unknown.length ? "以上" : ""}`;
  const lines = ["### Rust の変異の未完了", `合計 ${total}`];
  if (counts.length) lines.push(counts.join("\n"));
  if (unknown.length) lines.push(`件数の分からない分割 ${unknown.join("、")}`);
  appendFileSync(env.GITHUB_OUTPUT, `count=${total}\n`);
  appendFileSync(env.GITHUB_STEP_SUMMARY, [...lines, ""].join("\n\n"));
}

export async function main(env, executor = execute) {
  const { RUNNER_TEMP: dir, SHARD: shard, GITHUB_BASE_REF: base, BASE_SHA: sha } = env;
  const diff = join(dir, "core.diff");
  const args = ["-p", "kiroscribe-core", "--in-diff", diff, "--no-shuffle"];
  const lines = [`### Rust の変異テスト${shard ? `（分割 ${shard}）` : ""}`];
  if (base && sha) lines.push(`比較先 ${code(base)}（${code(sha.slice(0, 7))}）`);
  try {
    if (shard) await run(env, executor, [...args, "--shard", shard], lines);
    else lines.push(...await prepare(env, executor, diff, args));
    return 0;
  } catch (error) {
    lines.push(`計測失敗 ${code(error.message)}`);
    console.error(`計測失敗 ${escapeCommand(error.message)}`);
    return 1;
  } finally {
    appendFileSync(env.GITHUB_STEP_SUMMARY, [...lines, notice, ""].join("\n\n"));
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  if (process.env.SHARDS) collect(process.env);
  else process.exitCode = await main(process.env);
}
