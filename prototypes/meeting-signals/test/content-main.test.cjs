"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const MARK = "kiroscribe-proto-meeting-signals";
const SCRIPT = fs.readFileSync(
  path.join(__dirname, "../extension/content-main.js"),
  "utf8"
);

class FakeSender {
  constructor(track) {
    this.track = track || null;
    this.failReplace = false;
  }

  replaceTrack(withTrack) {
    const sender = this;
    return new Promise(function (resolve, reject) {
      if (sender.failReplace) {
        reject(new Error("replace failed"));
        return;
      }
      sender.track = withTrack == null ? null : withTrack;
      resolve(undefined);
    });
  }
}

class FakePC {
  constructor() {
    this.connectionState = "new";
    this.listeners = Object.create(null);
    this.senders = [];
    this.closed = false;
    this.statsCalls = 0;
    this.fireEventOnClose = false;
    this.failAdd = false;
    this.hangStats = false;
    this.resolveStats = null;
    this.makeReport = function () {
      return new Map();
    };
  }

  addEventListener(type, fn) {
    if (!this.listeners[type]) this.listeners[type] = [];
    this.listeners[type].push(fn);
  }

  emit(type) {
    const list = this.listeners[type] || [];
    for (const fn of list.slice()) fn.call(this);
  }

  setState(state) {
    this.connectionState = state;
    this.emit("connectionstatechange");
  }

  addTrack(track) {
    if (this.failAdd) throw new Error("add failed");
    const sender = new FakeSender(track);
    this.senders.push(sender);
    return sender;
  }

  addTransceiver(trackOrKind) {
    const track = trackOrKind && typeof trackOrKind === "object" ? trackOrKind : null;
    const sender = new FakeSender(track);
    this.senders.push(sender);
    return { sender };
  }

  removeTrack(sender) {
    if (!sender || this.senders.indexOf(sender) < 0) {
      throw new Error("InvalidAccessError");
    }
    if (!sender.track) return;
    sender.track = null;
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.connectionState = "closed";
    if (this.fireEventOnClose) this.emit("connectionstatechange");
  }

  getStats() {
    this.statsCalls += 1;
    if (this.hangStats) {
      const pc = this;
      return new Promise(function (resolve) {
        pc.resolveStats = resolve;
      });
    }
    return Promise.resolve(this.makeReport());
  }
}

function statsReport(entries) {
  const report = new Map();
  entries.forEach(function (stat, index) {
    report.set(stat.id || String(index), stat);
  });
  return report;
}

function audioOutbound(id, packetsSent) {
  return { id: id, type: "outbound-rtp", kind: "audio", packetsSent: packetsSent };
}

function audioInbound(id, packetsReceived) {
  return { id: id, type: "inbound-rtp", kind: "audio", packetsReceived: packetsReceived };
}

function load() {
  const messages = [];
  const timers = [];
  let seq = 1;
  const addressReads = { count: 0 };
  const context = {};
  vm.createContext(context);
  context.Object = Object;
  context.Promise = Promise;
  context.Number = Number;
  context.WeakMap = WeakMap;
  context.WeakRef = WeakRef;
  context.Proxy = Proxy;
  context.Reflect = Reflect;
  context.Map = Map;
  context.Error = Error;
  context.navigator = { mediaDevices: null };
  context.window = context;
  context.globalThis = context;
  context.postMessage = function (data) {
    messages.push(data);
  };
  context.setInterval = function (fn, ms) {
    const timer = { id: seq++, fn: fn, ms: ms };
    timers.push(timer);
    return timer.id;
  };
  context.clearInterval = function (id) {
    const index = timers.findIndex(function (timer) {
      return timer.id === id;
    });
    if (index >= 0) timers.splice(index, 1);
  };
  context.RTCPeerConnection = FakePC;
  context.RTCRtpSender = FakeSender;
  context.addressReads = addressReads;
  vm.runInContext(SCRIPT, context);
  return {
    messages: messages,
    timers: timers,
    addressReads: addressReads,
    RTCPeerConnection: context.RTCPeerConnection,
    reload: function () {
      vm.runInContext(SCRIPT, context);
    },
    fireTimers: function () {
      const current = timers.slice();
      for (const timer of current) {
        if (timers.indexOf(timer) >= 0) timer.fn();
      }
    },
    flush: async function () {
      for (let i = 0; i < 8; i += 1) await Promise.resolve();
    },
  };
}

function kinds(messages) {
  return messages.map(function (message) {
    return message.kind;
  });
}

function countKind(messages, kind) {
  return kinds(messages).filter(function (item) {
    return item === kind;
  }).length;
}

