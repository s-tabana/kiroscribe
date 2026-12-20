import { execFileSync, spawnSync } from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const notice = "検出されなかった箇所は、テストの抜けの候補です。0件でも、テストが十分とは限りません。呼び出しの省略や定数の変更などは作りません。";

export function plan(total, selected) {
  if (selected > total) throw new Error("除外後の件数が候補数を超えています");
  const count = Math.min(4, Math.ceil(selected / 30));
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
  const survivors = mutations.filter((o) => o.summary === "MissedMutant").map((o) => o.scenario.Mutant);
  if (survivors.length !== missed) throw new Error("未検出の一覧と件数が一致しません");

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
  return { lines, warnings };
}

export function checkShard(attempt) {
  const lines = [];
  for (let n = 1; n <= 2; n++) {
    const { status, log = "" } = attempt(n);
    if (status === 4) {
      const names = [...log.matchAll(/^test (.+?) \.\.\. FAILED\s*$/gm)].map((m) => code(m[1]));
      lines.push(`変異前のテスト失敗（${n}回目） ${names.join("、") || "テスト名は確認不可"}`);
      if (n === 1) {
        lines.push("同じ分割を1回再実行しました。");
        continue;
      }
    }
    // 124 は GNU timeout による分割全体の打ち切り。個別の変異の時間切れは 3。
    if (status === 124) lines.push("ジョブの制限時間に備えて計測を打ち切りました。");
    return { lines, status, attempts: n, failed: ![0, 2, 3, 124].includes(status) };
  }
}

export function readReport(file, expected, status) {
  if (!existsSync(file)) throw new Error("outcomes.json がありません");
  const data = JSON.parse(readFileSync(file, "utf8"));
  if (status !== 124 && data.total_mutants !== expected) throw new Error("変異の結果が不足しています");
  return summarize(data, expected);
}

function list(args) {
  const json = execFileSync("cargo", ["mutants", "--list", "--json", "--jobs", "2", ...args], {
    encoding: "utf8", maxBuffer: 128 * 1024 * 1024, timeout: 180_000,
  });
  const mutants = JSON.parse(json);
  if (!Array.isArray(mutants)) throw new Error("変異の一覧を取得できませんでした");
  return mutants.length;
}

function summary(lines) {
  appendFileSync(process.env.GITHUB_STEP_SUMMARY, [...lines, notice, ""].join("\n\n"));
}

function prepare(diff, args) {
  const changed = /^@@ /m.test(readFileSync(diff, "utf8"));
  const total = changed ? list([...args, "--no-config"]) : 0;
  const selected = total ? list(args) : 0;
  const { shards, summary: counts } = plan(total, selected);
  appendFileSync(process.env.GITHUB_OUTPUT, `shards=${JSON.stringify(shards)}\n`);
  summary([
    "### Rust の変異テスト",
    changed ? counts : "対象の変更なし",
  ]);
}

function run(dir, args, shard) {
  const expected = list(args);
  const lines = [`### Rust の変異テスト（分割 ${shard}）`];
  const deadline = Number(process.env.DEADLINE);
  const result = checkShard((n) => {
    // 再実行で初回の結果を読み込まないよう、出力先を分ける。
    const output = join(dir, `attempt-${n}`);
    mkdirSync(output);
    const seconds = deadline - Math.floor(Date.now() / 1000);
    if (seconds <= 0) return { status: 124 };
    const { status, error } = spawnSync("timeout", [
      "--signal=INT", "--kill-after=15s", `${seconds}s`, "cargo", "mutants", ...args, "--output", output,
      "--annotations", "none", "--jobs", "2", "--jobserver-tasks", "4", "--timeout", "120",
      "--test-package", "kiroscribe-core", "--cargo-arg=--locked",
    ], { stdio: "inherit" });
    if (error) throw error;
    const log = join(output, "mutants.out/log/baseline.log");
    return { status, log: status === 4 && existsSync(log) ? readFileSync(log, "utf8") : "" };
  });
  lines.push(...result.lines);
  const file = join(dir, `attempt-${result.attempts}/mutants.out/outcomes.json`);
  try {
    if (result.failed) throw new Error(`cargo-mutants の終了コード ${result.status}`);
    const report = readReport(file, expected, result.status);
    lines.push(...report.lines);
    for (const warning of report.warnings) console.log(warning);
  } catch (error) {
    lines.push(`計測失敗 ${code(error.message)}（確認不可 ${expected} 件）`);
    process.exitCode = 1;
  }
  summary(lines);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { RUNNER_TEMP: dir, SHARD: shard } = process.env;
  const diff = join(dir, "core.diff");
  const args = ["-p", "kiroscribe-core", "--in-diff", diff, "--no-shuffle"];
  if (shard) run(dir, [...args, "--shard", shard], shard);
  else prepare(diff, args);
}
