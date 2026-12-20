// 対象のページの中（MAIN）で、getUserMedia が返した音声トラックと、
// connectionState が connected の RTCPeerConnection を数える。
// ページへ返す値は、マイクの数と接続中の数だけ。
// ほかのスクリプトが立てた旗では戻らない。包んだ関数の印があるときだけ、再入を避ける。

(function () {
  var MARK = "kiroscribe-meeting-signals";
  var POLL_MS = 500;
  var HEARTBEAT_MS = 5000;
  // ページと世界を共有するため、文字列の旗はほかのスクリプトも立てられる。
  // 印は、この拡張機能が包んだ関数だけに付ける。
  var WRAPPED = Symbol.for("kiroscribe-meeting-signals.wrapped");

  function isWrapped(fn) {
    return typeof fn === "function" && fn[WRAPPED] === true;
  }

  function markWrapped(fn) {
    try {
      Object.defineProperty(fn, WRAPPED, { value: true });
    } catch (error) {
      fn[WRAPPED] = true;
    }
    return fn;
  }

  function installMeetingSignals(root) {
    if (!root) return;
    var devices = root.navigator && root.navigator.mediaDevices;
    var currentGetUserMedia = devices && devices.getUserMedia;
    var CurrentPeerConnection = root.RTCPeerConnection;
    // 自分が包んだ関数が、まだその場所にあるときだけ戻る。
    if (isWrapped(currentGetUserMedia)) return;
    if (typeof currentGetUserMedia !== "function" && isWrapped(CurrentPeerConnection)) return;

    var tracks = new Set();
    var connections = new Set();
    var publishedMic = 0;
    var publishedConn = 0;
    var lastHeartbeat = 0;

    function post(micCount, connectionCount) {
      root.postMessage({ source: MARK, micCount: micCount, connectionCount: connectionCount }, "*");
    }

    function countMics() {
      var count = 0;
      tracks.forEach(function (track) {
        if (track && track.kind === "audio" && track.readyState !== "ended") count += 1;
        else tracks.delete(track);
      });
      return count;
    }

    function countConnections() {
      var count = 0;
      connections.forEach(function (ref) {
        var pc = ref.deref ? ref.deref() : ref;
        if (!pc) {
          connections.delete(ref);
          return;
        }
        if (pc.connectionState === "connected") count += 1;
      });
      return count;
    }

    function publish(force) {
      var micCount = countMics();
      var connectionCount = countConnections();
      var now = root.performance.now();
      var changed = micCount !== publishedMic || connectionCount !== publishedConn;
      var heartbeat = micCount >= 1 && now - lastHeartbeat >= HEARTBEAT_MS;
      if (!force && !changed && !heartbeat) return;
      publishedMic = micCount;
      publishedConn = connectionCount;
      if (micCount >= 1) lastHeartbeat = now;
      post(micCount, connectionCount);
    }

    function watchTrack(track) {
      if (!track || track.kind !== "audio" || tracks.has(track)) return;
      tracks.add(track);
      if (typeof track.addEventListener === "function") {
        track.addEventListener("ended", function () {
          publish(false);
        });
      }
    }

    function watchStream(stream) {
      if (!stream || typeof stream.getTracks !== "function") return;
      stream.getTracks().forEach(watchTrack);
      publish(false);
    }

    function watchConnection(pc) {
      if (!pc) return;
      var ref = typeof root.WeakRef === "function" ? new root.WeakRef(pc) : { deref: function () { return pc; } };
      connections.add(ref);
      if (typeof pc.addEventListener === "function") {
        pc.addEventListener("connectionstatechange", function () {
          publish(false);
        });
      }
      publish(false);
    }

    if (devices && typeof currentGetUserMedia === "function") {
      var originalGetUserMedia = currentGetUserMedia.bind(devices);
      devices.getUserMedia = markWrapped(function (constraints) {
        return originalGetUserMedia(constraints).then(function (stream) {
          watchStream(stream);
          return stream;
        });
      });
    }

    if (typeof CurrentPeerConnection === "function" && !isWrapped(CurrentPeerConnection)) {
      var WrappedPeerConnection = markWrapped(function () {
        var pc = Reflect.construct(CurrentPeerConnection, arguments, new.target || WrappedPeerConnection);
        watchConnection(pc);
        return pc;
      });
      WrappedPeerConnection.prototype = CurrentPeerConnection.prototype;
      // 静的メソッド（generateCertificate など）を、包んだあとも残す。
      Object.setPrototypeOf(WrappedPeerConnection, CurrentPeerConnection);
      root.RTCPeerConnection = WrappedPeerConnection;
    }

    // 古いコピーは、この旗があると包まずに戻る。判定には使わない。
    root.__kiroscribeMeetingSignals = true;

    root.setInterval(function () {
      publish(false);
    }, POLL_MS);

    return { publish: publish, countMics: countMics, countConnections: countConnections };
  }

  rootExport(installMeetingSignals);

  function rootExport(install) {
    var root = typeof globalThis !== "undefined" ? globalThis : self;
    root.installMeetingSignals = install;
    if (!root.KIROSCRIBE_MEETING_SIGNALS_TEST) install(root);
  }
})();
