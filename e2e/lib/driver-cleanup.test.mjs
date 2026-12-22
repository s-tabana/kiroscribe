import assert from "node:assert/strict";
import childProcess, { spawn, spawnSync } from "node:child_process";
import { EventEmitter, once } from "node:events";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { App, Context, Workspace } from "./app.mjs";
import { cleanupAll, onTestExit } from "./driver-cleanup.mjs";
import { Session } from "./webdriver.mjs";

test("中断後に終了処理を再度呼んでも、登録した処理は1回だけ実行する", (t) => {
  const cleanup = t.mock.fn();
  onTestExit(cleanup);
  cleanupAll();
  cleanupAll();
  assert.equal(cleanup.mock.callCount(), 1);
});

function mockApp(t, failure, probe) {
  // 通常は強制終了後の最後の待機で終了する。
  let checks = 0;
  probe ??= () => {
    if (++checks > 101) throw Object.assign(new Error("終了済み"), { code: "ESRCH" });
    return true;
  };
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "stop-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const workspace = new Workspace(dir);
  fs.writeFileSync(workspace.file("app.pid"), "8202");
  const signals = [];
  const driver = Object.assign(new EventEmitter(), {
    pid: 8201, exitCode: null, signalCode: null,
    kill: () => process.kill(8201, "SIGTERM"),
  });
  t.mock.method(process, "kill", (pid, signal) => {
    if (signal === 0) return probe();
    const target = Math.abs(pid) === driver.pid ? "driver" : "app";
    signals.push([Math.abs(pid), signal]);
    if (failure.includes(target)) throw Object.assign(new Error(`EPERM ${target}`), { code: "EPERM" });
    return true;
  });
  const pid = t.mock.method(workspace, "pid");
  t.after(cleanupAll);
  return {
    workspace,
    driver,
    checkStopped(expected = expectedSignals) {
      assert.deepEqual(signals, expected);
      const reads = pid.mock.callCount();
      cleanupAll();
      assert.equal(pid.mock.callCount(), reads);
      assert.deepEqual(signals, expected);
    },
  };
}

const expectedSignals = [[8201, "SIGTERM"], [8202, "SIGKILL"]];
for (const failure of ["driver", "app", "driver app"]) {
  test(`起動失敗時に理由とログの後に停止エラーを示す（${failure}）`, async (t) => {
    const { workspace, driver, checkStopped } = mockApp(t, failure);
    const spawnDriver = t.mock.method(childProcess, "spawn", () => driver);
    syncBuiltinESMExports();
    t.after(() => {
      spawnDriver.mock.restore();
      syncBuiltinESMExports();
    });
    fs.writeFileSync(workspace.file("app-1.log"), "診断用の末尾");
    t.mock.method(globalThis, "fetch", async () => Response.json({ value: { ready: true } }));
    t.mock.method(Session, "create", async () => { throw new Error("セッションの起動失敗"); });
    await assert.rejects(App.launch(workspace), (error) => {
      for (const target of failure.split(" ")) {
        assert.match(error.message, new RegExp(`セッションの起動失敗[^]*診断用の末尾[^]*EPERM ${target}`));
      }
      return true;
    });
    checkStopped();
  });
}

for (const failure of ["", "driver", "app", "driver app"]) {
  test(`通常終了で残ったアプリを止め、app.pid を削除して停止結果を返す（${failure || "成功"}）`, async (t) => {
    const { workspace, driver, checkStopped } = mockApp(t, failure);
    const app = new App(workspace, driver);
    app.session = { quit: async () => {} };
    const wait = t.mock.method(globalThis, "setTimeout", (resolve) => queueMicrotask(resolve));
    if (failure) {
      await assert.rejects(app.stop(), (error) => {
        for (const target of failure.split(" ")) assert.match(error.message, new RegExp(`EPERM ${target}`));
        return true;
      });
    } else {
      await app.stop();
    }
    checkStopped();
    assert.equal(fs.existsSync(workspace.file("app.pid")), false);
    assert.equal(wait.mock.calls.filter(({ arguments: [, ms] }) => ms === 100).length, 100);
    if (process.platform === "win32") assert.equal(wait.mock.calls.at(-1).arguments[1], 1500);
  });
}

