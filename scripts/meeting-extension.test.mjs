// 拡張機能が数えるマイクと、ホストへ送る通知の形。

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

function load(name, sandbox) {
  vm.createContext(sandbox);
  vm.runInContext(readFileSync(join(root, "browser-extension", name), "utf8"), sandbox, { filename: name });
  return sandbox;
}

function audioTrack(readyState = "live") {
  const listeners = {};
  return {
    kind: "audio",
    enabled: false,
    readyState,
    listeners,
    addEventListener(type, fn) {
      listeners[type] = fn;
    },
  };
}

function messagingPage() {
  const win = page();
  const listeners = [];
  // vm では、内側の global と外側のオブジェクトが === にならない。
  // 登録時の this を、メッセージの source にする。
  let messageSource = win;
  win.addEventListener = function (type, fn) {
    if (type !== "message") return;
    messageSource = this;
    listeners.push(fn);
    if (!Object.hasOwn(this, "messageListeners")) this.messageListeners = [];
    this.messageListeners.push(fn);
  };
  win.postMessage = function (data) {
    win.posts.push(data);
    for (const fn of listeners.slice()) fn({ source: messageSource, data });
  };
  return win;
}

function backgroundRuntime(sent) {
  return {
    sendMessage(message, callback) {
      sent.push(message);
      if (callback) callback();
    },
    get lastError() {
      return null;
    },
  };
}

function page() {
  const posts = [];
  const timers = [];
  let now = 1_000_000;
  let elapsed = 0;
  const pageWindow = {
    posts,
    timers,
    advance(ms, wallMs = ms) {
      elapsed += ms;
      now += wallMs;
    },
    navigator: {
      mediaDevices: {
        getUserMedia() {
          throw new Error("差し替え前");
        },
      },
    },
    RTCPeerConnection: class {
      constructor() {
        this.connectionState = "new";
        this.listeners = {};
      }
      addEventListener(type, fn) {
        this.listeners[type] = fn;
      }
    },
    postMessage(data) {
      posts.push(data);
    },
    setInterval(fn, ms) {
      timers.push({ fn, ms });
      return timers.length;
    },
    Date: { now: () => now },
    performance: { now: () => elapsed },
    WeakRef,
  };
  return pageWindow;
}

test("[MTG-042][MTG-175][MTG-176] ミュートの音声トラックを数え、stop のあとの確認と接続中の数を出す", async () => {
  const sandbox = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, WeakRef, Reflect, URL });
  const win = page();
  const track = audioTrack();
  const video = { kind: "video", readyState: "live", enabled: true, addEventListener() {} };
  let tracks = [track, video];
  win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => tracks });
  win.RTCPeerConnection.generateCertificate = () => "cert";
  sandbox.installMeetingSignals(win);
  assert.equal(win.RTCPeerConnection.generateCertificate(), "cert");

  await win.navigator.mediaDevices.getUserMedia({});
  assert.equal(win.posts.at(-1).micCount, 1);
  assert.equal(win.posts.at(-1).connectionCount, 0);
  assert.equal(win.posts.at(-1).source, "kiroscribe-meeting-signals");
  assert.equal(Object.keys(win.posts.at(-1)).length, 3);

  track.readyState = "ended";
  assert.equal(win.timers[0].ms, 500);
  const before = win.posts.length;
  win.timers[0].fn();
  assert.equal(win.posts.at(-1).micCount, 0);
  assert.ok(win.posts.length > before);

  const pc = new win.RTCPeerConnection();
  pc.connectionState = "connected";
  pc.listeners.connectionstatechange();
  assert.equal(win.posts.at(-1).connectionCount, 1);

  const heartbeatBefore = win.posts.length;
  win.advance(4999);
  win.timers[0].fn();
  assert.equal(win.posts.length, heartbeatBefore);
  const live = audioTrack();
  tracks = [live];
  await win.navigator.mediaDevices.getUserMedia({});
  win.advance(5000);
  win.timers[0].fn();
  assert.equal(win.posts.at(-1).micCount, 1);
});

