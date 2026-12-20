import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { EventEmitter } from "node:events";
import http from "node:http";
import { syncBuiltinESMExports } from "node:module";
import net from "node:net";
import os from "node:os";
import { test } from "node:test";
import { App } from "./app.mjs";
import { waitForServer } from "./webdriver.mjs";

// 解放した番号を次の listen ですぐに再利用する OS を模擬する。
function simulatePorts(t, failAt) {
  const held = new Set();
  t.mock.method(net, "createServer", () => {
    const server = new EventEmitter();
    const port = held.has(31001) ? 31002 : 31001;
    server.listen = (_, host, ready) => {
      if (port === failAt) return server.emit("error", new Error("確保失敗"));
      held.add(port);
      ready();
    };
    server.address = () => ({ port });
    server.close = (done) => {
      held.delete(port);
      done();
    };
    return server;
  });
  return held;
}

test("App.launch は tauri-driver とネイティブドライバーに異なるポートを渡す", async (t) => {
  const held = simulatePorts(t);
  const spawn = t.mock.method(childProcess, "spawn", () => {
    assert.equal(held.size, 0);
    throw new Error("起動引数を取得");
  });
  syncBuiltinESMExports();
  t.after(() => {
    spawn.mock.restore();
    syncBuiltinESMExports();
  });
  await assert.rejects(App.launch({ file: () => os.devNull }), /起動引数を取得/);
  assert.equal(spawn.mock.callCount(), 1);
  const args = spawn.mock.calls[0].arguments[1];
  assert.deepEqual(args.slice(0, 4), ["--port", "31001", "--native-port", "31002"]);
});

test("2つ目のポートを確保できなくても、最初のポートを解放する", async (t) => {
  const held = simulatePorts(t, 31002);
  await assert.rejects(App.launch({}), /確保失敗/);
  assert.equal(held.size, 0);
});

function driverProcess() {
  return Object.assign(new EventEmitter(), { pid: process.pid, exitCode: null, signalCode: null });
}

async function listen(t, handler) {
  const server = http.createServer(handler);
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  t.after(() => {
    server.closeAllConnections();
    return new Promise((resolve) => server.close(resolve));
  });
  return server.address().port;
}

test("別のプロセスがネイティブ用のポートを使用中なら、準備完了の応答でも失敗する", async (t) => {
  const driver = driverProcess();
  const port = await listen(t, (_, res) => res.end(JSON.stringify({ value: { ready: true } })));
  // 子プロセスの代わりに、親自身が2つ目のポートを使う。
  const nativePort = await listen(t, (_, res) => res.end());
  await waitForServer(driver, "geckodriver", port);
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort }), (error) => {
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は実行中、待ち受け中`));
    assert.match(error.message, new RegExp(`(WebKitWebDriver|msedgedriver)（ポート ${nativePort}）は別のプロセスが使用中`));
    return true;
  });
});

test("準備ができていない WebDriver の応答を起動成功と扱わない", async (t) => {
  const driver = driverProcess();
  const port = await listen(t, (_, res) => res.end(JSON.stringify({ value: { ready: false } })));
  await assert.rejects(waitForServer(driver, "geckodriver", port), /準備完了を返しません/);
});

test("応答がないときは通信を打ち切り、両方のポートと待ち受けの状態を示す", { timeout: 10_000 }, async (t) => {
  const driver = driverProcess();
  const port = await listen(t, () => {});
  const nativePort = await listen(t, () => {});
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort, timeout: 20 }), (error) => {
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は実行中、待ち受け中`));
    assert.ok(error.message.includes(`（ポート ${nativePort}）は別のプロセスが使用中`));
    return true;
  });
  assert.equal(driver.listenerCount("exit"), 0);
  assert.equal(driver.listenerCount("error"), 0);
});

test("tauri-driver が終了したら応答待ちを中止し、両方のポートを示す", async (t) => {
  const driver = driverProcess();
  const port = await listen(t, () => {
    driver.exitCode = 1;
    driver.emit("exit", 1);
  });
  const nativePort = await listen(t, () => {});
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort }), (error) => {
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は停止中、別のプロセスが使用中`));
    assert.ok(error.message.includes(`（ポート ${nativePort}）は別のプロセスが使用中`));
    return true;
  });
});
