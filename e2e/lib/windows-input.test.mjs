import assert from "node:assert/strict";
import childProcess from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { visibleWindows } from "./uia.mjs";
import { runDrag, runStep } from "./windows-input.mjs";

if (process.platform === "win32") {
  test("ポップアップの幅の上限を拡大率 100% と 150% で判定する", () => {
    const output = runDrag(`
      [KiroscribeWindow]::FitsWidth(500, 500, 96)
      [KiroscribeWindow]::FitsWidth(501, 500, 96)
      [KiroscribeWindow]::FitsWidth(570, 500, 144)
      [KiroscribeWindow]::FitsWidth(750, 500, 144)
      [KiroscribeWindow]::FitsWidth(751, 500, 144)
    `, {});
    assert.deepEqual(output.split(/\s+/), ["True", "False", "True", "True", "False"]);
  });
}

test("マウス操作が時間切れになった段階と両方の出力を失敗の表示に残す", () => {
  const script = `
    console.log("sample output");
    console.error("LEFTDOWN");
    console.error("Drag 3/20");
    setInterval(() => {}, 1000);
  `;
  assert.throws(
    () => runStep(process.execPath, ["-e", script], process.env, 5000),
    (error) => {
      assert.match(error.message, /ETIMEDOUT/);
      assert.match(error.message, /LEFTDOWN\s+Drag 3\/20/);
      assert.match(error.message, /sample output/);
      return true;
    },
  );
});

test("処理の段階を記録しても、成功時の標準出力は JSON として読める", () => {
  const output = runStep(process.execPath, ["-e", 'console.error("GetWindowRect"); console.log("[10,20]")'], process.env, 5000);
  assert.deepEqual(JSON.parse(output), [10, 20]);
});

// csc.exe と powershell.exe の代わりに、同じ一時フォルダに DLL と復元用の座標を作る。
function simulateDrag(t, { failRestore, failCleanup, successAfterMs } = {}) {
  if (!process.env.SystemRoot) {
    process.env.SystemRoot = process.cwd();
    t.after(() => { delete process.env.SystemRoot; });
  }
  const directories = [];
  let now = 0;
  t.mock.method(performance, "now", () => now);
  const warn = t.mock.method(console, "warn", () => {});
  const remove = fs.rmSync;
  t.after(() => {
    for (const dir of directories) remove(dir, { recursive: true, force: true });
  });
  if (failCleanup) {
    t.mock.method(fs, "rmSync", () => { throw new Error("EBUSY"); });
  }
  const restore = t.mock.fn();
  t.mock.method(childProcess, "spawnSync", (command, args, { env, timeout }) => {
    const dll = env.KIROSCRIBE_INPUT_DLL;
    const state = env.KIROSCRIBE_MOUSE_STATE;
    if (path.basename(command) === "csc.exe") {
      directories.push(path.dirname(dll));
      fs.writeFileSync(dll, "");
      now += 100;
      return { status: 0, stdout: "" };
    }
    assert.equal(command, "powershell.exe");
    assert.ok(fs.existsSync(dll));
    if (args.at(-1).endsWith("[KiroscribeMouse]::Restore()")) {
      assert.equal(timeout, 10_000);
      restore(fs.readFileSync(state, "utf8"));
      if (failRestore) return { status: 1, stderr: "restore error" };
      fs.unlinkSync(state);
      return { status: 0, stdout: "" };
    }
    assert.equal(timeout, 59_900);
    if (successAfterMs !== undefined) {
      now = successAfterMs;
      return { status: 0, stdout: "ok", stderr: "123 ms: Drag 3/20" };
    }
    fs.writeFileSync(state, "10\n20");
    return { status: null, error: { code: "ETIMEDOUT" }, stderr: "123 ms: Drag 3/20\ndrag error", stdout: "drag output" };
  });
  return { directories, restore, warn };
}

test("時間切れの後に左ボタンとカーソルの復元を呼び、一時フォルダを削除する", (t) => {
  const { directories, restore } = simulateDrag(t);
  assert.throws(() => runDrag("drag", {}), /ETIMEDOUT/);
  assert.equal(restore.mock.callCount(), 1);
  assert.deepEqual(restore.mock.calls[0].arguments, ["10\n20"]);
  assert.equal(directories.length, 1);
  assert.equal(fs.existsSync(directories[0]), false);
});

test("復元と削除が失敗しても、時間切れの段階と両方の出力を残す", (t) => {
  const { warn } = simulateDrag(t, { failRestore: true, failCleanup: true });
  assert.throws(() => runDrag("drag", {}), /ETIMEDOUT.*123 ms: Drag 3\/20.*drag error.*drag output.*restore error/s);
  assert.match(warn.mock.calls[0].arguments[0], /EBUSY/);
});

test("一時フォルダを削除できなくてもドラッグの結果を返す", (t) => {
  const { warn } = simulateDrag(t, { successAfterMs: 15_000, failCleanup: true });
  assert.equal(runDrag("drag", {}), "ok");
  assert.equal(warn.mock.callCount(), 1);
  assert.match(warn.mock.calls[0].arguments[0], /EBUSY/);
});

test("合計が 15 秒を超えると成功時もコンパイルと操作の経過時間を表示する", (t) => {
  const { directories, warn } = simulateDrag(t, { successAfterMs: 15_001 });
  assert.equal(runDrag("drag", {}), "ok");
  assert.match(warn.mock.calls[0].arguments[0], /csc\.exe: 100 ms.*powershell\.exe: 14901 ms.*123 ms: Drag 3\/20/s);
  assert.equal(fs.existsSync(directories[0]), false);
});

test("UI オートメーションの起動失敗と時間切れで理由と両方の出力を表示する", (t) => {
  for (const code of ["ENOENT", "ETIMEDOUT"]) {
    const spawn = t.mock.method(childProcess, "spawnSync", () => ({
      status: null, error: { code }, stderr: "uia error", stdout: "uia output",
    }));
    assert.throws(() => visibleWindows(1), new RegExp(code + ".*uia error.*uia output", "s"));
    spawn.mock.restore();
  }
});
