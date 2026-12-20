import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { EventEmitter, once } from "node:events";
import fs from "node:fs";
import http from "node:http";
import { syncBuiltinESMExports } from "node:module";
import net from "node:net";
import path from "node:path";
import os from "node:os";
import { test } from "node:test";
import { App } from "./app.mjs";
import { driverState, freePorts } from "./driver-ports.mjs";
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
  const close = t.mock.method(fs, "closeSync");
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
  const [, args, options] = spawn.mock.calls[0].arguments;
  assert.ok(close.mock.calls.some(({ arguments: [fd] }) => fd === options.stdio[1]));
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
  const server = http.createServer((req, res) => {
    if (req.method !== "GET" || req.url !== "/status") {
      res.writeHead(404).end();
      return;
    }
    handler(req, res);
  });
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

function listening(pid = process.pid) {
  const name = process.platform === "win32" ? "node" : fs.readFileSync(`/proc/${pid}/comm`, "utf8").trim();
  return `待ち受け中（PID ${pid}、${name}）`;
}

test("準備中のままなら、転送先で待ち受けるプロセスの番号と名前を示す", async (t) => {
  const driver = driverProcess();
  let ready = true;
  const port = await listen(t, (_, res) => res.end(JSON.stringify({ value: { ready } })));
  // 子プロセスの代わりに、親自身が2つ目のポートを使う。
  const nativePort = await listen(t, (_, res) => res.end());
  await waitForServer(driver, "geckodriver", port);
  ready = false;
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort, timeout: 300 }), (error) => {
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は実行中、${listening()}`));
    assert.match(error.message, new RegExp(`(WebKitWebDriver|msedgedriver)（ポート ${nativePort}）は${listening()}`));
    return true;
  });
});

test("準備ができていない WebDriver の応答を起動成功と扱わない", async (t) => {
  const driver = driverProcess();
  const port = await listen(t, (_, res) => res.end(JSON.stringify({ value: { ready: false } })));
  await assert.rejects(waitForServer(driver, "geckodriver", port, { timeout: 300 }), /準備完了を返しません/);
});

test("応答がないときは通信を打ち切り、両方のポートと待ち受けの状態を示す", { timeout: 10_000 }, async (t) => {
  const driver = driverProcess();
  const port = await listen(t, () => {});
  const nativePort = await listen(t, () => {});
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort, timeout: 20 }), (error) => {
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は実行中、${listening()}`));
    assert.ok(error.message.includes(`（ポート ${nativePort}）は${listening()}`));
    return true;
  });
  assert.equal(driver.listenerCount("exit"), 0);
  assert.equal(driver.listenerCount("error"), 0);
});