test("[MTG-177] 時計が30秒または10分戻っても5秒ごとにマイクの数を送る", async () => {
  for (const rollback of [30_000, 600_000]) {
    const sandbox = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true });
    const win = page();
    const track = audioTrack();
    win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => [track] });
    sandbox.installMeetingSignals(win);
    await win.navigator.mediaDevices.getUserMedia({});
    const initial = win.posts.length;
    for (let elapsed = 500; elapsed <= 80_000; elapsed += 500) {
      win.advance(500, elapsed === 2_000 ? 500 - rollback : 500);
      win.timers[0].fn();
      assert.equal(win.posts.length, initial + Math.floor(elapsed / 5000), String(elapsed));
      assert.equal(win.posts.at(-1).micCount, 1);
    }
  }
});

test("拡張機能 0.5.1 の送信時刻とマイク数が会議検出のテストデータと一致する", async () => {
  const dir = join(root, "scripts/fixtures/meeting-extension-0.5.1");
  const source = readFileSync(join(dir, "content-main.js"), "utf8");
  const cases = [];
  for (const rollbackMs of [0, 30_000, 600_000]) {
    const win = page();
    const track = audioTrack();
    const signals = [];
    let elapsed = 0;
    win.postMessage = ({ micCount, connectionCount }) => signals.push([elapsed, micCount, connectionCount]);
    win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => [track] });
    vm.runInNewContext(source, win);
    await win.navigator.mediaDevices.getUserMedia({});
    const timer = win.timers[0];
    assert.equal(timer.ms, 500);
    for (elapsed = timer.ms; elapsed <= 740_000; elapsed += timer.ms) {
      win.advance(timer.ms, elapsed === 30_000 ? timer.ms - rollbackMs : timer.ms);
      if (elapsed === 740_000) track.readyState = "ended";
      timer.fn();
    }
    cases.push({ rollbackMs, signals });
  }
  assert.deepEqual(cases, JSON.parse(readFileSync(join(dir, "signals.json"), "utf8")));
});