test("コンストラクタは rtc-new だけを出し、統計は取らない", function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  assert.deepStrictEqual(kinds(env.messages), ["rtc-new"]);
  assert.equal(pc.statsCalls, 0);
  assert.equal(env.timers.length, 0);
});

test("connected のあいだだけ getStats し、間隔は 3 秒で、接続が終わると止める", async function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  pc.makeReport = function () {
    return statsReport([audioOutbound("out", 0)]);
  };
  pc.setState("connecting");
  assert.equal(pc.statsCalls, 0);
  pc.setState("connected");
  await env.flush();
  assert.equal(pc.statsCalls, 1);
  assert.equal(env.timers.length, 1);
  assert.equal(env.timers[0].ms, 3000);
  assert.ok(!kinds(env.messages).includes("audio-send-started"));

  pc.makeReport = function () {
    return statsReport([audioOutbound("out", 8)]);
  };
  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "audio-send-started"), 1);

  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "audio-send-stopped"), 1);
  assert.equal(pc.statsCalls, 3);

  pc.setState("disconnected");
  assert.equal(env.timers.length, 0);
  const calls = pc.statsCalls;
  env.fireTimers();
  await env.flush();
  assert.equal(pc.statsCalls, calls);
});

test("パケットの増減は音声の送受信だけを見て、候補のアドレスは読まない", async function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  let sent = 0;
  let received = 0;
  const candidate = {
    type: "local-candidate",
    id: "cand",
    get address() {
      env.addressReads.count += 1;
      return "do-not-read-address";
    },
  };
  pc.makeReport = function () {
    return statsReport([
      candidate,
      { id: "video", type: "outbound-rtp", kind: "video", packetsSent: 100 },
      audioOutbound("out", sent),
      audioInbound("in", received),
    ]);
  };
  pc.setState("connected");
  await env.flush();
  sent = 4;
  received = 0;
  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "audio-send-started"), 1);
  assert.equal(countKind(env.messages, "audio-recv-started"), 0);

  received = 2;
  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "audio-recv-started"), 1);
  assert.equal(countKind(env.messages, "audio-send-stopped"), 1);

  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "audio-recv-stopped"), 1);
  assert.equal(env.addressReads.count, 0);
  for (const message of env.messages) {
    assert.deepStrictEqual(Object.keys(message).sort(), ["kind", "source"]);
    assert.equal(message.source, MARK);
    assert.equal(JSON.stringify(message).includes("do-not-read-address"), false);
    assert.equal(JSON.stringify(message).includes("packets"), false);
  }
});

test("送信トラックの着脱は、付いたときと外れたときだけ出る", async function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  const audio = { kind: "audio" };
  const video = { kind: "video" };
  const otherAudio = { kind: "audio" };

  pc.addTrack(video);
  assert.equal(countKind(env.messages, "audio-track-added"), 0);

  const sender = pc.addTrack(audio);
  assert.equal(countKind(env.messages, "audio-track-added"), 1);

  pc.addTransceiver("audio");
  assert.equal(countKind(env.messages, "audio-track-added"), 1);

  const transceiver = pc.addTransceiver(audio);
  assert.equal(countKind(env.messages, "audio-track-added"), 2);

  await transceiver.sender.replaceTrack(otherAudio);
  await env.flush();
  assert.equal(countKind(env.messages, "audio-track-added"), 2);
  assert.equal(countKind(env.messages, "audio-track-removed"), 0);

  await transceiver.sender.replaceTrack(null);
  await env.flush();
  assert.equal(countKind(env.messages, "audio-track-removed"), 1);

  const bare = pc.addTransceiver("audio").sender;
  await bare.replaceTrack(audio);
  await env.flush();
  assert.equal(countKind(env.messages, "audio-track-added"), 3);

  bare.failReplace = true;
  await assert.rejects(bare.replaceTrack(null));
  await env.flush();
  assert.equal(countKind(env.messages, "audio-track-removed"), 1);

  pc.removeTrack(sender);
  assert.equal(countKind(env.messages, "audio-track-removed"), 2);
  pc.removeTrack(sender);
  assert.equal(countKind(env.messages, "audio-track-removed"), 2);

  assert.throws(function () {
    pc.removeTrack({ track: audio });
  });
  assert.equal(countKind(env.messages, "audio-track-removed"), 2);

  pc.failAdd = true;
  assert.throws(function () {
    pc.addTrack(audio);
  });
  assert.equal(countKind(env.messages, "audio-track-added"), 3);
});

