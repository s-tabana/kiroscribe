// MAIN の世界から届いた数だけを、背景のスクリプトへ渡す。
// URL、題、音声は見ない。ページの開始は、このスクリプトの読み込みで知らせる。

(function () {
  var MARK = "kiroscribe-meeting-signals";
  var root = typeof globalThis !== "undefined" ? globalThis : self;
  var api = root.chrome || root.browser;

  function isCount(value) {
    return Number.isInteger(value) && value >= 0 && value <= Number.MAX_SAFE_INTEGER;
  }

  function forward(event) {
    if (!event || event.source !== root) return;
    var data = event.data;
    if (!data || data.source !== MARK) return;
    if (!isCount(data.micCount) || !isCount(data.connectionCount)) return;
    api.runtime.sendMessage({ type: "mics", micCount: data.micCount, connectionCount: data.connectionCount });
  }

  if (!root.KIROSCRIBE_MEETING_SIGNALS_TEST) {
    root.addEventListener("message", forward);
    api.runtime.sendMessage({ type: "page-start" });
  }

  root.forwardMeetingSignal = forward;
})();
