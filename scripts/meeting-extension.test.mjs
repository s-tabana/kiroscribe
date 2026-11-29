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

function page() {
  const posts = [];
  const timers = [];
  let now = 1_000_000;
  const pageWindow = {
    posts,
    timers,
    advance(ms) {
      now += ms;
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
    WeakRef,
  };
  return pageWindow;
}

test("[MTG-042] ミュートの音声トラックを数え、stop のあとの確認と接続中の数を出す", async () => {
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

test("[MTG-043] ページから使うのはマイクの数と接続中の数だけで、ホスト名は送り元から付ける", () => {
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

test("[MTG-043] sendMessage の失敗では、ページからの通知を止めない", () => {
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

test("[MTG-043] ホストとの接続が切れたときは lastError を読む", () => {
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
