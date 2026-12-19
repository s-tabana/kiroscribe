// Windows PowerShell 5.1 から Windows API で位置を取得し、ドラッグを実行する。
import childProcess from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const INPUT = fileURLToPath(new URL("./WindowsInput.cs", import.meta.url));
const PRELUDE = `
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$timer = [Diagnostics.Stopwatch]::StartNew()
[Console]::Error.WriteLine("$($timer.ElapsedMilliseconds) ms: Add-Type WindowsInput")
Add-Type -LiteralPath $env:KIROSCRIBE_INPUT_DLL
[KiroscribeMouse]::Log($timer, 'UsePhysicalPixels')
[KiroscribeWindow]::UsePhysicalPixels()
`;

export function runStep(command, args, env, timeout, timings = []) {
  const start = performance.now();
  const result = childProcess.spawnSync(command, args, { encoding: "utf8", windowsHide: true, timeout, env });
  timings.push(`${path.basename(command)}: ${Math.round(performance.now() - start)} ms`);
  if (result.error || result.status !== 0) {
    const reason = result.error?.code ?? result.error?.message ?? result.signal ?? result.status;
    throw new Error(
      `${path.basename(command)} の実行に失敗しました（${reason}、上限 ${timeout} ミリ秒）\n` +
        `${timings.join("\n")}\n標準エラー（処理の段階を含む）\n${result.stderr ?? ""}\n標準出力\n${result.stdout ?? ""}`,
      { cause: result.error },
    );
  }
  if (result.stderr) timings.push(result.stderr.trim());
  return result.stdout.trim();
}

export function runDrag(script, variables) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-input-"));
  const dll = path.join(dir, "WindowsInput.dll");
  const state = path.join(dir, "mouse");
  const env = { ...process.env, ...variables, KIROSCRIBE_INPUT_DLL: dll, KIROSCRIBE_MOUSE_STATE: state };
  const timings = [];
  const invoke = (body, timeout, timings) =>
    runStep(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-Mta", "-ExecutionPolicy", "Bypass", "-Command", PRELUDE + body],
      env, timeout, timings,
    );
  try {
    // コンパイラを直接起動し、PowerShell の強制終了時に子プロセスが残るのを防ぐ。
    const compiler = path.join(process.env.SystemRoot, "Microsoft.NET", "Framework64", "v4.0.30319", "csc.exe");
    const start = performance.now();
    runStep(compiler, ["/nologo", "/target:library", "/codepage:65001", `/out:${dll}`, INPUT], env, 60_000, timings);
    const output = invoke(script, Math.max(1, Math.floor(start + 60_000 - performance.now())), timings);
    const elapsed = performance.now() - start;
    if (elapsed > 15_000) console.warn(`ドラッグに ${Math.round(elapsed)} ms かかりました。\n${timings.join("\n")}`);
    return output;
  } catch (error) {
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
    try {
      fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
    } catch (error) {
      console.warn(`作業フォルダを消せませんでした（${dir}）: ${error.message}`);
    }
  }
}
