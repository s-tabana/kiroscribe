// Windows PowerShell 5.1 から Windows API で位置を取得し、ドラッグを実行する。
import childProcess from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const INPUT = fileURLToPath(new URL("./WindowsInput.cs", import.meta.url));
const SLOW_MS = 15_000;
const PRELUDE = `
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$startedAt = [long]$env:KIROSCRIBE_PS_START_MS
$ticks = [System.Diagnostics.Stopwatch]::GetTimestamp()
$elapsed = [Math]::Floor($ticks * 1000.0 / [System.Diagnostics.Stopwatch]::Frequency) - $startedAt
[Console]::Error.WriteLine("$elapsed ms: Add-Type WindowsInput")
Add-Type -LiteralPath $env:KIROSCRIBE_INPUT_DLL
[KiroscribeMouse]::Log($startedAt, 'UsePhysicalPixels')
[KiroscribeWindow]::UsePhysicalPixels()
`;

export function runStep(command, args, env, timeout, { dragTimings, operation } = {}) {
  const timings = dragTimings ?? [];
  const stages = dragTimings && command === "powershell.exe";
  const start = performance.now();
  // Windows では Node.js と Stopwatch が共通の QueryPerformanceCounter を使う。
  if (stages) env = { ...env, KIROSCRIBE_PS_START_MS: String(process.hrtime.bigint() / 1_000_000n) };
  const result = childProcess.spawnSync(command, args, { encoding: "utf8", windowsHide: true, timeout, env });
  const elapsed = performance.now() - start;
  const label = operation ? `${operation} / ${path.basename(command)}` : path.basename(command);
  timings.push(`${label}: ${Math.round(elapsed)} ms`);
  if (result.error || result.status !== 0) {
    const reason = result.error?.code ?? result.error?.message ?? result.signal ?? `終了コード ${result.status}`;
    const heading = stages ? "標準エラー（処理の段階を含む）" : "標準エラー";
    throw new Error(
      `${path.basename(command)} の実行に失敗しました（${reason}、上限 ${timeout} ミリ秒）\n` +
        `${timings.join("\n")}\n${heading}\n${result.stderr ?? ""}\n標準出力\n${result.stdout ?? ""}`,
      { cause: result.error },
    );
  }
  if (dragTimings && result.stderr) {
    const log = result.stderr.trim();
    timings.push(log);
    const last = stages && /^(\d+) ms: /.exec(log.split("\n").at(-1));
    if (last) timings.push(`最後の段階から終了まで: ${Math.max(0, Math.round(elapsed) - Number(last[1]))} ms`);
  } else if (!dragTimings && elapsed > SLOW_MS) {
    console.warn(`UI オートメーションに時間がかかりました。\n${timings.join("\n")}`);
  }
  return result.stdout.trim();
}

export function runDrag(script, variables) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-input-"));
  const dll = path.join(dir, "WindowsInput.dll");
  const state = path.join(dir, "mouse");
  const env = { ...process.env, ...variables, KIROSCRIBE_INPUT_DLL: dll, KIROSCRIBE_MOUSE_STATE: state };
  const timings = [];
  const invoke = (body, timeout, timings = []) =>
    runStep(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-Mta", "-ExecutionPolicy", "Bypass", "-Command", PRELUDE + body],
      env, timeout, { dragTimings: timings },
    );
  const start = performance.now();
  let failure;
  try {
    // コンパイラを直接起動し、PowerShell の強制終了時に子プロセスが残るのを防ぐ。
    const compiler = path.join(process.env.SystemRoot, "Microsoft.NET", "Framework64", "v4.0.30319", "csc.exe");
    runStep(compiler, ["/nologo", "/target:library", "/codepage:65001", `/out:${dll}`, INPUT], env, 60_000, { dragTimings: timings });
    return invoke(script, Math.max(1, Math.floor(start + 60_000 - performance.now())), timings);
  } catch (error) {
    failure = error;
    // 強制終了では C# の finally が実行されない。終了を確認した後、別のプロセスで復元する。
    if (fs.existsSync(state)) {
      try {
        invoke("[KiroscribeMouse]::Restore()", 10_000);
      } catch (restoreError) {
        error.message += `\nマウスの復元に失敗しました。\n${restoreError.message}`;
      }
    }
    throw error;
  } finally {
    const cleanupStart = performance.now();
    try {
      fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
    } catch (error) {
      console.warn(`作業フォルダを消せませんでした（${dir}）: ${error.message}`);
    }
    const end = performance.now();
    const cleanup = `作業フォルダの削除: ${Math.round(end - cleanupStart)} ms`;
    if (failure) failure.message += `\n${cleanup}`;
    else if (end - start > SLOW_MS) {
      console.warn(`ドラッグに ${Math.round(end - start)} ms かかりました。\n${timings.join("\n")}\n${cleanup}`);
    }
  }
}
