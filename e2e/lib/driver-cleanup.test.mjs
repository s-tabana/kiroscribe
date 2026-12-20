import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";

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
