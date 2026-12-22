import assert from "node:assert/strict";
import childProcess from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { dragWindow, openMenu, trayIcons, visibleWindows } from "./uia.mjs";
import { runDrag, runStep } from "./windows-input.mjs";

if (process.platform === "win32") {
  // Windows の時計は変更せず、各プロセスが読むシステム時刻だけを補正する。
  function checkClock(t, phase, shift) {
    const spawn = childProcess.spawnSync;
    const warn = t.mock.method(console, "warn", () => {});
    const wallTime = Date.now;
    const monotonic = performance.now.bind(performance);
    const compileDelay = 16_000;
    let now = 0;
    let start;
    // 起動前の補正では Node.js だけが補正前の時刻を返す場合を再現する。
    let offset = phase === "起動前" ? -shift : 0;
    t.mock.method(Date, "now", () => wallTime() + offset);
    t.mock.method(performance, "now", () => now);
    t.mock.method(childProcess, "spawnSync", (command, args, options) => {
      if (path.basename(command) === "csc.exe") {
        const clock = path.join(path.dirname(options.env.KIROSCRIBE_INPUT_DLL), "Clock.cs");
        fs.writeFileSync(clock, `static class DateTimeOffset {
          public static System.DateTimeOffset UtcNow {
            get { return System.DateTimeOffset.UtcNow.AddMilliseconds(${phase === "起動前" ? 0 : shift}); }
          }
        }`);
        const result = spawn(command, [...args, clock], options);
        // コンパイル時間だけを延ばし、ドラッグの遅延の警告を出す。
        now = compileDelay;
        start = monotonic();
        return result;
      }
      const script = args.at(-1).replaceAll(
        "[DateTimeOffset]::UtcNow",
        `([DateTimeOffset]::UtcNow.AddMilliseconds(${phase === "起動中" ? shift : 0}))`,
      );
      const reference = "$reference = [System.Diagnostics.Stopwatch]::StartNew()\n";
      const result = spawn(command, [...args.slice(0, -1), reference + script], options);
      now += Math.ceil(monotonic() - start);
      offset = phase === "起動前" ? 0 : shift;
      return result;
    });
    const duration = Number(runDrag(`
      Start-Sleep -Milliseconds 300
      [KiroscribeMouse]::Log($startedAt, 'Check')
      $reference.ElapsedMilliseconds
    `, {}));
    const log = warn.mock.calls.at(-1).arguments[0];
    const total = now - compileDelay;
    assert.equal(Number(/powershell\.exe: (\d+) ms/.exec(log)[1]), total);
    const first = Number(/(-?\d+) ms: Add-Type WindowsInput/.exec(log)[1]);
    const stage = Number(/(-?\d+) ms: UsePhysicalPixels/.exec(log)[1]);
    const check = Number(/(-?\d+) ms: Check/.exec(log)[1]);
    assert.ok(first > 0 && first <= total, log);
    assert.ok(stage >= first && stage <= first + duration, log);
    assert.ok(check - stage >= 250 && check <= first + duration && check <= total, log);
    const tail = Number(/最後の段階から終了まで: (-?\d+) ms/.exec(log)[1]);
    assert.ok(tail >= 0, log);
    assert.equal(tail, total - check);
  }

  for (const phase of ["起動前", "起動中", "最初の段階の後"]) {
    for (const shift of [-5000, 5000]) {
      test(`${phase}に時計を ${shift} ms 補正しても経過時間を維持する`, (t) => checkClock(t, phase, shift));
    }
  }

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

  test("拡大率 100〜200% で POP-012 の開始位置がヘッダーの内側にある", () => {
    const output = runDrag(`
      foreach ($dpi in 96, 120, 144, 168, 192) {
        $rect = @(-100, 50, (380 * $dpi / 96), (128 * $dpi / 96))
        [KiroscribeWindow]::GrabPoint($rect, 60, 14, $dpi) -join ','
      }
    `, {});
    const points = output.split(/\s+/).map((line) => line.split(",").map(Number));
    assert.equal(points.length, 5);
    for (const [i, [x, y]] of points.entries()) {
      const scale = 1 + i * 0.25;
      const dx = x + 100;
      const dy = y - 50;
      assert.equal(dx, 60 * scale);
      assert.ok(Math.abs(dy - 14 * scale) <= 0.5);
      // styles.css の .popup は枠 1、余白は左 14、右 12、上 10。
      // .popup-header のボタンの高さは 22。
      assert.ok(dx / scale >= 15 && dx / scale < 380 - 13);
      assert.ok(dy / scale >= 11 && dy / scale < 11 + 22);
      // Windows 11 で上に物理 1 ピクセルの枠がある場合。
      assert.ok((dy - 1) / scale >= 11 && (dy - 1) / scale < 11 + 22);
    }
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
function simulateDrag(t, { failRestore, failCleanup, successAfterMs, cleanupMs = 0, stdout = "ok" } = {}) {
  if (!process.env.SystemRoot) {
    process.env.SystemRoot = process.cwd();
    t.after(() => { delete process.env.SystemRoot; });
  }
  const directories = [];
  let now = 0;
  t.mock.method(performance, "now", () => now);
  t.mock.method(process.hrtime, "bigint", () => BigInt(1_000_000 + now) * 1_000_000n);
  const warn = t.mock.method(console, "warn", () => {});
  const remove = fs.rmSync;
  t.after(() => {
    for (const dir of directories) remove(dir, { recursive: true, force: true });
  });
  t.mock.method(fs, "rmSync", (...args) => {
    now += cleanupMs;
    if (failCleanup) throw new Error("EBUSY");
    remove(...args);
  });
  const restore = t.mock.fn();
  const spawn = t.mock.method(childProcess, "spawnSync", (command, args, { env, timeout }) => {
    const dll = env.KIROSCRIBE_INPUT_DLL;
    const state = env.KIROSCRIBE_MOUSE_STATE;
    if (path.basename(command) === "csc.exe") {
      directories.push(path.dirname(dll));
      fs.writeFileSync(dll, "");
      now += 100;
      return { status: 0, stdout: "" };
    }
    assert.equal(command, "powershell.exe");
    assert.equal(env.KIROSCRIBE_PS_START_MS, String(1_000_000 + now));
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
      return { status: 0, stdout, stderr: "60 ms: Add-Type WindowsInput\r\n123 ms: Drag 3/20\r\n14000 ms: PowerShell exit\r\n" };
    }
    fs.writeFileSync(state, "10\n20");
    return { status: null, error: { code: "ETIMEDOUT" }, stderr: "123 ms: Drag 3/20\ndrag error", stdout: "drag output" };
  });
  return { directories, restore, warn, spawn };
}

test("dragWindow はつかむ位置の換算に対象ウィンドウの DPI を渡す", (t) => {
  const { spawn } = simulateDrag(t, { successAfterMs: 14_500, stdout: "null" });
  dragWindow(42, { grabX: 60, grabY: 14 });
  const [, args, { env }] = spawn.mock.calls[1].arguments;
  const script = args.at(-1);
  assert.deepEqual([env.KIROSCRIBE_GRAB_X, env.KIROSCRIBE_GRAB_Y], ["60", "14"]);
  assert.match(script, /\$dpi = \[KiroscribeWindow\]::GetDpiForWindow\(\$target\)/);
  assert.match(script, /\$point = \[KiroscribeWindow\]::GrabPoint\(\$before, \[int\]\$env:KIROSCRIBE_GRAB_X, \[int\]\$env:KIROSCRIBE_GRAB_Y, \$dpi\)/);
  assert.match(script, /\[KiroscribeMouse\]::Drag\(\$point\[0\], \$point\[1\],/);
});

test("時間切れの後に左ボタンとカーソルの復元を呼び、一時フォルダを削除する", (t) => {
  const { directories, restore } = simulateDrag(t);
  assert.throws(() => runDrag("drag", {}), /ETIMEDOUT/);
  assert.equal(restore.mock.callCount(), 1);
  assert.deepEqual(restore.mock.calls[0].arguments, ["10\n20"]);
  assert.equal(directories.length, 1);
  assert.equal(fs.existsSync(directories[0]), false);
});

test("復元と削除が失敗しても、時間切れの段階と両方の出力を残す", (t) => {
  const { warn } = simulateDrag(t, { failRestore: true, failCleanup: true, cleanupMs: 37 });
  assert.throws(() => runDrag("drag", {}), /ETIMEDOUT.*標準エラー（処理の段階を含む）.*123 ms: Drag 3\/20.*drag error.*drag output.*終了コード 1.*restore error.*作業フォルダの削除: 37 ms/s);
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
  assert.match(warn.mock.calls.at(-1).arguments[0], /csc\.exe: 100 ms.*powershell\.exe: 14901 ms.*123 ms: Drag 3\/20/s);
  assert.match(warn.mock.calls.at(-1).arguments[0], /60 ms: Add-Type WindowsInput.*最後の段階から終了まで: 901 ms/s);
  assert.equal(fs.existsSync(directories[0]), false);
});

test("作業フォルダの削除を含めて 15 秒を超えた場合は合計と削除時間を表示する", (t) => {
  const { warn } = simulateDrag(t, { successAfterMs: 14_500, cleanupMs: 501 });
  assert.equal(runDrag("drag", {}), "ok");
  assert.match(warn.mock.calls.at(-1).arguments[0], /ドラッグに 15001 ms.*作業フォルダの削除: 501 ms/s);
});

test("作業フォルダの削除に失敗しても遅延の警告に段階の時間を残す", (t) => {
  const { warn } = simulateDrag(t, { successAfterMs: 15_001, failCleanup: true });
  assert.equal(runDrag("drag", {}), "ok");
  assert.equal(warn.mock.callCount(), 2);
  assert.match(warn.mock.calls[0].arguments[0], /EBUSY/);
  assert.match(warn.mock.calls.at(-1).arguments[0], /ドラッグに 15001 ms.*123 ms: Drag 3\/20/s);
});

test("最終段階の記録が全体の計測値を超えても負の時間を表示しない", (t) => {
  const { warn } = simulateDrag(t, { successAfterMs: 13_000, cleanupMs: 2_500 });
  assert.equal(runDrag("drag", {}), "ok");
  assert.match(warn.mock.calls.at(-1).arguments[0], /最後の段階から終了まで: 0 ms/);
});

test("UI オートメーションの失敗では終了コードを示し、段階の記録には言及しない", (t) => {
  t.mock.method(childProcess, "spawnSync", () => ({ status: 1, stderr: "uia error", stdout: "uia output" }));
  assert.throws(() => visibleWindows(1), (error) => {
    assert.match(error.message, /終了コード 1.*標準エラー\nuia error.*標準出力\nuia output/s);
    assert.doesNotMatch(error.message, /処理の段階/);
    return true;
  });
});

test("ダイアログとトレイの操作が 15 秒を超えて成功したときだけ警告する", (t) => {
  let now = 0;
  let elapsed = 15_000;
  t.mock.method(performance, "now", () => now);
  const warn = t.mock.method(console, "warn", () => {});
  t.mock.method(childProcess, "spawnSync", (command, args, { timeout, env }) => {
    assert.equal(timeout, 60_000);
    now += elapsed;
    return { status: 0, stdout: env.KIROSCRIBE_TRAY_NAME ? '{"count":1}' : "[]" };
  });
  assert.deepEqual(visibleWindows(1), []);
  assert.equal(warn.mock.callCount(), 0);
  elapsed++;
  assert.deepEqual(visibleWindows(1), []);
  assert.deepEqual(trayIcons("Kiroscribe"), { count: 1 });
  assert.deepEqual(openMenu(1), []);
  assert.equal(warn.mock.callCount(), 3);
  assert.match(warn.mock.calls[0].arguments[0], /visibleWindows/);
  assert.match(warn.mock.calls[1].arguments[0], /trayIcons/);
  assert.match(warn.mock.calls[2].arguments[0], /openMenu/);
  for (const call of warn.mock.calls) assert.match(call.arguments[0], /powershell\.exe: 15001 ms/);
});

test("ほかのアプリのメニューは Esc で閉じ、onOtherMenu を呼んだ後に 1 回だけ読み直す", (t) => {
  let events = [];
  let outputs = [];
  t.mock.method(console, "warn", () => {});
  t.mock.method(childProcess, "spawnSync", (command, args) => {
    const escape = args.at(-1).includes("keybd_event(0x1B");
    events.push(escape ? "Esc" : "読み取り");
    return { status: 0, stdout: escape ? "" : outputs.shift() };
  });
  const onOtherMenu = () => events.push("onOtherMenu");
  const expected = ["読み取り", "Esc", "onOtherMenu", "読み取り"];

  outputs = ["other", "other"];
  assert.equal(openMenu(1, { onOtherMenu }), null);
  assert.deepEqual(events, expected);

  events = [];
  outputs = ["other", "[]"];
  assert.deepEqual(openMenu(1, { onOtherMenu }), []);
  assert.deepEqual(events, expected);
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
