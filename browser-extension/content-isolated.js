// MAIN の世界から届いた数だけを、背景のスクリプトへ渡す。
// URL、題、音声は見ない。ページの開始は、このスクリプトの読み込みで知らせる。
// 受け手は window にする。Firefox の content script では、globalThis と window は別のオブジェクトである。

(function () {
  var MARK = "kiroscribe-meeting-signals";
  var root = typeof globalThis !== "undefined" ? globalThis : self;
  var api = root.chrome || root.browser;
  var pageWindow = typeof window !== "undefined" ? window : root;
  // document_start で、この時点の addEventListener を先に取る。
  var addMessageListener = pageWindow.addEventListener;

  function isCount(value) {
    return Number.isInteger(value) && value >= 0 && value <= Number.MAX_SAFE_INTEGER;
  }

  function send(message) {
    if (!api || !api.runtime || typeof api.runtime.sendMessage !== "function") return;
    try {
      api.runtime.sendMessage(message, function () {
        // 失敗は lastError に入る。読まないと、未処理のエラーとして残る。
        var failure = api.runtime.lastError;
        if (failure) return;
      });
    } catch (error) {
      // 拡張機能を読み込み直した直後は、送り先が無い。
    }
  }

  function forward(event) {
    if (!event || event.source !== pageWindow) return;
    var data = event.data;
    if (!data || data.source !== MARK) return;
    if (!isCount(data.micCount) || !isCount(data.connectionCount)) return;
    send({ type: "mics", micCount: data.micCount, connectionCount: data.connectionCount });
  }

  if (!root.KIROSCRIBE_MEETING_SIGNALS_TEST) {
    if (typeof addMessageListener === "function") {
      addMessageListener.call(pageWindow, "message", forward);
    }
    send({ type: "page-start" });
  }

  root.forwardMeetingSignal = forward;
})();
