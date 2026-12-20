import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import net from "node:net";
import { test } from "node:test";
import { driverPorts } from "./app.mjs";

// 解放したポートをすぐに再利用する場合を再現する。
function mockPorts(t, failSecond = false) {
  const reserved = new Set();
  t.mock.method(net, "createServer", () => {
    const server = new EventEmitter();
    let port;
    server.listen = (_port, _host, ready) => {
      if (failSecond && reserved.size === 1) {
        server.emit("error", new Error("ポートを確保できません"));
        return;
      }
      port = reserved.has(41000) ? 41001 : 41000;
      reserved.add(port);
      ready();
    };
    server.address = () => ({ port });
    server.close = (done) => {
      reserved.delete(port);
      done();
    };
    return server;
  });
  return reserved;
}

test("中継用とネイティブのドライバーに別々のポートを割り当てる", async (t) => {
  const reserved = mockPorts(t);
  const [port, nativePort] = await driverPorts();
  assert.notEqual(port, nativePort);
  assert.equal(reserved.size, 0);
});

test("2つ目のポートを確保できなくても最初のポートを解放する", async (t) => {
  const reserved = mockPorts(t, true);
  await assert.rejects(driverPorts(), /ポートを確保できません/);
  assert.equal(reserved.size, 0);
});