function denyPidRead(t, workspace) {
  const read = fs.readFileSync;
  t.mock.method(fs, "readFileSync", (name, ...args) => {
    if (name === workspace.file("app.pid")) throw Object.assign(new Error("EACCES reading app.pid"), { code: "EACCES" });
    return read(name, ...args);
  });
}

test("起動失敗後も app.pid の読み取り失敗をドライバーの停止エラーと合わせて返す", async (t) => {
  const { workspace, driver, checkStopped } = mockApp(t, "driver");
  const app = new App(workspace, driver);
  denyPidRead(t, workspace);
  const errors = await app.stopProcesses();
  assert.equal(errors.length, 2);
  assert.match(errors[0].message, /EPERM driver/);
  assert.match(errors[1].message, /EACCES reading app\.pid/);
  checkStopped([[8201, "SIGTERM"]]);
});

for (const state of ["不在", "読み取り失敗", "空ファイル"]) {
  test(`通常終了時の app.pid の${state}を区別し、残りの終了処理を実行する`, async (t) => {
    const { workspace, driver, checkStopped } = mockApp(t, "");
    const app = new App(workspace, driver);
    app.session = { quit: t.mock.fn(async () => {}) };
    const wait = t.mock.method(globalThis, "setTimeout", (resolve) => queueMicrotask(resolve));
    const file = workspace.file("app.pid");
    if (state === "不在") {
      fs.rmSync(file);
      await app.stop();
    } else {
      if (state === "空ファイル") fs.writeFileSync(file, "");
      else denyPidRead(t, workspace);
      await assert.rejects(app.stop(), state === "空ファイル" ? /app\.pid のプロセス ID が不正/ : /EACCES reading app\.pid/);
    }
    checkStopped([[8201, "SIGTERM"]]);
    assert.equal(app.session.quit.mock.callCount(), 1);
    assert.equal(fs.existsSync(file), false);
    if (process.platform === "win32") assert.equal(wait.mock.calls.at(-1).arguments[1], 1500);
  });
}

for (const exited of [true, false]) {
  test(`強制終了後の待機上限でアプリが${exited ? "終了していれば成功" : "残っていれば失敗"}する`, async (t) => {
    let waits = 0;
    const { workspace, driver, checkStopped } = mockApp(t, "", () => {
      if (exited && waits === 100) throw Object.assign(new Error("終了済み"), { code: "ESRCH" });
      return true;
    });
    const app = new App(workspace, driver);
    app.session = { quit: async () => {} };
    t.mock.method(globalThis, "setTimeout", (resolve, ms) => {
      if (ms === 100) waits++;
      queueMicrotask(resolve);
    });
    if (exited) await app.stop();
    else await assert.rejects(app.stop(), /強制終了後もアプリの終了を確認できませんでした（PID 8202）/);
    assert.equal(waits, 100);
    checkStopped();
    assert.equal(fs.existsSync(workspace.file("app.pid")), false);
  });
}

test("停止と app.pid の削除が両方失敗しても、終了を待って両方のエラーを返す", async (t) => {
  const { workspace, driver, checkStopped } = mockApp(t, "driver");
  const app = new App(workspace, driver);
  app.session = { quit: async () => {} };
  const wait = t.mock.method(globalThis, "setTimeout", (resolve) => queueMicrotask(resolve));
  const remove = fs.rmSync;
  t.mock.method(fs, "rmSync", (file, options) => {
    if (file === workspace.file("app.pid")) throw Object.assign(new Error("EPERM deleting app.pid"), { code: "EPERM" });
    remove(file, options);
  });
  await assert.rejects(app.stop(), (error) => {
    assert.ok(error instanceof AggregateError, error.message);
    assert.equal(error.errors.length, 2);
    assert.match(error.message, /EPERM driver[^]*EPERM deleting app\.pid/);
    if (process.platform === "win32") assert.equal(wait.mock.calls.at(-1).arguments[1], 1500);
    return true;
  });
  checkStopped();
});

