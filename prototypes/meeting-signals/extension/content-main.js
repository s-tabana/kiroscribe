// 対象ページの getUserMedia と RTCPeerConnection を包む。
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

  var OriginalPC = window.RTCPeerConnection;
  if (typeof OriginalPC === "function") {
    function watchPeerConnection(pc) {
      var last = "";
      function report() {
        var state = pc.connectionState;
        if (typeof state !== "string" || state === last || !RTC_STATES[state]) return;
        last = state;
        post("rtc-" + state);
      }
      pc.addEventListener("connectionstatechange", report);
      report();
    }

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
})();
