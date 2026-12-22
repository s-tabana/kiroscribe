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

async function listen(t, handler, host = "127.0.0.1") {
  const server = http.createServer((req, res) => {
    if (req.method !== "GET" || req.url !== "/status") {
      res.writeHead(404).end();
      return;
    }
    handler(req, res);
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, host, resolve);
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

function checkTiming(t, message) {
  const timing = /待ち受けの取得時間は[\d.]+ミリ秒/.exec(message);
  assert.ok(timing, message);
  t.diagnostic(timing[0]);
}

async function listenDualStack(t, ci = process.env.CI) {
  const handler = (_, res) => res.end("ok");
  try {
    return await listen(t, handler, "::");
  } catch (error) {
    if (ci || !["EAFNOSUPPORT", "EADDRNOTAVAIL", "EPROTONOSUPPORT"].includes(error.code)) throw error;
    // IPv6 の行の選択は、両 OS の一覧を模擬したテストでも確認する。
    return listen(t, handler);
  }
}

test("IPv6 の全アドレスで IPv4 の接続を受けるプロセスの番号と名前を示す", async (t) => {
  const port = await listenDualStack(t);
  const response = await fetch(`http://127.0.0.1:${port}/status`);
  assert.equal(await response.text(), "ok");
  const { message } = driverState(driverProcess(), "tauri-driver", port);
  assert.ok(message.includes(listening()), message);
  checkTiming(t, message);
});

test("IPv6 非対応時だけ手元で IPv4 に接続し、CI とほかの起動エラーは失敗を返す", async (t) => {
  const listen = http.Server.prototype.listen;
  let code = "EAFNOSUPPORT";
  t.mock.method(http.Server.prototype, "listen", function (port, host, ready) {
    if (host === "::") return this.emit("error", Object.assign(new Error(), { code }));
    return listen.call(this, port, host, ready);
  });
  await assert.rejects(listenDualStack(t, true), { code });
  const port = await listenDualStack(t, false);
  const response = await fetch(`http://127.0.0.1:${port}/status`);
  assert.equal(await response.text(), "ok");
  const { message } = driverState(driverProcess(), "tauri-driver", port);
  assert.ok(message.includes(listening()), message);
  checkTiming(t, message);
  code = "EADDRINUSE";
  await assert.rejects(listenDualStack(t, false), { code });
});

test("準備中のままなら、転送先で待ち受けるプロセスの番号と名前を示す", async (t) => {
  const driver = driverProcess();
  let ready = true;
  const port = await listen(t, (_, res) => res.end(JSON.stringify({ value: { ready } })));
  // 子プロセスの代わりに、親自身が2つ目のポートを使う。
  const nativePort = await listen(t, (_, res) => res.end());
  await waitForServer(driver, "geckodriver", port);
  ready = false;
  await assert.rejects(waitForServer(driver, "tauri-driver", port, { nativePort, timeout: 300 }), (error) => {
    checkTiming(t, error.message);
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は実行中、${listening()}`), error.message);
    assert.match(error.message, new RegExp(`(WebKitWebDriver|msedgedriver)（ポート ${nativePort}）は${listening()}`), error.message);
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
    checkTiming(t, error.message);
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は実行中、${listening()}`), error.message);
    assert.ok(error.message.includes(`（ポート ${nativePort}）は${listening()}`), error.message);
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
    checkTiming(t, error.message);
    assert.ok(error.message.includes(`tauri-driver（ポート ${port}）は停止中、${listening()}`), error.message);
    assert.ok(error.message.includes(`（ポート ${nativePort}）は${listening()}`), error.message);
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

function mockWindowsCommands(t) {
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
  return command;
}

test("Windows では IPv4 の接続を受ける IPv6 の待ち受けを示し、127.0.0.1 を優先する", (t) => {
  const command = mockWindowsCommands(t);
  const rows = [
    "TCP [::]:32001 [::]:0 LISTENING 8002",
    "TCP [::ffff:127.0.0.1]:32002 [::]:0 LISTENING 8003",
    "TCP [::1]:32003 [::]:0 LISTENING 8002",
  ];
  command.mock.mockImplementation((program) => program === "netstat.exe" ? rows.join("\r\n") : [
    '"local.exe","8001","Console"',
    '"shared.exe","8002","Console"',
    '"mapped.exe","8003","Console"',
    '"other, service.EXE","8004","Console"',
  ].join("\r\n"));
  const state = (port) => driverState(driverProcess(), "tauri-driver", port).message;
  assert.match(state(32001), /PID 8002、shared）.*IPv4 の接続を受けるかは確認不可/);
  assert.deepEqual(command.mock.calls[0].arguments.slice(0, 2), ["netstat.exe", ["-ano"]]);
  assert.deepEqual(command.mock.calls[1].arguments.slice(0, 2), ["tasklist.exe", ["/fo", "csv", "/nh"]]);
  assert.match(state(32002), /PID 8003、mapped）/);
  assert.match(state(32003), /待ち受けなし/);
  rows.push("TCP 0.0.0.0:32001 0.0.0.0:0 LISTENING 8004");
  assert.match(state(32001), /PID 8004、other, service）/);
  rows.reverse();
  assert.match(state(32001), /PID 8004、other, service）/);
  assert.doesNotMatch(state(32001), /確認不可/);
  rows.unshift("TCP 127.0.0.1:32001 0.0.0.0:0 LISTENING 8001");
  assert.match(state(32001), /PID 8001、local）/);
  rows.reverse();
  assert.match(state(32001), /PID 8001、local）/);
});

test("Windows の日本語名をコードページに合わせて復号し、確認できない場合も PID を残す", (t) => {
  const command = mockWindowsCommands(t);
  // 「会議録音」の CP932 のバイト列。
  const cp932 = Buffer.from("89ef8b63985e89b9", "hex");
  let name = cp932;
  let page = "932";
  command.mock.mockImplementation((program) => {
    if (program === "netstat.exe") return [
      "TCP [::]:32000 [::]:0 LISTENING 8400",
      "TCP [::]:32001 [::]:0 LISTENING 8600",
    ].join("\r\n");
    if (program === "chcp.com") return Buffer.from(`Active code page: ${page}\r\n`);
    return Buffer.concat([Buffer.from('"'), name, Buffer.from('.EXE","8400","1"\r\n"node.exe","8600","1"')]);
  });
  const state = () => driverState(driverProcess(), "tauri-driver", 32000, 32001).message;
  assert.match(state(), /PID 8400、会議録音）[^]*PID 8600、node）/);
  assert.equal(command.mock.calls[1].arguments[2].encoding, undefined);
  assert.deepEqual(command.mock.calls[2].arguments.slice(0, 2), ["chcp.com", []]);
  page = "65001";
  assert.match(state(), /PID 8400、名前は確認不可）/);
  name = Buffer.from("会議録音");
  assert.match(state(), /PID 8400、会議録音）/);
  page = "";
  assert.match(state(), /PID 8400、名前は確認不可）[^]*PID 8600、node）/);
});

test("Windows では起動失敗時にだけ待ち受けを調べ、取得失敗の理由を示す", async (t) => {
  const command = mockWindowsCommands(t);
  const driver = driverProcess();
  const port = await listen(t, (_, res) => res.end('{"value":{"ready":true}}'));
  await waitForServer(driver, "tauri-driver", port, { nativePort: 31002 });
  assert.equal(command.mock.callCount(), 0);
  const pending = await listen(t, (_, res) => res.end('{"value":{"ready":false}}'));
  await assert.rejects(waitForServer(driver, "tauri-driver", pending, { nativePort: 31002, timeout: 100 }), /確認不可（ETIMEDOUT）/);
  assert.equal(command.mock.callCount(), 1);
  const [program, args, options] = command.mock.calls[0].arguments;
  assert.equal(program, "netstat.exe");
  assert.deepEqual(args, ["-ano"]);
  assert.equal(options.timeout, 2000);
  command.mock.mockImplementation((program) => program === "tasklist.exe" ? '"other service.exe","7002","Console"' : [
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

test("Windows の一覧取得には合計2秒の上限を設ける", (t) => {
  const command = mockWindowsCommands(t);
  let now = 0;
  let elapsed = 750;
  t.mock.method(performance, "now", () => now);
  command.mock.mockImplementation((program) => {
    if (program === "tasklist.exe") return '"node.exe","7002","Console"';
    now += elapsed;
    return "TCP 0.0.0.0:31002 0.0.0.0:0 LISTENING 7002";
  });
  const state = () => driverState(driverProcess(), "tauri-driver", 31002).message;
  assert.match(state(), /PID 7002、node/);
  assert.equal(command.mock.calls[1].arguments[2].timeout, 1250);
  command.mock.mockImplementation((program) => {
    now += elapsed;
    if (program === "netstat.exe") return "TCP [::]:31002 [::]:0 LISTENING 7002";
    if (program === "tasklist.exe") return Buffer.from('"録音.exe","7002","1"');
    return Buffer.from("65001");
  });
  assert.match(state(), /PID 7002、録音）/);
  assert.equal(command.mock.calls[4].arguments[2].timeout, 500);
  elapsed = 1000;
  assert.match(state(), /PID 7002、名前は確認不可）/);
  assert.equal(command.mock.callCount(), 7);
  elapsed = 2000;
  assert.match(state(), /PID 7002、名前は確認不可（ETIMEDOUT）/);
  assert.equal(command.mock.callCount(), 8);
});

if (process.platform === "linux") {
  test("tcp6 がなくても IPv4 の待ち受けを示す", async (t) => {
    const port = await listen(t, (_, res) => res.end());
    const read = fs.readFileSync;
    t.mock.method(fs, "readFileSync", (file, ...args) => {
      if (file === "/proc/net/tcp6") throw Object.assign(new Error(), { code: "ENOENT" });
      return read(file, ...args);
    });
    assert.ok(driverState(driverProcess(), "tauri-driver", port).message.includes(listening()));
  });

  test("Linux では IPv4 に対応する IPv6 アドレスを検出し、127.0.0.1 を優先する", (t) => {
    const tables = {
      "/proc/net/tcp": "0: 0100007F:7D01 00000000:0000 0A 0 0 0 0 0 81",
      "/proc/net/tcp6": [
        "0: 00000000000000000000000000000000:7D01 0:0 0A 0 0 0 0 0 82",
        "1: 0000000000000000FFFF00000100007F:7D02 0:0 0A 0 0 0 0 0 83",
        "2: 00000000000000000000000001000000:7D03 0:0 0A 0 0 0 0 0 82",
      ].join("\n"),
    };
    t.mock.method(fs, "readFileSync", (file) => tables[file] ?? "sample");
    t.mock.method(fs, "readdirSync", (dir) => dir === "/proc" ? ["81", "82", "83"] : ["1"]);
    t.mock.method(fs, "readlinkSync", (file) => `socket:[${file.split("/")[2]}]`);
    const state = (port) => driverState(driverProcess(), "tauri-driver", port).message;
    assert.match(state(32001), /PID 81、sample/);
    tables["/proc/net/tcp"] = "0: 00000000:7D01 00000000:0000 0A 0 0 0 0 0 81";
    assert.match(state(32001), /PID 81、sample/);
    assert.doesNotMatch(state(32001), /確認不可/);
    tables["/proc/net/tcp"] = "";
    assert.match(state(32001), /PID 82、sample.*IPv4 の接続を受けるかは確認不可/);
    assert.match(state(32002), /PID 83、sample/);
    assert.match(state(32003), /待ち受けなし/);
  });

  test("待ち受けていない TCP 接続を競合とみなさない", (t) => {
    const read = fs.readFileSync;
    t.mock.method(fs, "readFileSync", (file, ...args) => {
      if (file === "/proc/net/tcp") return "0: 0100007F:7919 0100007F:791A 01 0 0 0 0 0 42";
      if (file === "/proc/net/tcp6") return "";
      return read(file, ...args);
    });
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
