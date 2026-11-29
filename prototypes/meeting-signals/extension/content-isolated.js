// MAIN から届いた種類だけを、サービスワーカーへ渡す。
(function () {
  "use strict";

  var MARK = "kiroscribe-proto-meeting-signals";
  var KINDS = {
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

  window.addEventListener("message", function (event) {
    if (event.source !== window) return;
    var data = event.data;
    if (!data || data.source !== MARK || typeof data.kind !== "string") return;
    if (!KINDS[data.kind]) return;
    chrome.runtime.sendMessage({ kind: data.kind });
  });
})();
