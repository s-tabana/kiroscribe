// Windows PowerShell 5.1 から Windows API を使うテストの実行と後処理。
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const INPUT = fileURLToPath(new URL("./WindowsInput.cs", import.meta.url));
const PRELUDE = `
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::Error.WriteLine('Add-Type WindowsInput')
Add-Type -LiteralPath $env:KIROSCRIBE_INPUT_DLL
[KiroscribeWindow]::UsePhysicalPixels()
`;

export function runStep(command, args, env, timeout) {
  const result = spawnSync(command, args, { encoding: "utf8", windowsHide: true, timeout, env });
  if (result.error || result.status !== 0) {
    const reason = result.error?.code ?? result.signal ?? result.status;
    throw new Error(
      `${path.basename(command)} の実行に失敗しました（${reason}、上限 ${timeout} ミリ秒）\n` +
        `標準エラー（処理の段階を含む）\n${result.stderr ?? ""}\n標準出力\n${result.stdout ?? ""}`,
      { cause: result.error },
    );
  }
  return result.stdout.trim();
}

export function powershell(script, variables) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-input-"));
  const dll = path.join(dir, "WindowsInput.dll");
  const state = path.join(dir, "mouse");
  const env = { ...process.env, ...variables, KIROSCRIBE_INPUT_DLL: dll, KIROSCRIBE_MOUSE_STATE: state };
  const invoke = (body, timeout) =>
    runStep("powershell.exe", ["-NoProfile", "-NonInteractive", "-Mta", "-ExecutionPolicy", "Bypass", "-Command", PRELUDE + body], env, timeout);
  try {
    // コンパイラを直接起動し、PowerShell の強制終了時に子プロセスが残るのを防ぐ。
    const compiler = path.join(process.env.SystemRoot, "Microsoft.NET", "Framework64", "v4.0.30319", "csc.exe");
    const deadline = performance.now() + (env.KIROSCRIBE_PAUSE_DRAG ? 10000 : 60_000);
    runStep(compiler, ["/nologo", "/target:library", "/codepage:65001", `/out:${dll}`, INPUT], env, 60_000);
    return invoke(script, Math.max(1, Math.floor(deadline - performance.now())));
  } catch (error) {
    // 強制終了では C# の finally が実行されない。終了を確認した後、別のプロセスで復元する。
    if (fs.existsSync(state)) {
      try {
        invoke("[KiroscribeMouse]::Restore()", 10_000);
        error.message += "\nマウスの復元を確認しました。";
      } catch (restoreError) {
        error.message += `\nマウスの復元に失敗しました。\n${restoreError.message}`;
      }
    }
    throw error;
  } finally {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
  }
}
