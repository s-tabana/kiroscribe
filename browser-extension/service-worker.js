// 背景のスクリプト。ページから使うのはマイクの数と接続中の数だけ。
// タブ番号、フレーム番号、ホスト名は、送り元（sender）から付ける。

(function () {
  var HOST_NAME = "dev.kiroscribe.meeting_signals";
  var EXACT_HOSTS = {
    "meet.google.com": true,
    "app.slack.com": true,
    "discord.com": true,
    "teams.microsoft.com": true,
    "teams.live.com": true,
    "teams.cloud.microsoft": true,
  };

  var api = null;
  var port = null;
  var tabs = new Map();

  function isLabel(label) {
    if (!label || label.length > 63) return false;
    if (label.charAt(0) === "-" || label.charAt(label.length - 1) === "-") return false;
    for (var i = 0; i < label.length; i += 1) {
      var code = label.charCodeAt(i);
      var ok = (code >= 48 && code <= 57) || (code >= 97 && code <= 122) || code === 45;
      if (!ok) return false;
    }
    return true;
  }

  function isTargetHost(host) {
    if (EXACT_HOSTS[host]) return true;
    if (!host || host === "zoom.us" || host.slice(-8) !== ".zoom.us") return false;
    var prefix = host.slice(0, -8);
    if (!prefix || prefix.charAt(prefix.length - 1) === ".") return false;
    var labels = prefix.split(".");
    for (var i = 0; i < labels.length; i += 1) {
      if (!isLabel(labels[i])) return false;
    }
    return true;
  }

  function hostOf(url) {
    try {
      var parsed = new URL(url);
      if (parsed.protocol !== "https:") return null;
      return isTargetHost(parsed.hostname) ? parsed.hostname : null;
    } catch (error) {
      return null;
    }
  }

  function isAboutBlank(url) {
    try {
      var parsed = new URL(url);
      return parsed.protocol === "about:" && (parsed.pathname === "blank" || parsed.pathname === "srcdoc");
    } catch (error) {
      return false;
    }
  }

  // about:blank のホスト名は空になる。親から受け継いだオリジンか、タブの URL を使う。
  function hostFromSender(sender) {
    if (!sender) return null;
    if (isAboutBlank(sender.url)) {
      var inherited = hostOf(sender.origin);
      if (inherited) return inherited;
      return hostOf(sender.tab && sender.tab.url);
    }
    return hostOf(sender.url);
  }

  function isCount(value) {
    return Number.isInteger(value) && value >= 0 && value <= Number.MAX_SAFE_INTEGER;
  }

  function isId(value) {
    return Number.isInteger(value) && value >= 0 && value <= Number.MAX_SAFE_INTEGER;
  }

  function connect() {
    if (port) return port;
    port = api.runtime.connectNative(HOST_NAME);
    port.onDisconnect.addListener(function () {
      // 失敗は lastError に入る。読まないと、未処理のエラーとして残る。
      var failure = api.runtime.lastError;
      port = null;
      if (failure) return;
    });
    return port;
  }

  function post(message) {
    try {
      var created = !port;
      var nativePort = connect();
      if (created && message.kind !== "hello") {
        nativePort.postMessage({ kind: "hello", version: api.runtime.getManifest().version });
      }
      nativePort.postMessage(message);
    } catch (error) {
      port = null;
    }
  }

  function onRuntimeMessage(message, sender) {
    var host = hostFromSender(sender);
    var tabId = sender && sender.tab ? sender.tab.id : undefined;
    var frameId = sender ? sender.frameId : undefined;
    if (!host || !isId(tabId)) return;
    if (!message || (message.type !== "page-start" && message.type !== "mics")) return;
    if (!isId(frameId)) return;
    tabs.set(tabId, host);
    if (message.type === "page-start") {
      post({ kind: "page-start", tabId: tabId, frameId: frameId, host: host });
      return;
    }
    if (!isCount(message.micCount) || !isCount(message.connectionCount)) return;
    post({
      kind: "mics",
      tabId: tabId,
      frameId: frameId,
      host: host,
      micCount: message.micCount,
      connectionCount: message.connectionCount,
    });
  }

  function onUpdated(tabId, changeInfo) {
    if (!changeInfo || !changeInfo.url || !isId(tabId)) return;
    var next = hostOf(changeInfo.url);
    var previous = tabs.has(tabId) ? tabs.get(tabId) : null;
    if (previous && previous !== next) {
      post({ kind: "tab-left", tabId: tabId, host: previous });
    }
    if (next) tabs.set(tabId, next);
    else tabs.delete(tabId);
  }

  function onRemoved(tabId) {
    if (!tabs.has(tabId)) return;
    var host = tabs.get(tabId);
    tabs.delete(tabId);
    post({ kind: "tab-closed", tabId: tabId, host: host });
  }

  function startMeetingSignals(chromeApi) {
    api = chromeApi;
    port = null;
    tabs = new Map();
    api.runtime.onMessage.addListener(onRuntimeMessage);
    api.tabs.onUpdated.addListener(onUpdated);
    api.tabs.onRemoved.addListener(onRemoved);
    post({ kind: "hello", version: api.runtime.getManifest().version });
  }

  var root = typeof globalThis !== "undefined" ? globalThis : self;
  root.startMeetingSignals = startMeetingSignals;
  root.isMeetingTargetHost = isTargetHost;
  if (!root.KIROSCRIBE_MEETING_SIGNALS_TEST) startMeetingSignals(root.chrome || root.browser);
})();