test("close はイベントが無くても rtc-closed を 1 件出し、送信中なら停止も出す", async function () {
  const env = load();
  const quiet = new env.RTCPeerConnection();
  quiet.setState("connected");
  await env.flush();
  quiet.close();
  quiet.close();
  assert.equal(countKind(env.messages, "rtc-closed"), 1);
  assert.equal(countKind(env.messages, "audio-send-stopped"), 0);
  assert.equal(env.timers.length, 0);

  const env2 = load();
  const sending = new env2.RTCPeerConnection();
  let packets = 0;
  sending.makeReport = function () {
    return statsReport([audioOutbound("out", packets)]);
  };
  sending.setState("connected");
  await env2.flush();
  packets = 3;
  env2.fireTimers();
  await env2.flush();
  sending.close();
  assert.equal(countKind(env2.messages, "rtc-closed"), 1);
  assert.equal(countKind(env2.messages, "audio-send-stopped"), 1);
  assert.equal(env2.timers.length, 0);

  const env3 = load();
  const both = new env3.RTCPeerConnection();
  both.fireEventOnClose = true;
  both.close();
  assert.equal(countKind(env3.messages, "rtc-closed"), 1);
});

test("close のあとに届いた統計では、送信開始を出さない", async function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  pc.hangStats = true;
  pc.setState("connected");
  assert.equal(pc.statsCalls, 1);
  const resolve = pc.resolveStats;
  pc.close();
  resolve(statsReport([audioOutbound("out", 20)]));
  await env.flush();
  assert.equal(countKind(env.messages, "audio-send-started"), 0);
  assert.equal(countKind(env.messages, "rtc-closed"), 1);
  assert.equal(env.timers.length, 0);
});

test("接続が複数でもタイマーは 1 つで、残った接続だけ取り続ける", async function () {
  const env = load();
  const first = new env.RTCPeerConnection();
  const second = new env.RTCPeerConnection();
  first.setState("connected");
  second.setState("connected");
  await env.flush();
  assert.equal(env.timers.length, 1);
  const firstCalls = first.statsCalls;
  const secondCalls = second.statsCalls;
  env.fireTimers();
  await env.flush();
  assert.ok(first.statsCalls > firstCalls);
  assert.ok(second.statsCalls > secondCalls);

  first.close();
  assert.equal(env.timers.length, 1);
  const after = second.statsCalls;
  env.fireTimers();
  await env.flush();
  assert.equal(first.statsCalls, firstCalls + 1);
  assert.ok(second.statsCalls > after);

  second.setState("failed");
  assert.equal(env.timers.length, 0);
});

test("getStats が失敗しても、次の間隔で取り直す", async function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  pc.getStats = function () {
    this.statsCalls += 1;
    return Promise.reject(new Error("stats failed"));
  };
  pc.setState("connected");
  await env.flush();
  assert.equal(pc.statsCalls, 1);
  env.fireTimers();
  await env.flush();
  assert.equal(pc.statsCalls, 2);
  assert.equal(env.timers.length, 1);
});

test("同じページへ 2 回入っても、着脱は 1 回だけ出る", function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  env.reload();
  pc.addTrack({ kind: "audio" });
  assert.equal(countKind(env.messages, "audio-track-added"), 1);
});

test("getStats の中で close しても、残った接続の取得は続く", async function () {
  const env = load();
  const closing = new env.RTCPeerConnection();
  const staying = new env.RTCPeerConnection();
  closing.getStats = function () {
    this.statsCalls += 1;
    if (this.statsCalls > 1) this.close();
    return Promise.resolve(statsReport([audioOutbound("out", this.statsCalls)]));
  };
  staying.setState("connected");
  closing.setState("connected");
  await env.flush();
  assert.equal(env.timers.length, 1);
  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "rtc-closed"), 1);
  assert.equal(countKind(env.messages, "audio-send-started"), 0);
  assert.equal(env.timers.length, 1);
  const calls = staying.statsCalls;
  env.fireTimers();
  await env.flush();
  assert.ok(staying.statsCalls > calls);
  assert.equal(closing.statsCalls, 2);
});

test("mediaType だけがある古い統計でも、音声の増加を出す", async function () {
  const env = load();
  const pc = new env.RTCPeerConnection();
  let packets = 0;
  pc.makeReport = function () {
    return statsReport([
      { id: "old", type: "outbound-rtp", mediaType: "audio", packetsSent: packets },
    ]);
  };
  pc.setState("connected");
  await env.flush();
  packets = 1;
  env.fireTimers();
  await env.flush();
  assert.equal(countKind(env.messages, "audio-send-started"), 1);
});
