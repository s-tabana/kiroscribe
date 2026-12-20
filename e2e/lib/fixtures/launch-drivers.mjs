// 中断時の終了状態を親プロセスから調べる。
import fs from "node:fs";
import path from "node:path";
import { App, Workspace, writeFileAtomic } from "../app.mjs";
import { startFirefox } from "../../browser/harness.mjs";

const dir = process.env.DRIVER_DIR;
const driver = path.join(import.meta.dirname, "mock-driver.mjs");
process.env.TAURI_DRIVER = driver;
// ブラウザの作業フォルダも、このテストの終了後にまとめて消す。
const mkdtemp = fs.mkdtempSync;
fs.mkdtempSync = (prefix) => mkdtemp(path.join(dir, path.basename(prefix)));

// 並列実行中に別のテストへ接続しないよう、模擬ドライバーが確保した番号を使う。
const request = globalThis.fetch;
let active = "app";
globalThis.fetch = async (url, init) => {
  const target = new URL(url);
  target.port = fs.readFileSync(path.join(dir, active), "utf8");
  return request(target, init);
};

const app = await App.launch(new Workspace(dir), { waitForMain: process.env.FAIL_AT === "window" }).catch((error) => {
  if (!process.env.FAIL_AT || !error.message.includes("起動失敗")) throw error;
  writeFileAtomic(path.join(dir, "failed"), String(process.pid));
  setInterval(() => {}, 1000);
  return new Promise(() => {});
});
active = "firefox";
const firefox = await startFirefox({ binary: "firefox", driver });
await firefox.open();
writeFileAtomic(path.join(dir, "ready"), String(process.pid));
if (process.env.STOP_DRIVERS) {
  active = "app";
  await app.stop();
  active = "firefox";
  await firefox.dispose();
  process.exit(0);
}
if (process.env.EXIT_CODE) process.exit(Number(process.env.EXIT_CODE));
