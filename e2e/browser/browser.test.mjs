// 配布と同じ拡張機能を本物のブラウザに入れ、模擬の会議ページで通知がホストまで届くかを確かめる。
// Linux だけで動く。アプリの E2E（e2e/run.mjs）とは別に起動する。

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { after, before, test } from "node:test";
import {
  GECKODRIVER_VERSION,
  exercise,
  firefoxBinary,
  geckodriverBinary,
  redact,
  saveFailure,
  startChromium,
  startFirefox,
  startMeetServer,
  summarize,
  zenBinary,
} from "./harness.mjs";

const onLinux = process.platform === "linux";
const linuxOnly = onLinux ? {} : { skip: "Linux で Firefox と Chromium を動かして確かめる" };

let server;
let driver;
let firefox;
let chromium;

function safeLine(text) {
  const line = String(text ?? "").split("\n")[0].trim();
  if (line.includes("/home/") || line.includes("/Users/") || line.includes("\\Users\\")) return "";
  return line;
}

before(async () => {
  server = await startMeetServer();
  if (!onLinux) return;
  driver = await geckodriverBinary();
  firefox = await firefoxBinary();
  const firefoxVersion = spawnSync(firefox, ["--version"], { encoding: "utf8" });
  const firefoxLine = safeLine(firefoxVersion.stdout);
  if (firefoxLine) console.log(firefoxLine);
  console.log(`geckodriver ${GECKODRIVER_VERSION}`);
  let imported;
  try {
    imported = await import("playwright");
  } catch {
    throw new Error("Playwright がありません。e2e/browser で npm ci を実行してください");
  }
  chromium = imported.chromium;
  let executable;
  try {
    executable = chromium.executablePath();
  } catch {
    executable = "";
  }
  if (!executable || !fs.existsSync(executable)) {
    throw new Error("Playwright の Chromium がありません。e2e/browser で npx playwright install chromium を実行してください");
  }
  const chrome = spawnSync(executable, ["--version"], { encoding: "utf8" });
  const chromeLine = safeLine(chrome.stdout);
  if (chromeLine) console.log(chromeLine);
}, { timeout: 180_000 });

after(async () => {
  await server?.close();
});

async function runCase(name, start) {
  const session = await start();
  try {
    const messages = await exercise(session, server.url);
    console.log(`${name}: ${summarize(messages)}`);
  } catch (error) {
    let log = "";
    try {
      log = fs.readFileSync(session.logPath, "utf8");
    } catch {
      // 通知のログが無い
    }
    saveFailure(name, error, `${session.browserNote()}\n${log}`.slice(-8_000));
    throw error;
  } finally {
    await session.dispose();
  }
}

test(
  "[MTG-043][MTG-177][MTG-178][MTG-179] Firefox に署名した xpi を常設で入れると、hello と page-start と mics の 1 と 0 と tab-closed が届く",
  { ...linuxOnly, timeout: 180_000 },
  async () => {
    await runCase("firefox-signed", () => startFirefox({ mode: "signed", binary: firefox, driver }));
  },
);

test(
  "[MTG-043][MTG-177][MTG-178][MTG-179] ソースを Firefox に一時で入れると、hello と page-start と mics の 1 と 0 と tab-closed が届く",
  { ...linuxOnly, timeout: 180_000 },
  async () => {
    await runCase("firefox-source", () => startFirefox({ mode: "source", binary: firefox, driver }));
  },
);

test(
  "[MTG-043][MTG-177][MTG-178][MTG-179] 配布と同じフォルダを Chromium に読むと、hello と page-start と mics の 1 と 0 と tab-closed が届く",
  { ...linuxOnly, timeout: 180_000 },
  async () => {
    await runCase("chromium", () => startChromium(chromium));
  },
);

test("Zen は参考の確認で、結果では失敗にしない", { ...linuxOnly, timeout: 180_000 }, async () => {
  const binary = zenBinary();
  if (!binary) {
    console.log("Zen は無いので、参考の確認はしなかった");
    return;
  }
  const session = await startFirefox({ mode: "signed", binary, driver });
  try {
    const messages = await exercise(session, server.url);
    console.log(`Zen: ${summarize(messages)}`);
  } catch (error) {
    console.log(`Zen の参考の確認は失敗にしない。${redact(error?.message ?? error)}`);
  } finally {
    await session.dispose();
  }
});