test("[MTG-043][MTG-177][MTG-178][MTG-179][MTG-180][SEC-016] ページから使うのはマイクの数と接続中の数だけで、ホスト名は送り元から付ける", () => {
  const sandbox = load("service-worker.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, URL, Map, Number });
  const posts = [];
  let port = null;
  const api = {
    runtime: {
      getManifest: () => ({ version: "0.4.3" }),
      connectNative(name) {
        assert.equal(name, "dev.kiroscribe.meeting_signals");
        port = {
          postMessage(message) {
            posts.push(message);
          },
          onDisconnect: { addListener() {} },
        };
        return port;
      },
      onMessage: { addListener(fn) { api.onMessage = fn; } },
    },
    tabs: {
      onUpdated: { addListener(fn) { api.onUpdated = fn; } },
      onRemoved: { addListener(fn) { api.onRemoved = fn; } },
    },
  };
  sandbox.startMeetingSignals(api);
  assert.equal(posts.length, 1);
  assert.equal(posts[0].kind, "hello");
  assert.equal(posts[0].version, "0.4.3");

  const sender = { url: "https://meet.google.com/abc-def?x=1", frameId: 2, tab: { id: 7, title: "題" } };
  api.onMessage({ type: "mics", micCount: 1, connectionCount: 0, url: sender.url, title: "題", host: "evil.example" }, sender);
  const mics = posts.at(-1);
  assert.equal(mics.kind, "mics");
  assert.equal(mics.host, "meet.google.com");
  assert.equal(mics.tabId, 7);
  assert.equal(mics.frameId, 2);
  assert.equal(mics.micCount, 1);
  assert.equal(JSON.stringify(mics).includes("abc-def"), false);
  assert.equal(JSON.stringify(mics).includes("題"), false);

  api.onUpdated(7, { url: "https://example.com/moved" }, {});
  assert.equal(posts.at(-1).kind, "tab-left");
  assert.equal(posts.at(-1).host, "meet.google.com");
  assert.equal(posts.filter((message) => message.kind === "hello").length, 1);

  const beforeZoom = posts.length;
  api.onMessage({ type: "page-start" }, { url: "https://zoom.us/j/1", frameId: 0, tab: { id: 8 } });
  assert.equal(posts.length, beforeZoom);
  api.onMessage({ type: "page-start" }, { url: "https://app.zoom.us/wc/join", frameId: 0, tab: { id: 9 } });
  assert.equal(posts.at(-1).kind, "page-start");
  assert.equal(posts.at(-1).host, "app.zoom.us");
  api.onRemoved(9);
  assert.equal(posts.at(-1).kind, "tab-closed");
  assert.equal(posts.at(-1).host, "app.zoom.us");
  assert.equal(sandbox.isMeetingTargetHost("zoom.us"), false);
  assert.equal(sandbox.isMeetingTargetHost("app.zoom.us"), true);

  api.onMessage({ type: "page-start" }, { url: "about:blank", origin: "https://meet.google.com", frameId: 4, tab: { id: 7 } });
  assert.equal(posts.at(-1).kind, "page-start");
  assert.equal(posts.at(-1).host, "meet.google.com");
  assert.equal(posts.at(-1).frameId, 4);
  assert.equal(JSON.stringify(posts.at(-1)).includes("blank"), false);

  api.onMessage({ type: "page-start" }, { url: "about:srcdoc", origin: "https://app.zoom.us", frameId: 1, tab: { id: 15 } });
  assert.equal(posts.at(-1).host, "app.zoom.us");

  api.onMessage({ type: "page-start" }, { url: "about:blank", frameId: 0, tab: { id: 16, url: "https://discord.com/channels/1" } });
  assert.equal(posts.at(-1).host, "discord.com");

  const beforeOpaque = posts.length;
  api.onMessage(
    { type: "mics", micCount: 1, connectionCount: 0 },
    { url: "about:blank", origin: "null", frameId: 0, tab: { id: 12, url: "https://example.com/" } },
  );
  assert.equal(posts.length, beforeOpaque);
});

test("[MTG-179] タブが別の会議のサイトへ移った後は、tab-left と tab-closed に、移った後のホスト名とタブの番号を付ける", () => {
  const sandbox = load("service-worker.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, URL, Map, Number });
  const posts = [];
  const api = {
    runtime: {
      getManifest: () => ({ version: "0.5.2" }),
      connectNative: () => ({ postMessage: (message) => posts.push(message), onDisconnect: { addListener() {} } }),
      onMessage: { addListener(fn) { api.onMessage = fn; } },
    },
    tabs: {
      onUpdated: { addListener(fn) { api.onUpdated = fn; } },
      onRemoved: { addListener(fn) { api.onRemoved = fn; } },
    },
  };
  sandbox.startMeetingSignals(api);
  for (const id of [5, 6]) {
    api.onMessage({ type: "page-start" }, { url: "https://meet.google.com/abc", frameId: 0, tab: { id } });
    assert.equal(posts.at(-1).tabId, id);
    api.onUpdated(id, { url: "https://discord.com/channels/1" }, {});
  }
  api.onUpdated(5, { url: "https://example.com/" }, {});
  assert.deepEqual(
    [posts.at(-1).kind, posts.at(-1).tabId, posts.at(-1).host],
    ["tab-left", 5, "discord.com"],
  );
  api.onRemoved(6);
  assert.deepEqual(
    [posts.at(-1).kind, posts.at(-1).tabId, posts.at(-1).host],
    ["tab-closed", 6, "discord.com"],
  );
});

test("[MTG-178][MTG-179] 会議のサイトから移った通知（tab-left）に、移ったタブの番号と移る前のホスト名を付ける", () => {
  const sandbox = load("service-worker.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, URL, Map, Number });
  const posts = [];
  const api = {
    runtime: {
      getManifest: () => ({ version: "0.5.2" }),
      connectNative: () => ({ postMessage: (message) => posts.push(message), onDisconnect: { addListener() {} } }),
      onMessage: { addListener(fn) { api.onMessage = fn; } },
    },
    tabs: {
      onUpdated: { addListener(fn) { api.onUpdated = fn; } },
      onRemoved: { addListener() {} },
    },
  };
  sandbox.startMeetingSignals(api);
  api.onMessage({ type: "page-start" }, { url: "https://meet.google.com/abc-def", frameId: 0, tab: { id: 21 } });
  api.onMessage({ type: "page-start" }, { url: "https://discord.com/channels/1", frameId: 0, tab: { id: 34 } });

  api.onUpdated(21, { url: "https://example.com/moved" }, {});
  const left = posts.at(-1);
  assert.equal(left.kind, "tab-left");
  assert.equal(left.tabId, 21);
  assert.equal(left.host, "meet.google.com");
});

test("sendMessage の失敗では、ページからの通知を止めない", () => {
  let reads = 0;
  const runtime = {
    sendMessage(_message, callback) {
      if (callback) callback();
    },
    get lastError() {
      reads += 1;
      return { message: "受け手が無い" };
    },
  };
  const sandbox = load("content-isolated.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, chrome: { runtime } });
  const call = `forwardMeetingSignal({ source: globalThis, data: { source: "kiroscribe-meeting-signals", micCount: 1, connectionCount: 0 } })`;
  vm.runInContext(call, sandbox);
  assert.ok(reads >= 1);

  runtime.sendMessage = () => {
    throw new Error("受け手が無い");
  };
  vm.runInContext(call, sandbox);
});

test("ホストとの接続が切れたときは lastError を読む", () => {
  const sandbox = load("service-worker.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, URL, Map, Number });
  let reads = 0;
  let lastError = { message: "ホストが無い" };
  let disconnect = null;
  const api = {
    runtime: {
      getManifest: () => ({ version: "0.4.3" }),
      connectNative() {
        return {
          postMessage() {},
          onDisconnect: {
            addListener(fn) {
              disconnect = fn;
            },
          },
        };
      },
      onMessage: { addListener() {} },
      get lastError() {
        reads += 1;
        return lastError;
      },
    },
    tabs: {
      onUpdated: { addListener() {} },
      onRemoved: { addListener() {} },
    },
  };
  sandbox.startMeetingSignals(api);
  assert.equal(typeof disconnect, "function");
  disconnect();
  assert.equal(reads, 1);
  lastError = null;
  disconnect();
  assert.equal(reads, 2);
});

test("[MTG-177] Firefox の content script では、window で受けた mics を背景へ渡す", async () => {
  const sent = [];
  const win = messagingPage();
  const track = audioTrack();
  win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => [track] });
  const main = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, WeakRef, Reflect, URL });
  main.installMeetingSignals(win);

  const isolated = Object.create(win);
  isolated.window = win;
  isolated.chrome = { runtime: backgroundRuntime(sent) };
  load("content-isolated.js", isolated);
  assert.notEqual(isolated, win);
  assert.equal(isolated.window, win);
  assert.equal(Object.hasOwn(win, "messageListeners"), true);
  assert.equal(Object.hasOwn(isolated, "messageListeners"), false);
  assert.equal(sent[0].type, "page-start");

  const beforeForgery = sent.length;
  isolated.forwardMeetingSignal({
    source: isolated,
    data: { source: "kiroscribe-meeting-signals", micCount: 9, connectionCount: 0 },
  });
  assert.equal(sent.length, beforeForgery);

  win.addEventListener = function () {
    throw new Error("差し替え後の addEventListener");
  };
  await win.navigator.mediaDevices.getUserMedia({});
  assert.equal(sent.at(-1).type, "mics");
  assert.equal(sent.at(-1).micCount, 1);
  assert.equal(sent.at(-1).connectionCount, 0);
});

test("[MTG-177] Chromium では globalThis と window が同じでも、mics を背景へ渡す", async () => {
  const sent = [];
  const win = messagingPage();
  win.window = win;
  const track = audioTrack();
  win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => [track] });
  const main = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, WeakRef, Reflect, URL });
  main.installMeetingSignals(win);
  win.chrome = { runtime: backgroundRuntime(sent) };
  load("content-isolated.js", win);
  assert.equal(win.window, win);

  const beforeForgery = sent.length;
  win.forwardMeetingSignal({
    source: {},
    data: { source: "kiroscribe-meeting-signals", micCount: 9, connectionCount: 0 },
  });
  assert.equal(sent.length, beforeForgery);

  win.addEventListener = function () {
    throw new Error("差し替え後の addEventListener");
  };
  await win.navigator.mediaDevices.getUserMedia({});
  assert.equal(sent.at(-1).type, "mics");
  assert.equal(sent.at(-1).micCount, 1);
  assert.equal(sent.filter((message) => message.type === "page-start").length, 1);
});

