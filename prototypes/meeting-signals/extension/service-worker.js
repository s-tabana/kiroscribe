// Chrome、Edge、Brave ではサービスワーカー、Firefox 系ではイベントページとして動く。
// 種類、タブの ID、ホスト名、時刻だけを Native Messaging のホストへ送る。
"use strict";

var HOST_NAME = "com.kiroscribe.proto.meeting_signals";
var PAGE_KINDS = {
  "mic-started": true,
  "mic-ended": true,
  "mic-enabled": true,
  "mic-disabled": true,
  "rtc-new": true,
  "rtc-connecting": true,
  "rtc-connected": true,
  "rtc-disconnected": true,
  "rtc-failed": true,
  "rtc-closed": true,
  "audio-track-added": true,
  "audio-track-removed": true,
  "audio-send-started": true,
  "audio-send-stopped": true,
  "audio-recv-started": true,
  "audio-recv-stopped": true,
};
var EXACT_HOSTS = {
  "meet.google.com": true,
  "teams.microsoft.com": true,
  "teams.live.com": true,
  "teams.cloud.microsoft": true,
  "app.slack.com": true,
  "discord.com": true,
};

var hosts = new Map();
var seen = new Set();
var port = null;

function isWatched(host) {
  if (!host || typeof host !== "string") return false;
  if (EXACT_HOSTS[host]) return true;
  return host.length > ".zoom.us".length && host.endsWith(".zoom.us");
}

function hostnameOf(url) {
  try {
    var parsed = new URL(url);
    if (parsed.protocol !== "https:" && parsed.protocol !== "http:") return "";
    return parsed.hostname;
  } catch (e) {
    return "";
  }
}

function storageKey(tabId) {
  return "tab:" + tabId;
}

function now() {
  return new Date().toISOString();
}

function settle(pending) {
  if (pending && typeof pending.catch === "function") pending.catch(function () {});
}

function remember(tabId, host) {
  hosts.set(tabId, host);
  var stored = {};
  stored[storageKey(tabId)] = host;
  settle(chrome.storage.session.set(stored));
}

function forget(tabId) {
  hosts.delete(tabId);
  settle(chrome.storage.session.remove(storageKey(tabId)));
}

function ensurePort() {
  if (port) return port;
  var opened = chrome.runtime.connectNative(HOST_NAME);
  opened.onDisconnect.addListener(function (disconnected) {
    // 失敗理由は、ホストのパスを含むことがある。残さない。
    // Chrome は runtime.lastError、Firefox は Port.error に入れる。
    var current = disconnected || opened;
    if (current && current.error) void current.error;
    void chrome.runtime.lastError;
    if (port === opened) port = null;
  });
  port = opened;
  return port;
}

function send(kind, tabId, host) {
  if (!isWatched(host)) return;
  if (!Number.isInteger(tabId) || tabId < 0) return;
  if (!/^[a-z0-9-]{1,64}$/.test(kind)) return;
  var payload = { kind: kind, tabId: tabId, host: host, time: now() };
  try {
    ensurePort().postMessage(payload);
  } catch (e) {
    port = null;
    try {
      ensurePort().postMessage(payload);
    } catch (again) {
      port = null;
    }
  }
}

chrome.runtime.onMessage.addListener(function (message, sender) {
  if (!message || typeof message.kind !== "string" || !PAGE_KINDS[message.kind]) return;
  if (!sender || sender.id !== chrome.runtime.id || !sender.tab) return;
  var tabId = sender.tab.id;
  if (!Number.isInteger(tabId)) return;
  var host = hostnameOf(sender.tab.url || "");
  if (!isWatched(host)) {
    host = hosts.get(tabId) || "";
  }
  if (!isWatched(host)) return;
  remember(tabId, host);
  send(message.kind, tabId, host);
});

chrome.tabs.onUpdated.addListener(function (tabId, changeInfo) {
  seen.add(tabId);
  if (!changeInfo || !changeInfo.url) return;
  var next = hostnameOf(changeInfo.url);
  var prev = hosts.get(tabId) || "";
  if (isWatched(next)) {
    remember(tabId, next);
    send("tab-url-changed", tabId, next);
    return;
  }
  if (isWatched(prev)) {
    forget(tabId);
    send("tab-left", tabId, prev);
  }
});

chrome.tabs.onRemoved.addListener(function (tabId) {
  seen.add(tabId);
  var prev = hosts.get(tabId) || "";
  hosts.delete(tabId);
  var key = storageKey(tabId);
  if (isWatched(prev)) {
    send("tab-removed", tabId, prev);
    forget(tabId);
    return;
  }
  return chrome.storage.session.get(key).then(function (stored) {
    var saved = stored && typeof stored[key] === "string" ? stored[key] : "";
    if (isWatched(saved)) send("tab-removed", tabId, saved);
  }).finally(function () {
    settle(chrome.storage.session.remove(key));
  }).catch(function () {});
});

function restoreHosts() {
  var pending;
  try {
    pending = chrome.storage.session.get(null);
  } catch (e) {
    return;
  }
  if (!pending || typeof pending.then !== "function") return;
  settle(pending.then(function (all) {
    if (!all) return;
    Object.keys(all).forEach(function (key) {
      if (key.indexOf("tab:") !== 0 || typeof all[key] !== "string") return;
      var tabId = Number(key.slice(4));
      if (!Number.isInteger(tabId) || seen.has(tabId) || hosts.has(tabId)) return;
      if (!isWatched(all[key])) return;
      hosts.set(tabId, all[key]);
    });
  }));
}

restoreHosts();