for (const code of ["EPERM", "ESRCH"]) {
  test(`アプリの生存確認で ${code} が発生しても、登録を解除して app.pid を削除する`, async (t) => {
    const probe = t.mock.fn(() => { throw Object.assign(new Error(`${code} probe`), { code }); });
    const { workspace, driver, checkStopped } = mockApp(t, "", probe);
    const app = new App(workspace, driver);
    app.session = { quit: async () => {} };
    const wait = t.mock.method(globalThis, "setTimeout", (resolve) => queueMicrotask(resolve));
    if (code === "ESRCH") await app.stop();
    else await assert.rejects(app.stop(), /生存確認に失敗しました（EPERM probe）/);
    checkStopped([[8201, "SIGTERM"]]);
    assert.equal(probe.mock.callCount(), 3);
    assert.equal(fs.existsSync(workspace.file("app.pid")), false);
    if (process.platform === "win32") assert.equal(wait.mock.calls.at(-1).arguments[1], 1500);
  });
}

test("最初の生存確認だけが失敗してもアプリの停止を続け、失敗を返す", async (t) => {
  const probe = t.mock.fn(() => true);
  probe.mock.mockImplementationOnce(() => { throw Object.assign(new Error("EACCES probe"), { code: "EACCES" }); });
  const { workspace, driver, checkStopped } = mockApp(t, "", probe);
  const app = new App(workspace, driver);
  app.session = { quit: async () => {} };
  t.mock.method(globalThis, "setTimeout", (resolve) => queueMicrotask(resolve));
  await assert.rejects(app.stop(), /EACCES probe/);
  checkStopped();
  assert.equal(fs.existsSync(workspace.file("app.pid")), false);
});

test("ドライバーの kill が error イベントで返す停止失敗を呼び出し元に伝える", (t) => {
  const driver = new EventEmitter();
  driver.once("error", () => {});
  driver.kill = () => driver.emit("error", Object.assign(new Error("EPERM"), { code: "EPERM" }));
  const app = new App({ pid: () => null }, driver);
  t.after(cleanupAll);
  assert.throws(() => app.stopDriver(), /EPERM/);
  assert.equal(driver.listenerCount("error"), 0);
});

test("テスト終了時にアプリの停止に失敗しても、模擬サーバーを停止して失敗を返す", async (t) => {
  const { workspace } = mockApp(t, "");
  const stop = t.mock.fn(async () => { throw new Error("停止失敗"); });
  const server = { stop: t.mock.fn(async () => {}) };
  const context = new Context("終了処理", server, workspace);
  context.app = { stop };
  await assert.rejects(context.dispose(), /停止失敗/);
  assert.equal(stop.mock.callCount(), 1);
  assert.equal(server.stop.mock.callCount(), 1);
  assert.equal(fs.existsSync(workspace.dir), false);
  assert.equal(context.app, null);
});

test("テスト自体の失敗を残し、終了時の停止失敗を追記する", async (t) => {
  const { workspace } = mockApp(t, "");
  const context = new Context("終了処理", { stop: async () => {} }, workspace);
  context.app = { stop: async () => { throw new Error("停止失敗"); } };
  const error = new Error("テスト失敗");
  const stderr = t.mock.method(console, "error", () => {});
  await context.dispose(error);
  assert.deepEqual(stderr.mock.calls[0].arguments, ["停止失敗"]);
  assert.equal(error.message, "テスト失敗\n停止失敗");
});

test("後片付けの前に画面を保存し、本体と後片付けの失敗の理由を両方残す", async (t) => {
  const { workspace } = mockApp(t, "");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "diagnostics-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const context = new Context("後片付け", { requests: [] }, workspace);
  const save = context.saveArtifacts.bind(context);
  context.saveArtifacts = (error) => save(error, dir);
  context.app = {
    mainHandle: "main",
    session: {
      windowHandles: async () => ["main"],
      switchToWindow: async () => {},
      execute: async () => "画面の文字",
      url: async () => "about:blank",
      screenshot: async () => Buffer.from("png"),
      source: async () => "<html></html>",
    },
    stop: async () => {},
  };
  const stderr = t.mock.method(console, "error", () => {});
  const last = t.mock.fn();
  const error = new Error("本体の失敗");
  await assert.rejects(
    context.withCleanup(
      async () => { throw error; },
      [() => context.stop(), () => { throw new Error("後片付けの失敗"); }, last],
    ),
    (thrown) => thrown === error,
  );
  await context.recordFailure(error);

  assert.equal(error.message, "本体の失敗\n後片付けの失敗");
  assert.equal(last.mock.callCount(), 1);
  assert.deepEqual(stderr.mock.calls[0].arguments, ["後片付けの失敗"]);
  const saved = path.join(dir, "後片付け");
  assert.equal(fs.readFileSync(path.join(saved, "main.png"), "utf8"), "png");
  assert.equal(fs.readFileSync(path.join(saved, "main.html"), "utf8"), "<html></html>");
  assert.match(fs.readFileSync(path.join(saved, "error.txt"), "utf8"), /本体の失敗[^]*後片付けの失敗\n$/);
});