test("[MTG-042] ほかのスクリプトが旗を立てていても、マイクを数える", async () => {
  const sandbox = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, WeakRef, Reflect, URL });
  const win = page();
  const track = audioTrack();
  win.__kiroscribeMeetingSignals = true;
  win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => [track] });
  const api = sandbox.installMeetingSignals(win);
  await win.navigator.mediaDevices.getUserMedia({});
  assert.equal(api.countMics(), 1);
  assert.equal(win.posts.at(-1).micCount, 1);
  assert.equal(win.posts.at(-1).connectionCount, 0);
});

test("[MTG-042] ほかのスクリプトが先に getUserMedia を包んでいても、配布版が数える", async () => {
  const sandbox = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, WeakRef, Reflect, URL });
  const win = page();
  const track = audioTrack();
  let foreignCalls = 0;
  const real = async () => ({ getTracks: () => [track] });
  const foreign = function () {
    foreignCalls += 1;
    return real();
  };
  win.navigator.mediaDevices.getUserMedia = foreign;
  win.__kiroscribeMeetingSignals = true;
  const api = sandbox.installMeetingSignals(win);
  assert.notEqual(win.navigator.mediaDevices.getUserMedia, foreign);
  await win.navigator.mediaDevices.getUserMedia({});
  assert.equal(foreignCalls, 1);
  assert.equal(api.countMics(), 1);
  assert.equal(win.posts.filter((post) => post.micCount === 1).length, 1);
});

