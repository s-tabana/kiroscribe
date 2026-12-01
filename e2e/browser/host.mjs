// ブラウザが起動する Native Messaging のホストの代わり。
// 標準出力へ書くとブラウザとの通信が壊れるので、届いた通知だけをログへ追記する。
// 1 件は 1 回の write で改行まで書く。読む側は、改行で終わる行だけを解釈する。

import fs from "node:fs";

const logPath = process.env.KIROSCRIBE_BROWSER_E2E_LOG;
if (!logPath) {
  process.stderr.write("通知のログの場所がありません\n");
  process.exit(2);
}

const fd = fs.openSync(logPath, "a", 0o644);
let pending = Buffer.alloc(0);
const MAX = 1024 * 1024;

function take() {
  while (pending.length >= 4) {
    const length = pending.readUInt32LE(0);
    if (length > MAX) {
      process.stderr.write("通知が 1MB を超えています\n");
      process.exit(2);
    }
    if (pending.length < 4 + length) return;
    const body = pending.subarray(4, 4 + length);
    pending = Buffer.from(pending.subarray(4 + length));
    fs.writeSync(fd, Buffer.concat([body, Buffer.from("\n")]));
  }
}

process.stdin.on("data", (chunk) => {
  pending = Buffer.concat([pending, chunk]);
  take();
});

process.stdin.on("end", () => {
  try {
    fs.closeSync(fd);
  } catch {
    // すでに閉じている
  }
  process.exit(0);
});

process.stdin.on("error", () => {
  process.exit(0);
});

process.stdin.resume();