test("本体が成功して後片付けが失敗したときは、残りの後片付けを行ってから失敗を返す", async (t) => {
  const { workspace } = mockApp(t, "");
  const context = new Context("後片付け", { requests: [] }, workspace);
  const last = t.mock.fn();
  await assert.rejects(
    context.withCleanup(async () => {}, [() => { throw new Error("後片付けの失敗"); }, last]),
    /^Error: 後片付けの失敗$/,
  );
  assert.equal(last.mock.callCount(), 1);
  assert.equal(context.errorFile, undefined);
});

function checkDiagnostics(t, failCopy) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "diagnostics-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const env = { ...process.env, DIAGNOSTICS_DIR: dir, FAIL_COPY: String(failCopy) };
  delete env.NODE_TEST_CONTEXT;
  const result = spawnSync(process.execPath, ["--input-type=module", "--test-reporter=spec", "-e", `
    import fs from "node:fs";
    import { test } from "./app.mjs";
    test("診断の保存", async (context) => {
      if (process.env.FAIL_COPY === "true") {
        fs.writeFileSync(context.work.file("app-1.log"), "診断用ログ");
        const copy = fs.copyFileSync;
        fs.copyFileSync = (file, ...args) => {
          if (file === context.work.file("app-1.log")) throw new Error("EPERM copying log");
          return copy(file, ...args);
        };
      }
      const save = context.saveArtifacts.bind(context);
      context.saveArtifacts = (error) => save(error, process.env.DIAGNOSTICS_DIR);
      context.app = { stop: async () => { throw new Error("STOP_ERROR"); } };
      throw new Error("SCENARIO_ERROR");
    });
  `], { cwd: import.meta.dirname, env, encoding: "utf8", timeout: 10_000 });
  assert.equal(result.status, 1, result.stderr);
  assert.match(result.stderr, /SCENARIO_ERROR[^]*STOP_ERROR/);
  if (failCopy) assert.match(result.stderr, /EPERM copying log/);
  else assert.doesNotMatch(result.stderr, /診断を保存できませんでした/);
  assert.match(result.stdout, /SCENARIO_ERROR/);
  assert.match(fs.readFileSync(path.join(dir, "診断の保存", "error.txt"), "utf8"), /SCENARIO_ERROR\n +at [^]*STOP_ERROR\n$/);
}

test("テスト本体と停止の失敗を標準エラーと error.txt の両方に残す", (t) => checkDiagnostics(t, false));

test("ログのコピーだけが失敗しても error.txt に停止エラーを追記する", (t) => checkDiagnostics(t, true));

function alive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    return !/^State:\s+Z/m.test(fs.readFileSync(`/proc/${pid}/status`, "utf8"));
  } catch (error) {
    if (error.code !== "ENOENT" && error.code !== "ESRCH") throw error;
    return false;
  }
}

function killRemaining(pid) {
  if (!alive(pid)) return;
  try {
    process.kill(pid, "SIGKILL");
  } catch (error) {
    if (error.code !== "ESRCH") throw error;
  }
}

async function stopped(pids) {
  // 終了中に /proc の状態が変わるので、連続する2回の読み取りで停止を確かめる。
  let remaining = pids.filter(alive);
  let previous;
  for (let i = 0; i < 50; i++) {
    await delay(20);
    previous = remaining;
    remaining = pids.filter(alive);
    if (!previous.length && !remaining.length) break;
  }
  assert.deepEqual(previous, []);
  assert.deepEqual(remaining, []);
}

