// 中断時の終了状態を親プロセスから調べる。
import fs from "node:fs";
import path from "node:path";
import { App, Workspace } from "../app.mjs";
import { startFirefox } from "../../browser/harness.mjs";

const dir = process.env.DRIVER_DIR;
const driver = path.join(import.meta.dirname, "mock-driver.mjs");
process.env.TAURI_DRIVER = driver;
// ブラウザの作業フォルダも、このテストの終了後にまとめて消す。
const mkdtemp = fs.mkdtempSync;
fs.mkdtempSync = (prefix) => mkdtemp(path.join(dir, path.basename(prefix)));

const app = await App.launch(new Workspace(dir), { waitForMain: process.env.FAIL_AT === "window" }).catch((error) => {
  if (!process.env.FAIL_AT || !error.message.includes("起動失敗")) throw error;
  fs.writeFileSync(path.join(dir, "failed"), String(process.pid));
  setInterval(() => {}, 1000);
  return new Promise(() => {});
});
const firefox = await startFirefox({ binary: "firefox", driver });
await firefox.open();
fs.writeFileSync(path.join(dir, "ready"), String(process.pid));
if (process.env.STOP_DRIVERS) {
  await app.stop();
  await firefox.dispose();
  process.exit(0);
}
if (process.env.EXIT_CODE) process.exit(Number(process.env.EXIT_CODE));