test("[MTG-042][MTG-176] 自分が包んだ関数の再入では、マイクと接続を二重に数えない", async () => {
  const sandbox = load("content-main.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, WeakRef, Reflect, URL });
  const win = page();
  const tracks = [audioTrack(), audioTrack()];
  win.navigator.mediaDevices.getUserMedia = async () => ({ getTracks: () => tracks });
  const api = sandbox.installMeetingSignals(win);
  const wrappedMedia = win.navigator.mediaDevices.getUserMedia;
  const wrappedPeer = win.RTCPeerConnection;
  const again = sandbox.installMeetingSignals(win);
  assert.equal(again, undefined);
  assert.equal(win.navigator.mediaDevices.getUserMedia, wrappedMedia);
  assert.equal(win.RTCPeerConnection, wrappedPeer);
  assert.equal(win.timers.length, 1);

  await win.navigator.mediaDevices.getUserMedia({});
  assert.equal(api.countMics(), 2);
  const peer = new win.RTCPeerConnection();
  peer.connectionState = "connected";
  peer.listeners.connectionstatechange();
  assert.equal(api.countConnections(), 1);
});

test("[MTG-066] 拡張機能の対象のサイトは、決めた 6 つのホスト名と zoom.us のサブドメインだけ", () => {
  const exact = ["meet.google.com", "app.slack.com", "discord.com", "teams.microsoft.com", "teams.live.com", "teams.cloud.microsoft"];
  const patterns = [...exact.map((host) => `https://${host}/*`), "https://*.zoom.us/*"].sort();
  const manifest = JSON.parse(readFileSync(join(root, "browser-extension/manifest.json"), "utf8"));
  const lists = [manifest.host_permissions, ...manifest.content_scripts.map((script) => script.matches)];
  assert.equal(lists.length, 3);
  for (const list of lists) assert.deepEqual([...list].sort(), patterns);

  const source = readFileSync(join(root, "browser-extension/service-worker.js"), "utf8");
  const listed = /var EXACT_HOSTS = \{([^}]*)\}/.exec(source)[1];
  assert.deepEqual([...listed.matchAll(/"([^"]+)"/g)].map((match) => match[1]).sort(), [...exact].sort());

  const { isMeetingTargetHost } = load("service-worker.js", { KIROSCRIBE_MEETING_SIGNALS_TEST: true, URL, Map, Number });
  for (const host of [...exact, "app.zoom.us", "us02web.zoom.us", "a.b.zoom.us"]) assert.equal(isMeetingTargetHost(host), true, host);
  for (const host of [
    "zoom.us",
    ".zoom.us",
    "evilzoom.us",
    "app.zoom.us.example.com",
    "google.com",
    "www.discord.com",
    "slack.com",
    "teams.microsoft.com.example.com",
  ]) {
    assert.equal(isMeetingTargetHost(host), false, host);
  }
});