async function launch(t, options = {}, args = []) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "drivers-"));
  const file = path.join(dir, "pids");
  const marker = path.join(dir, options.FAIL_AT ? "failed" : "ready");
  const env = { ...process.env, DRIVER_DIR: dir, ...options };
  delete env.NODE_TEST_CONTEXT;
  const runner = spawn(process.execPath, [...args, path.join(import.meta.dirname, "fixtures/launch-drivers.mjs")], {
    env,
    stdio: ["ignore", "ignore", "inherit"],
  });
  const exit = once(runner, "exit");
  const pids = () => fs.existsSync(file) ? fs.readFileSync(file, "utf8").trim().split(/\s+/).map(Number) : [];
  const testPid = () => Number(fs.readFileSync(marker, "utf8"));
  t.after(() => {
    if (args.length && fs.existsSync(marker)) killRemaining(testPid());
    runner.kill("SIGKILL");
    for (const pid of pids()) killRemaining(pid);
    fs.rmSync(dir, { recursive: true, force: true });
  });
  for (let i = 0; i < 500 && !fs.existsSync(marker) && runner.exitCode === null && !runner.signalCode; i++) await delay(20);
  assert.ok(fs.existsSync(marker));
  const tray = !options.STOP_DRIVERS && options.FAIL_AT !== "session";
  assert.equal(pids().length, (options.FAIL_AT ? 2 : 4) + Number(tray));
  const order = () => fs.readFileSync(path.join(dir, "order"), "utf8").trim().split("\n").map(Number);
  return { runner, exit, order, pids: pids(), testPid: testPid() };
}

if (process.platform === "linux") {
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    test(`${signal} で両方のドライバーと子を止め、同じ信号で終了する`, async (t) => {
      const { runner, exit, pids, order } = await launch(t);
      assert.ok(pids.every(alive));
      runner.kill(signal);
      assert.deepEqual(await exit, [null, signal]);
      assert.deepEqual(order().slice(0, 2), [-pids[1], pids[0]]);
      await stopped(pids);
    });
  }

  for (const action of ['throw new Error("停止失敗")', 'process.kill(process.pid, "SIGINT")']) {
    test(`後片づけ中に ${action} が発生しても後続を1回だけ実行する`, () => {
      const result = spawnSync(process.execPath, ["--input-type=module", "-e", `
        import { onTestExit } from "./driver-cleanup.mjs";
        onTestExit(() => { console.log(1); ${action}; });
        onTestExit(() => console.log(2));
        setInterval(() => {}, 1000);
        process.kill(process.pid, "SIGINT");
      `], { cwd: import.meta.dirname, timeout: 5000, encoding: "utf8" });
      assert.equal(result.signal, "SIGINT");
      assert.equal(result.stdout, "1\n2\n");
    });
  }

  test("非同期の終了処理が応答しない場合も1.5秒の期限で最初の信号を送り直す", () => {
    const result = spawnSync(process.execPath, ["--input-type=module", "-e", `
      import { onTestExit } from "./driver-cleanup.mjs";
      globalThis.setTimeout = (resolve, ms) => {
        console.log(ms);
        return setImmediate(resolve);
      };
      onTestExit(() => {
        process.kill(process.pid, "SIGTERM");
        return new Promise(() => {});
      });
      setInterval(() => {}, 1000);
      process.kill(process.pid, "SIGINT");
    `], { cwd: import.meta.dirname, timeout: 5000, killSignal: "SIGKILL", encoding: "utf8" });
    assert.equal(result.signal, "SIGINT");
    assert.equal(result.stdout, "1500\n");
  });

  test("通常の停止でドライバーと子を止める", async (t) => {
    const { exit, pids, order } = await launch(t, { STOP_DRIVERS: "1" });
    assert.deepEqual(await exit, [0, null]);
    assert.deepEqual(order(), [-pids[0], -pids[2]]);
    await stopped(pids);
  });

  test("exit の処理は終了コードを維持し、残ったドライバーと子を止める", async (t) => {
    const { exit, pids } = await launch(t, { EXIT_CODE: "7" });
    assert.deepEqual(await exit, [7, null]);
    await stopped(pids);
  });

  for (const stage of ["session", "window", "elements"]) {
    test(`/${stage} で起動に失敗した時点でドライバーと子を止める`, async (t) => {
      const { pids, order } = await launch(t, { FAIL_AT: stage });
      assert.deepEqual(order(), stage === "session" ? [-pids[0]] : [-pids[1], pids[0]]);
      await stopped(pids);
    });
  }

  test("node --test の本体だけが SIGHUP で終了しても子とドライバーを止める", async (t) => {
    const { runner, exit, pids, testPid } = await launch(t, {}, ["--test"]);
    runner.kill("SIGHUP");
    assert.deepEqual(await exit, [null, "SIGHUP"]);
    await stopped([testPid, ...pids]);
  });
}
