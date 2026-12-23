// Chrome か Edge をテスト用のプロファイルで起動し、架空のページの履歴とブックマークを作る。
// 使い方: node browser_profile.mjs <ブラウザの実行ファイル> <ユーザーデータのフォルダ>
// 作り終えたら {"origin": "..."} を 1 行で出力し、標準入力が閉じるまでブラウザを起動したままにする。
// 標準入力が閉じる前にブラウザが終了したら、エラーで終了する。
// ネットワークの外への接続はしない（ページは、このプログラムが 127.0.0.1 で返す）。

import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const [executable, userData] = process.argv.slice(2);
const PAGES = {
  "/expense": "架空の経費の申請",
  "/travel": "架空の出張の手引き",
};
const TIMEOUT_MS = 60_000;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function until(what, check) {
  const deadline = Date.now() + TIMEOUT_MS;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`${what}を待てませんでした`);
    await sleep(200);
  }
}

class DevTools {
  constructor(url) {
    this.next = 0;
    this.pending = new Map();
    this.socket = new WebSocket(url);
    this.socket.addEventListener("message", ({ data }) => {
      const message = JSON.parse(data);
      const waiting = this.pending.get(message.id);
      if (!waiting) return;
      this.pending.delete(message.id);
      if (message.error) waiting.reject(new Error(JSON.stringify(message.error)));
      else waiting.resolve(message.result);
    });
  }

  async open() {
    await new Promise((resolve, reject) => {
      this.socket.addEventListener("open", resolve, { once: true });
      this.socket.addEventListener("error", () => reject(new Error("DevTools に接続できません")), { once: true });
    });
  }

  send(method, params = {}, sessionId = undefined) {
    const id = ++this.next;
    this.socket.send(JSON.stringify({ id, method, params, sessionId }));
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      setTimeout(() => reject(new Error(`${method} の応答がありません`)), TIMEOUT_MS).unref();
    });
  }

  async evaluate(sessionId, expression) {
    const { result, exceptionDetails } = await this.send(
      "Runtime.evaluate",
      { expression, awaitPromise: true, returnByValue: true },
      sessionId,
    );
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  }

  // 新しいタブで url を開き、読み込みが終わるまで待つ。
  async visit(url) {
    const { targetId } = await this.send("Target.createTarget", { url: "about:blank" });
    const { sessionId } = await this.send("Target.attachToTarget", { targetId, flatten: true });
    const navigated = await this.send("Page.navigate", { url }, sessionId);
    if (navigated.errorText) throw new Error(`${url} を開けません: ${navigated.errorText}`);
    await until("ページの読み込み", () =>
      this.evaluate(sessionId, "location.href !== 'about:blank' && document.readyState === 'complete'"),
    );
    return sessionId;
  }
}

const server = http.createServer((request, response) => {
  const title = PAGES[request.url] ?? "ほかのページ";
  response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
  response.end(`<!doctype html><meta charset="utf-8"><title>${title}</title><p>${title}</p>`);
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const origin = `http://127.0.0.1:${server.address().port}`;

const browser = spawn(
  executable,
  [
    "--headless=new",
    `--user-data-dir=${userData}`,
    "--remote-debugging-port=0",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-sync",
    "--disable-background-networking",
    "about:blank",
  ],
  { stdio: "ignore" },
);
const exited = new Promise((resolve) => browser.once("exit", resolve));

try {
  const portFile = path.join(userData, "DevToolsActivePort");
  const [port, endpoint] = await until("DevTools のポート", () => {
    if (!fs.existsSync(portFile)) return null;
    const lines = fs.readFileSync(portFile, "utf8").trim().split("\n");
    return lines.length === 2 ? lines : null;
  });
  const devtools = new DevTools(`ws://127.0.0.1:${port}${endpoint}`);
  await devtools.open();

  for (const page of Object.keys(PAGES)) await devtools.visit(`${origin}${page}#section`);

  const bookmarks = await devtools.visit("chrome://bookmarks/");
  await until("ブックマークの API", () => devtools.evaluate(bookmarks, "typeof chrome.bookmarks?.create === 'function'"));
  await devtools.evaluate(
    bookmarks,
    `(async () => {
      const folder = await chrome.bookmarks.create({ parentId: "1", title: "架空の経理" });
      await chrome.bookmarks.create({ parentId: folder.id, title: "架空の経費の手順", url: "${origin}/manual" });
    })()`,
  );

  console.log(JSON.stringify({ origin }));
  await new Promise((resolve, reject) => {
    process.stdin.on("end", resolve);
    process.stdin.resume();
    exited.then(() => reject(new Error("ブラウザが先に終了しました")));
  });
  await devtools.send("Browser.close").catch(() => {});
  await Promise.race([exited, sleep(20_000)]);
} finally {
  browser.kill();
  server.closeAllConnections();
  server.close();
}
process.exit(0);