test("tauri-driver が終了したら応答待ちを中止し、両方のポートを示す", { timeout: 10_000 }, async (t) => {
  const driver = driverProcess();
  const port = await listen(t, () => {
    driver.exitCode = 1;
    driver.emit("exit", 1);
  });
  const nativePort = await listen(t, () => {});
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort }), (error) => {
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は停止中、${listening()}`));
    assert.ok(error.message.includes(`（ポート ${nativePort}）は${listening()}`));
    return true;
  });
});

test("ドライバーの起動エラーで応答待ちを中止する", { timeout: 10_000 }, async (t) => {
  const driver = driverProcess();
  driver.on("error", () => {});
  const port = await listen(t, () => driver.emit("error", new Error("起動失敗")));
  await assert.rejects(waitForServer(driver, "geckodriver", port), /起動失敗/);
});

test("接続拒否の後に100ミリ秒待ち、待ち受けが始まれば成功する", async (t) => {
  const [port] = await freePorts(1);
  const server = http.createServer((_, res) => res.end('{"value":{"ready":true}}'));
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const request = globalThis.fetch;
  let refused;
  let interval;
  t.mock.method(globalThis, "fetch", async (...args) => {
    if (refused) {
      interval ??= performance.now() - refused;
      return request(...args);
    }
    try {
      return await request(...args);
    } catch (error) {
      assert.equal(error.cause.code, "ECONNREFUSED");
      refused = performance.now();
      server.listen(port, "127.0.0.1");
      throw error;
    }
  });
  await waitForServer(driverProcess(), "geckodriver", port);
  assert.ok(interval >= 95);
});

for (const problem of ["本文の途中で切断", "HTTP 201", "HTTP 302", "ready: 1", "HTTP 503", "準備中"]) {
  test(`${problem} の後に HTTP 200 で準備完了になれば成功する`, async (t) => {
    const request = t.mock.method(globalThis, "fetch");
    let count = 0;
    const port = await listen(t, (_, res) => {
      if (++count === 1) {
        if (problem === "本文の途中で切断") {
          res.writeHead(200, { "Content-Length": "100" });
          res.write("{", () => res.destroy());
          return;
        }
        if (problem === "HTTP 302") return res.writeHead(302, { Location: "/status" }).end();
        if (problem === "ready: 1") return res.end('{"value":{"ready":1}}');
        if (problem === "準備中") return res.end('{"value":{"ready":false}}');
        res.statusCode = Number(problem.split(" ")[1]);
      }
      res.end('{"value":{"ready":true}}');
    });
    await waitForServer(driverProcess(), "geckodriver", port);
    assert.equal(request.mock.callCount(), 2);
    assert.equal(count, 2);
  });
}

test("時間切れのときは最後の通信エラーを示す", async (t) => {
  let calls = 0;
  t.mock.method(globalThis, "fetch", async () => {
    throw new Error("接続失敗" + ++calls);
  });
  await assert.rejects(waitForServer(driverProcess(), "geckodriver", 31001, { timeout: 300 }), (error) => {
    assert.ok(calls >= 2);
    assert.match(error.message, /時間切れ/);
    assert.ok(error.message.includes("接続失敗" + calls));
    return true;
  });
});

test("Windows では起動失敗時にだけ待ち受けを調べ、取得失敗の理由を示す", async (t) => {
  const platform = Object.getOwnPropertyDescriptor(process, "platform");
  Object.defineProperty(process, "platform", { value: "win32" });
  const command = t.mock.method(childProcess, "execFileSync", () => {
    throw Object.assign(new Error(), { code: "ETIMEDOUT" });
  });
  syncBuiltinESMExports();
  t.after(() => {
    Object.defineProperty(process, "platform", platform);
    command.mock.restore();
    syncBuiltinESMExports();
  });
  const driver = driverProcess();
  const port = await listen(t, (_, res) => res.end('{"value":{"ready":true}}'));
  await waitForServer(driver, "tauri-driver", port, { nativePort: 31002 });
  assert.equal(command.mock.callCount(), 0);
  const pending = await listen(t, (_, res) => res.end('{"value":{"ready":false}}'));
  await assert.rejects(waitForServer(driver, "tauri-driver", pending, { nativePort: 31002, timeout: 100 }), /確認不可（ETIMEDOUT）/);
  assert.equal(command.mock.callCount(), 1);
  const [program, args, options] = command.mock.calls[0].arguments;
  assert.equal(program, "powershell");
  assert.match(args.at(-1), /netstat\.exe[^]*Get-Process[^]*ProcessName/);
  assert.equal(options.timeout, 2000);
  command.mock.mockImplementation(() => [
    "7002 other service",
    "TCP 0.0.0.0:31002 0.0.0.0:0 LISTENING 7002",
    "TCP 127.0.0.1:31001 127.0.0.1:31003 ESTABLISHED 7001",
  ].join("\r\n"));
  const message = driverState(driver, "tauri-driver", 31001, 31002).message;
  assert.match(message, /実行中、待ち受けなし/);
  assert.match(message, /msedgedriver（ポート 31002）は待ち受け中（PID 7002、other service）/);
  driver.exitCode = 1;
  command.mock.mockImplementation(() => "TCP 0.0.0.0:31002 0.0.0.0:0 LISTENING 7002");
  assert.match(driverState(driver, "tauri-driver", 31001, 31002).message, /待ち受け中（プロセスは確認不可）/);
  command.mock.mockImplementation(() => { throw { status: null, signal: "SIGTERM" }; });
  assert.match(driverState(driver, "tauri-driver", 31001).message, /確認不可（SIGTERM）/);
});

if (process.platform === "linux") {
  test("待ち受けていない TCP 接続を競合とみなさない", (t) => {
    const read = fs.readFileSync;
    t.mock.method(fs, "readFileSync", (file, ...args) => file === "/proc/net/tcp"
      ? "0: 0100007F:7919 0100007F:791A 01 0 0 0 0 0 42"
      : read(file, ...args));
    assert.match(driverState(driverProcess(), "geckodriver", 31001).message, /待ち受けなし/);
  });

  for (const wrapper of [true, false]) {
    const parent = wrapper ? "起動用スクリプト" : "tauri-driver";
    test(`${parent} の異常終了後も転送先のプロセスを示す`, async (t) => {
      const binary = path.join(import.meta.dirname, "fixtures/mock-driver.mjs");
      const driver = wrapper
        ? childProcess.spawn("sh", ["-c", '"$1" & wait', "sh", binary], { detached: true })
        : childProcess.spawn(binary, [], { detached: true });
      t.after(() => {
        try {
          process.kill(-driver.pid, "SIGKILL");
        } catch (error) {
          if (error.code !== "ESRCH") throw error;
        }
      });
      const [data] = await once(driver.stdout, "data");
      const { port, nativePort, pid, nativePid } = JSON.parse(data);
      await waitForServer(driver, "tauri-driver", port, { nativePort });
      const state = () => driverState(driver, "tauri-driver", port, nativePort).message;
      const front = listening(pid);
      const native = `WebKitWebDriver（ポート ${nativePort}）は${listening(nativePid)}`;
      assert.ok(state().includes(`実行中、${front}。\n${native}`));
      driver.kill("SIGKILL");
      await once(driver, "exit");
      assert.ok(state().includes(`停止中、${wrapper ? front : "待ち受けなし"}。\n${native}`));
    });
  }

  test("全アドレスでの待ち受けを検出し、読めないプロセスだけを除く", (t) => {
    const fail = (code) => { throw Object.assign(new Error(), { code }); };
    t.mock.method(fs, "readdirSync", (dir) => {
      if (dir === "/proc") return ["10", "11", "12", "13"];
      if (dir === "/proc/10/fd") fail("ESRCH");
      if (dir === "/proc/11/fd") fail("EACCES");
      return ["1", "2"];
    });
    t.mock.method(fs, "readlinkSync", (file) => {
      if (file.endsWith("/1")) fail("ENOENT");
      return file.startsWith("/proc/12/") ? "socket:[42]" : "socket:[43]";
    });
    t.mock.method(fs, "readFileSync", (file) => {
      if (file === "/proc/net/tcp") return [
        "0: 00000000:7919 00000000:0000 0A 0 0 0 0 0 42",
        "1: 0100007F:791A 00000000:0000 0A 0 0 0 0 0 43",
      ].join("\n");
      if (file === "/proc/12/comm") fail("ESRCH");
      return "sample\n";
    });
    const { message } = driverState(driverProcess(), "tauri-driver", 31001, 31002);
    assert.match(message, /31001）は実行中、待ち受け中（プロセスは確認不可）/);
    assert.match(message, /31002）は待ち受け中（PID 13、sample）/);
  });
}
