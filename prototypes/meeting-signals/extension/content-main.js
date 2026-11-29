// 対象ページの getUserMedia、RTCPeerConnection、RTCRtpSender を包む。
// MAIN の world はページと同じ場所で動く。送るのは種類だけ。
(function () {
  "use strict";

  var MARK = "kiroscribe-proto-meeting-signals";
  if (globalThis[MARK]) return;
  globalThis[MARK] = true;

  var RTC_STATES = {
    new: true,
    connecting: true,
    connected: true,
    disconnected: true,
    failed: true,
    closed: true,
  };

  var watchedTracks = new WeakSet();

  function post(kind) {
    window.postMessage({ source: MARK, kind: kind }, "*");
  }

  function watchAudioTrack(track) {
    if (!track || track.kind !== "audio" || watchedTracks.has(track)) return;
    watchedTracks.add(track);
    post("mic-started");

    var lastEnabled = !!track.enabled;
    var endedPosted = false;
    if (!lastEnabled) post("mic-disabled");

    function emitEnabled() {
      var now = !!track.enabled;
      if (now === lastEnabled) return;
      lastEnabled = now;
      post(now ? "mic-enabled" : "mic-disabled");
    }

    function emitEnded() {
      if (endedPosted) return;
      endedPosted = true;
      post("mic-ended");
    }

    try {
      var proto = Object.getPrototypeOf(track);
      var desc = proto && Object.getOwnPropertyDescriptor(proto, "enabled");
      if (desc && typeof desc.get === "function" && typeof desc.set === "function") {
        Object.defineProperty(track, "enabled", {
          configurable: true,
          enumerable: !!desc.enumerable,
          get: function () {
            return desc.get.call(track);
          },
          set: function (value) {
            desc.set.call(track, value);
            emitEnabled();
          },
        });
      }
    } catch (e) {
      // 上書きできないときは、下の定期確認だけを使う。
    }

    if (track.readyState === "ended") {
      emitEnded();
      return;
    }

    var timer = setInterval(function () {
      if (track.readyState === "ended") {
        clearInterval(timer);
        emitEnded();
        return;
      }
      emitEnabled();
    }, 500);

    track.addEventListener("ended", function () {
      clearInterval(timer);
      emitEnded();
    });
  }

  function wantsAudio(constraints) {
    return !!constraints && typeof constraints === "object" && !!constraints.audio;
  }

  function watchStream(stream, constraints) {
    if (!wantsAudio(constraints) || !stream || typeof stream.getAudioTracks !== "function") return;
    stream.getAudioTracks().forEach(watchAudioTrack);
    if (typeof stream.addEventListener === "function") {
      stream.addEventListener("addtrack", function (event) {
        if (event && event.track) watchAudioTrack(event.track);
      });
    }
  }

  function wrapGetUserMedia(original) {
    return function (constraints) {
      var pending;
      try {
        pending = original.call(this, constraints);
      } catch (e) {
        return Promise.reject(e);
      }
      return Promise.resolve(pending).then(function (stream) {
        try {
          watchStream(stream, constraints);
        } catch (err) {
          // ページへは、元のストリームをそのまま返す。
        }
        return stream;
      });
    };
  }

  var mediaDevices = navigator.mediaDevices;
  if (mediaDevices && typeof mediaDevices.getUserMedia === "function") {
    var wrapped = false;
    try {
      var devicesProto = Object.getPrototypeOf(mediaDevices);
      var devicesDesc = devicesProto && Object.getOwnPropertyDescriptor(devicesProto, "getUserMedia");
      if (devicesDesc && typeof devicesDesc.value === "function" && devicesDesc.configurable) {
        Object.defineProperty(devicesProto, "getUserMedia", {
          configurable: true,
          enumerable: !!devicesDesc.enumerable,
          writable: true,
          value: wrapGetUserMedia(devicesDesc.value),
        });
        wrapped = true;
      }
    } catch (e) {
      wrapped = false;
    }
    if (!wrapped) {
      mediaDevices.getUserMedia = wrapGetUserMedia(mediaDevices.getUserMedia.bind(mediaDevices));
    }
  }

  // 仕様は取得間隔を決めていない。接続中だけ、フレームにつき 1 つのタイマーで取る。
  var STATS_INTERVAL_MS = 3000;
  var watchedConnections = new WeakMap();
  var pollList = [];
  var statsTimer = null;
  var scheduleInterval = globalThis.setInterval;
  var cancelInterval = globalThis.clearInterval;

  function isAudioTrack(track) {
    return !!track && track.kind === "audio";
  }

  function finiteCount(value) {
    return typeof value === "number" && Number.isFinite(value) && value >= 0;
  }

  function createFlow() {
    return {
      previous: Object.create(null),
      primed: false,
      sending: false,
    };
  }

  function createWatch() {
    return {
      ref: null,
      lastRtc: "",
      armed: false,
      gen: 0,
      pending: false,
      send: createFlow(),
      recv: createFlow(),
    };
  }

  function watchFor(pc) {
    var watch = watchedConnections.get(pc);
    if (watch) return watch;
    watch = createWatch();
    if (typeof WeakRef === "function") watch.ref = new WeakRef(pc);
    watchedConnections.set(pc, watch);
    return watch;
  }

  function endFlow(flow, stoppedKind) {
    flow.previous = Object.create(null);
    flow.primed = false;
    if (!flow.sending) return;
    flow.sending = false;
    post(stoppedKind);
  }

  function endFlows(watch) {
    endFlow(watch.send, "audio-send-stopped");
    endFlow(watch.recv, "audio-recv-stopped");
  }

  function dropPoll(watch) {
    var next = [];
    for (var i = 0; i < pollList.length; i++) {
      if (pollList[i] !== watch) next.push(pollList[i]);
    }
    pollList = next;
    if (pollList.length === 0 && statsTimer !== null) {
      cancelInterval.call(globalThis, statsTimer);
      statsTimer = null;
    }
  }

  function disarm(watch) {
    var was = watch.armed;
    watch.armed = false;
    if (was) watch.gen += 1;
    watch.pending = false;
    endFlows(watch);
    if (was) dropPoll(watch);
  }

  function readAudioCounts(report, type, field) {
    var counts = [];
    if (!report || typeof report.forEach !== "function") return counts;
    report.forEach(function (stat, key) {
      try {
        if (!stat || stat.type !== type) return;
        var mediaKind = typeof stat.kind === "string" ? stat.kind : stat.mediaType;
        if (mediaKind !== "audio") return;
        var value = stat[field];
        if (!finiteCount(value)) return;
        var id = typeof stat.id === "string" && stat.id ? stat.id : "";
        if (!id && typeof key === "string") id = key;
        counts.push({ id: id, value: value });
      } catch (e) {
        // 1 件が読めなくても、ほかの統計は見る。
      }
    });
    return counts;
  }

  function notePackets(flow, counts, startedKind, stoppedKind) {
    var next = Object.create(null);
    var increased = false;
    for (var i = 0; i < counts.length; i++) {
      var id = counts[i].id || "#" + i;
      var value = counts[i].value;
      next[id] = value;
      if (!flow.primed) continue;
      var before = flow.previous[id];
      if (typeof before !== "number") {
        if (value > 0) increased = true;
      } else if (value > before) {
        increased = true;
      }
    }
    if (!flow.primed) {
      flow.primed = true;
      flow.previous = next;
      return;
    }
    if (increased) {
      if (!flow.sending) post(startedKind);
      flow.sending = true;
    } else if (flow.sending) {
      flow.sending = false;
      post(stoppedKind);
    }
    flow.previous = next;
  }

  function applyReport(watch, report) {
    notePackets(
      watch.send,
      readAudioCounts(report, "outbound-rtp", "packetsSent"),
      "audio-send-started",
      "audio-send-stopped"
    );
    notePackets(
      watch.recv,
      readAudioCounts(report, "inbound-rtp", "packetsReceived"),
      "audio-recv-started",
      "audio-recv-stopped"
    );
  }

  function peerOf(watch) {
    if (!watch.ref || typeof watch.ref.deref !== "function") return null;
    try {
      return watch.ref.deref() || null;
    } catch (e) {
      return null;
    }
  }

  function requestStats(watch) {
    if (watch.pending || !watch.armed) return;
    var pc = peerOf(watch);
    if (!pc || pc.connectionState !== "connected") return;
    var gen = watch.gen;
    var pending;
    try {
      pending = pc.getStats();
    } catch (e) {
      return;
    }
    // getStats の中で切断されたら、その応答は見ない。
    if (gen !== watch.gen || !watch.armed) return;
    if (!pending || typeof pending.then !== "function") return;
    watch.pending = true;
    Promise.resolve(pending).then(
      function (report) {
        if (gen !== watch.gen) return;
        watch.pending = false;
        var current = peerOf(watch);
        if (!current || current.connectionState !== "connected" || !watch.armed) return;
        try {
          applyReport(watch, report);
        } catch (e) {
          // 統計の形が違っても、次の取得は続ける。
        }
      },
      function () {
        if (gen !== watch.gen) return;
        watch.pending = false;
      }
    );
  }

  function pollAll() {
    var current = pollList.slice();
    for (var i = 0; i < current.length; i++) {
      var watch = current[i];
      var pc = peerOf(watch);
      if (!pc || pc.connectionState !== "connected") {
        disarm(watch);
        continue;
      }
      try {
        requestStats(watch);
      } catch (e) {
        // 1 件の失敗で、ほかの接続の取得は止めない。
      }
    }
    var next = [];
    for (var j = 0; j < current.length; j++) {
      var kept = current[j];
      var keptPc = peerOf(kept);
      if (kept.armed && keptPc && keptPc.connectionState === "connected") next.push(kept);
    }
    pollList = next;
    if (next.length === 0) {
      if (statsTimer !== null) {
        cancelInterval.call(globalThis, statsTimer);
        statsTimer = null;
      }
      return;
    }
    if (statsTimer === null) ensureTimer();
  }

  function ensureTimer() {
    if (statsTimer !== null) return;
    statsTimer = scheduleInterval.call(globalThis, pollAll, STATS_INTERVAL_MS);
  }

  function arm(watch) {
    if (watch.armed) return;
    if (!watch.ref) return;
    var pc = peerOf(watch);
    if (!pc || pc.connectionState !== "connected") return;
    watch.armed = true;
    pollList.push(watch);
    try {
      ensureTimer();
      requestStats(watch);
    } catch (e) {
      watch.armed = false;
      watch.gen += 1;
      watch.pending = false;
      dropPoll(watch);
    }
  }

  function reportConnection(pc) {
    if (!pc || typeof pc !== "object") return;
    var stateName;
    try {
      stateName = pc.connectionState;
    } catch (e) {
      return;
    }
    if (typeof stateName !== "string" || !RTC_STATES[stateName]) return;
    var watch;
    try {
      watch = watchFor(pc);
    } catch (e) {
      return;
    }
    if (stateName !== watch.lastRtc) {
      watch.lastRtc = stateName;
      post("rtc-" + stateName);
    }
    if (stateName === "connected") arm(watch);
    else disarm(watch);
  }

  function watchPeerConnection(pc) {
    pc.addEventListener("connectionstatechange", function () {
      reportConnection(this);
    });
    reportConnection(pc);
  }

  function wrapPrototypeMethod(ctor, name, factory) {
    if (!ctor || !ctor.prototype) return;
    var desc;
    try {
      desc = Object.getOwnPropertyDescriptor(ctor.prototype, name);
    } catch (e) {
      return;
    }
    if (!desc || typeof desc.value !== "function") return;
    var wrapped = factory(desc.value);
    try {
      Object.defineProperty(ctor.prototype, name, {
        configurable: true,
        enumerable: !!desc.enumerable,
        writable: true,
        value: wrapped,
      });
    } catch (e) {
      try {
        ctor.prototype[name] = wrapped;
      } catch (e2) {
        // 上書きできないメソッドは、包まずに残す。
      }
    }
  }

  function senderHasAudio(sender) {
    try {
      return isAudioTrack(sender && sender.track);
    } catch (e) {
      return false;
    }
  }

  function wrapAddTrack(original) {
    return function () {
      var sender = original.apply(this, arguments);
      try {
        if (senderHasAudio(sender)) post("audio-track-added");
      } catch (e) {
        // 記録に失敗しても、ページへは送信側を返す。
      }
      return sender;
    };
  }

  function wrapAddTransceiver(original) {
    return function () {
      var transceiver = original.apply(this, arguments);
      try {
        if (senderHasAudio(transceiver && transceiver.sender)) post("audio-track-added");
      } catch (e) {
        // 記録に失敗しても、ページへはトランシーバを返す。
      }
      return transceiver;
    };
  }

  function wrapRemoveTrack(original) {
    return function (sender) {
      var had = senderHasAudio(sender);
      var result = original.apply(this, arguments);
      try {
        if (had && !senderHasAudio(sender)) post("audio-track-removed");
      } catch (e) {
        // 記録に失敗しても、removeTrack の結果は返す。
      }
      return result;
    };
  }

  function wrapReplaceTrack(original) {
    return function () {
      var sender = this;
      var had = senderHasAudio(sender);
      var pending = original.apply(sender, arguments);
      if (!pending || typeof pending.then !== "function") return pending;
      return pending.then(function (value) {
        try {
          var has = senderHasAudio(sender);
          if (had && !has) post("audio-track-removed");
          else if (!had && has) post("audio-track-added");
        } catch (e) {
          // 記録に失敗しても、置換の完了はページへ返す。
        }
        return value;
      });
    };
  }

  function wrapClose(original) {
    return function () {
      var result = original.apply(this, arguments);
      try {
        // close() は connectionState を closed にするが、イベントは出さない。
        reportConnection(this);
      } catch (e) {
        // 記録に失敗しても、切断そのものは終わっている。
      }
      return result;
    };
  }

  var OriginalPC = window.RTCPeerConnection;
  if (typeof OriginalPC === "function") {
    wrapPrototypeMethod(OriginalPC, "addTrack", wrapAddTrack);
    wrapPrototypeMethod(OriginalPC, "addTransceiver", wrapAddTransceiver);
    wrapPrototypeMethod(OriginalPC, "removeTrack", wrapRemoveTrack);
    wrapPrototypeMethod(OriginalPC, "close", wrapClose);
    window.RTCPeerConnection = new Proxy(OriginalPC, {
      construct: function (target, args, newTarget) {
        var pc = Reflect.construct(target, args, newTarget);
        try {
          watchPeerConnection(pc);
        } catch (e) {
          // 生成自体は失敗させない。
        }
        return pc;
      },
    });
  }

  var OriginalSender = window.RTCRtpSender;
  if (typeof OriginalSender === "function") {
    wrapPrototypeMethod(OriginalSender, "replaceTrack", wrapReplaceTrack);
  }
})();
