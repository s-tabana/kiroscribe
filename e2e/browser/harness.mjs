// 本物のブラウザへ拡張機能を入れ、模擬の会議ページで通知を読むための共通の処理。
// ブラウザごとの起動は browser.test.mjs にある。

import { createHash } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import https from "node:https";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromiumIdFromKey } from "../../scripts/check-browser-extension.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
export const ROOT = path.resolve(HERE, "../..");
export const EXTENSION_DIR = path.join(ROOT, "browser-extension");
export const HOST_SOURCE = path.join(HERE, "host.mjs");
export const HOST_NAME = "dev.kiroscribe.meeting_signals";
export const MEET_HOST = "meet.google.com";
export const ROOM_MARKER = "kiroscribe-e2e-room";
export const TITLE_MARKER = "kiroscribe-e2e-title";
export const GECKODRIVER_VERSION = "0.37.1";
const GECKODRIVER_SHA256 = "e815130ea95983e162ae91843b48d3a3ce991735635fce83a647afde21e09f7e";
const GECKODRIVER_URL = `https://github.com/mozilla/geckodriver/releases/download/v${GECKODRIVER_VERSION}/geckodriver-v${GECKODRIVER_VERSION}-linux64.tar.gz`;
const FIREFOX_VERSION = "160.0.1";
const FIREFOX_SHA256 = "844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119";
const FIREFOX_URL = `https://archive.mozilla.org/pub/firefox/releases/${FIREFOX_VERSION}/linux-x86_64/en-US/firefox-${FIREFOX_VERSION}.tar.xz`;
const SOURCE_FILES = ["manifest.json", "content-main.js", "content-isolated.js", "service-worker.js"];

const PAGE = `<!doctype html>
<meta charset="utf-8">
<title>${TITLE_MARKER}</title>
<p>meeting</p>
`;

const cleanups = new Set();

function syncCleanup() {
  for (const cleanup of cleanups) {
    try {
      cleanup();
    } catch {
      // プロセスの終了時は、残ったものだけを止める
    }
  }
}

process.on("exit", syncCleanup);

export function redact(text) {
  return String(text)
    .replace(/\/home\/[^/\s'"]+/g, "/home/<user>")
    .replace(/\/Users\/[^/\s'"]+/g, "/Users/<user>")
    .replace(/[A-Za-z]:\\Users\\[^\\\s'"]+/g, "C:\\\\Users\\\\<user>");
}

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function shQuote(value) {
  return `'${String(value).replaceAll("'", `'\\''`)}'`;
}

export function readManifest() {
  return JSON.parse(fs.readFileSync(path.join(EXTENSION_DIR, "manifest.json"), "utf8"));
}

export function extensionIds() {
  const manifest = readManifest();
  const firefox = manifest.browser_specific_settings?.gecko?.id;
  if (firefox !== "meeting-signals@kiroscribe.invalid") {
    throw new Error("Firefox 系の拡張機能の ID を読めません");
  }
  if (typeof manifest.key !== "string") throw new Error("Chromium 系の拡張機能の key を読めません");
  return { firefox, chromium: chromiumIdFromKey(manifest.key), version: manifest.version };
}

export function parseLog(text) {
  const messages = [];
  const problems = [];
  // 末尾に改行が無い行は、書きかけとして次の読みで解釈する。
  const lines = text.split("\n").slice(0, -1);
  for (const line of lines) {
    if (line === "") continue;
    try {
      messages.push(JSON.parse(line));
    } catch {
      problems.push("通知の行を JSON として読めません");
    }
  }
  return { messages, problems };
}

function sameKeys(message, keys) {
  const actual = Object.keys(message).sort();
  const expected = [...keys].sort();
  return actual.length === expected.length && actual.every((key, index) => key === expected[index]);
}

function isId(value) {
  return Number.isInteger(value) && value >= 0;
}

/**
 * ホストへ届いた通知が、hello、page-start、mics の 1 のあと 0、tab-closed になっているかを返す。
 * 問題が無ければ空の配列。
 */
export function signalProblems(messages, { version, forbidden }) {
  const problems = [];
  const serialized = JSON.stringify(messages);
  for (const marker of forbidden) {
    if (serialized.includes(marker)) problems.push("通知に、ページのパスか題が入っています");
  }
  if (serialized.includes("http://") || serialized.includes("https://")) {
    problems.push("通知に URL が入っています");
  }

  for (const message of messages) {
    if (!message || typeof message !== "object") {
      problems.push("通知の形が違います");
      continue;
    }
    if (message.kind === "hello" && !sameKeys(message, ["kind", "version"])) {
      problems.push("hello の欄が決まっていません");
    }
    if (message.kind === "hello" && message.version !== version) {
      problems.push("hello の版が、同梱の manifest と違います");
    }
    if (message.host !== undefined && message.host !== MEET_HOST) {
      problems.push("対象外のホスト名の通知が届きました");
    }
  }

  const helloIndex = messages.findIndex((message) => message?.kind === "hello");
  const startIndex = messages.findIndex(
    (message) => message?.kind === "page-start" && message.host === MEET_HOST && message.frameId === 0,
  );
  if (helloIndex === -1) problems.push("hello が届いていません");
  if (startIndex === -1) problems.push("page-start が届いていません");
  if (helloIndex !== -1 && startIndex !== -1 && helloIndex > startIndex) {
    problems.push("hello が page-start より前にありません");
  }

  const start = startIndex === -1 ? null : messages[startIndex];
  if (start && (!sameKeys(start, ["kind", "tabId", "frameId", "host"]) || !isId(start.tabId) || !isId(start.frameId))) {
    problems.push("page-start の欄が決まっていません");
  }

  const tabId = start?.tabId;
  const micOnIndex = messages.findIndex(
    (message, index) =>
      index > startIndex &&
      message?.kind === "mics" &&
      message.tabId === tabId &&
      message.host === MEET_HOST &&
      message.micCount === 1,
  );
  if (start && micOnIndex === -1) problems.push("mics の 1 が届いていません");
  const micOn = micOnIndex === -1 ? null : messages[micOnIndex];
  if (micOn && (!sameKeys(micOn, ["kind", "tabId", "frameId", "host", "micCount", "connectionCount"]) || !isId(micOn.connectionCount))) {
    problems.push("mics の欄が決まっていません");
  }
  const micOff = messages.slice(micOnIndex + 1).find(
    (message) => message?.kind === "mics" && message.tabId === tabId && message.host === MEET_HOST && message.micCount === 0,
  );
  if (start && micOnIndex !== -1 && !micOff) problems.push("mics の 0 が届いていません");
  if (micOff && (!sameKeys(micOff, ["kind", "tabId", "frameId", "host", "micCount", "connectionCount"]) || !isId(micOff.connectionCount))) {
    problems.push("mics の欄が決まっていません");
  }

  const closed = messages.slice(Math.max(startIndex, 0) + 1).find(
    (message) => message?.kind === "tab-closed" && message.tabId === tabId && message.host === MEET_HOST,
  );
  if (start && !closed) problems.push("tab-closed が届いていません");
  if (closed && (!sameKeys(closed, ["kind", "tabId", "host"]) || !isId(closed.tabId))) {
    problems.push("tab-closed の欄が決まっていません");
  }
  return [...new Set(problems)];
}

export function summarize(messages) {
  return messages
    .map((message) => {
      if (!message || typeof message !== "object") return "不明";
      if (message.kind === "mics") return `mics ${message.micCount}`;
      return message.kind ?? "不明";
    })
    .join(", ");
}

export function encodeFrame(value) {
  const body = Buffer.from(JSON.stringify(value), "utf8");
  const header = Buffer.alloc(4);
  header.writeUInt32LE(body.length, 0);
  return Buffer.concat([header, body]);
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

function commandOnPath(name) {
  const found = spawnSync("which", [name], { encoding: "utf8" });
  if (found.status !== 0) return null;
  return found.stdout.trim();
}

export function removeWorkDir(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  if (fs.existsSync(dir)) throw new Error("作業フォルダを消せませんでした");
}

/** 停止の処理が失敗しても、作業フォルダは消す */
export async function disposeAll(dir, steps) {
  for (const step of steps) {
    try {
      await step();
    } catch {
      // 停止に失敗しても、作業フォルダは消す
    }
  }
  removeWorkDir(dir);
}

function registerCleanup(fn) {
  cleanups.add(fn);
  return () => cleanups.delete(fn);
}

export async function geckodriverBinary() {
  if (process.env.KIROSCRIBE_E2E_GECKODRIVER) return process.env.KIROSCRIBE_E2E_GECKODRIVER;
  const dir = path.join(os.tmpdir(), `kiroscribe-geckodriver-${GECKODRIVER_VERSION}`);
  const binary = path.join(dir, "geckodriver");
  if (fs.existsSync(binary)) return binary;
  fs.mkdirSync(dir, { recursive: true });
  const response = await fetch(GECKODRIVER_URL);
  if (!response.ok) throw new Error(`geckodriver を取得できませんでした (${response.status})`);
  const bytes = Buffer.from(await response.arrayBuffer());
  const digest = createHash("sha256").update(bytes).digest("hex");
  if (digest !== GECKODRIVER_SHA256) throw new Error("geckodriver の検証に失敗しました");
  const archive = path.join(dir, "geckodriver.tar.gz");
  fs.writeFileSync(archive, bytes);
  const extracted = spawnSync("tar", ["-xzf", archive, "-C", dir], { encoding: "utf8" });
  fs.rmSync(archive, { force: true });
  if (extracted.status !== 0) throw new Error("geckodriver を展開できませんでした");
  fs.chmodSync(binary, 0o755);
  return binary;
}

function isElf(file) {
  const fd = fs.openSync(file, "r");
  try {
    const header = Buffer.alloc(4);
    fs.readSync(fd, header, 0, 4, 0);
    return header[0] === 0x7f && header.subarray(1).toString("latin1") === "ELF";
  } finally {
    fs.closeSync(fd);
  }
}

async function downloadFirefox() {
  const dir = path.join("/var/tmp", `kiroscribe-firefox-${FIREFOX_VERSION}`);
  const binary = path.join(dir, "firefox", "firefox");
  if (fs.existsSync(binary)) return binary;
  fs.mkdirSync(dir, { recursive: true });
  const response = await fetch(FIREFOX_URL);
  if (!response.ok) throw new Error(`Firefox を取得できませんでした (${response.status})`);
  const bytes = Buffer.from(await response.arrayBuffer());
  const digest = createHash("sha256").update(bytes).digest("hex");
  if (digest !== FIREFOX_SHA256) throw new Error("Firefox の検証に失敗しました");
  const archive = path.join(dir, "firefox.tar.xz");
  fs.writeFileSync(archive, bytes);
  const extracted = spawnSync("tar", ["-xJf", archive, "-C", dir], { encoding: "utf8" });
  fs.rmSync(archive, { force: true });
  if (extracted.status !== 0 || !fs.existsSync(binary)) throw new Error("Firefox を展開できませんでした");
  return binary;
}

/** 実行ファイルの Firefox を使う。起動スクリプトだけのときは、Mozilla の 160.0.1 を取得する */
export async function firefoxBinary() {
  if (process.env.KIROSCRIBE_E2E_FIREFOX) return process.env.KIROSCRIBE_E2E_FIREFOX;
  const found = commandOnPath("firefox");
  if (found && isElf(found)) return found;
  return downloadFirefox();
}

export function zenBinary() {
  if (process.env.KIROSCRIBE_E2E_ZEN) return process.env.KIROSCRIBE_E2E_ZEN;
  return commandOnPath("zen");
}

function writeHost(dir) {
  const logPath = path.join(dir, "messages.jsonl");
  fs.writeFileSync(logPath, "");
  const script = path.join(dir, "host.mjs");
  fs.copyFileSync(HOST_SOURCE, script);
  const wrapper = path.join(dir, "host");
  fs.writeFileSync(
    wrapper,
    `#!/bin/sh\nexport KIROSCRIBE_BROWSER_E2E_LOG=${shQuote(logPath)}\nexec ${shQuote(process.execPath)} ${shQuote(script)}\n`,
    { mode: 0o755 },
  );
  fs.chmodSync(wrapper, 0o755);
  return { logPath, wrapper };
}

function writeJson(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o755 });
  fs.writeFileSync(file, `${JSON.stringify(value)}\n`, { mode: 0o644 });
  fs.chmodSync(file, 0o644);
}

function hostManifest(wrapper, ids, kind) {
  const body = {
    name: HOST_NAME,
    description: "Kiroscribe が、会議のページのマイクの数を受け取るためのプログラムです。",
    path: wrapper,
    type: "stdio",
  };
  if (kind === "firefox") body.allowed_extensions = [ids.firefox];
  else body.allowed_origins = [`chrome-extension://${ids.chromium}/`];
  return body;
}

function isolatedEnv(dir, runtimeTmp) {
  return {
    ...process.env,
    HOME: dir,
    TMPDIR: runtimeTmp,
    XDG_RUNTIME_DIR: runtimeTmp,
    XDG_CONFIG_HOME: path.join(dir, ".config"),
    XDG_CACHE_HOME: path.join(dir, ".cache"),
    XDG_DATA_HOME: path.join(dir, ".local", "share"),
  };
}

/** Chromium のソケット名は 108 バイトまでなので、実行時の一時フォルダは短いパスにする */
function runtimeTmp() {
  return fs.mkdtempSync("/tmp/ks-");
}

function collect(stream, bucket) {
  stream.setEncoding("utf8");
  stream.on("data", (chunk) => {
    bucket.text += chunk;
    if (bucket.text.length > 64_000) bucket.text = bucket.text.slice(-64_000);
  });
}

function readMessages(logPath) {
  let text = "";
  try {
    text = fs.readFileSync(logPath, "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
  return parseLog(text);
}

async function waitFor(logPath, ready, label) {
  const started = Date.now();
  let last = [];
  while (Date.now() - started < 20_000) {
    const parsed = readMessages(logPath);
    last = parsed.messages;
    if (parsed.problems.length > 0) throw new Error(parsed.problems.join("\n"));
    if (ready(last)) return last;
    await sleep(100);
  }
  throw new Error(`${label} が届いていません。届いた通知: ${summarize(last) || "なし"}`);
}

export async function startMeetServer() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-browser-e2e-"));
  const key = path.join(dir, "key.pem");
  const cert = path.join(dir, "cert.pem");
  const issued = spawnSync(
    "openssl",
    [
      "req",
      "-x509",
      "-newkey",
      "rsa:2048",
      "-keyout",
      key,
      "-out",
      cert,
      "-days",
      "2",
      "-nodes",
      "-subj",
      "/CN=meet.google.com",
      "-addext",
      "subjectAltName=DNS:meet.google.com",
    ],
    { encoding: "utf8" },
  );
  if (issued.status !== 0) {
    removeWorkDir(dir);
    throw new Error("証明書を作れませんでした");
  }
  const server = https.createServer({ key: fs.readFileSync(key), cert: fs.readFileSync(cert) }, (request, response) => {
    response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    response.end(PAGE);
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const { port } = server.address();
  const url = `https://${MEET_HOST}:${port}/${ROOM_MARKER}`;
  const unregister = registerCleanup(() => {
    server.closeAllConnections?.();
    server.close();
  });
  return {
    url,
    async close() {
      unregister();
      server.closeAllConnections?.();
      await new Promise((resolve) => server.close(() => resolve()));
      removeWorkDir(dir);
    },
  };
}

class WebDriver {
  constructor(base, id) {
    this.base = base;
    this.id = id;
  }

  async send(method, pathname, body) {
    const response = await fetch(`${this.base}${pathname}`, {
      method,
      headers: body === undefined ? undefined : { "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    let parsed = null;
    if (text) {
      try {
        parsed = JSON.parse(text);
      } catch {
        parsed = null;
      }
    }
    if (!response.ok) {
      const message = parsed?.value?.message || parsed?.message || `WebDriver が失敗しました (${response.status})`;
      throw new Error(redact(message));
    }
    return parsed?.value;
  }
}

const FIREFOX_PREFS = {
  // 名前の解決を手元へ向ける。証明書の失効確認が同じ向き先で止まらないように、失効確認は切る。
  "network.dns.forceResolve": "127.0.0.1",
  "security.OCSP.enabled": 0,
  "app.update.enabled": false,
  "extensions.update.enabled": false,
  "network.captive-portal-service.enabled": false,
  "media.navigator.streams.fake": true,
  "media.navigator.permission.disabled": true,
  "media.peerconnection.ice.obfuscate_host_addresses": false,
  "media.peerconnection.ice.loopback": true,
};

function firefoxCapabilities(binary) {
  return {
    capabilities: {
      alwaysMatch: {
        browserName: "firefox",
        acceptInsecureCerts: true,
        "moz:firefoxOptions": {
          binary,
          args: ["-headless"],
          prefs: FIREFOX_PREFS,
        },
      },
    },
  };
}

async function waitForStatus(port) {
  const started = Date.now();
  while (Date.now() - started < 15_000) {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/status`);
      if (response.ok) return;
    } catch {
      // まだ待ち受ける前
    }
    await sleep(100);
  }
  throw new Error("geckodriver が応答しません");
}

function copySource(dir) {
  const target = path.join(dir, "source");
  fs.mkdirSync(target, { recursive: true });
  for (const name of SOURCE_FILES) {
    fs.copyFileSync(path.join(EXTENSION_DIR, name), path.join(target, name));
  }
  return target;
}

/**
 * Firefox に拡張機能を入れて、会議ページを操作できる状態を返す。
 * mode が signed のときは署名した xpi を常設で、source のときはソースを一時で入れる。
 */
export async function startFirefox({ mode, binary, driver = null }) {
  if (!binary) throw new Error("Firefox の実行ファイルがありません");
  const ids = extensionIds();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-browser-e2e-"));
  const tmp = runtimeTmp();
  fs.mkdirSync(path.join(dir, "tmp"), { recursive: true });
  const { logPath, wrapper } = writeHost(dir);
  writeJson(
    path.join(dir, ".mozilla", "native-messaging-hosts", `${HOST_NAME}.json`),
    hostManifest(wrapper, ids, "firefox"),
  );
  const extensionPath = mode === "signed" ? path.join(EXTENSION_DIR, "signed", "kiroscribe-meeting-signals.xpi") : copySource(dir);
  const port = await freePort();
  const stderr = { text: "" };
  const stdout = { text: "" };
  const child = spawn(driver ?? (await geckodriverBinary()), ["--host", "127.0.0.1", "--port", String(port)], {
    detached: true,
    env: isolatedEnv(dir, tmp),
    stdio: ["ignore", "pipe", "pipe"],
  });
  collect(child.stdout, stdout);
  collect(child.stderr, stderr);
  const unregister = registerCleanup(() => {
    try {
      process.kill(-child.pid, "SIGKILL");
    } catch {
      try {
        child.kill("SIGKILL");
      } catch {
        // 終了済み
      }
    }
  });

  let client = null;
  const session = {
    logPath,
    version: ids.version,
    async open() {
      await waitForStatus(port);
      const created = await new WebDriver(`http://127.0.0.1:${port}`, "").send("POST", "/session", firefoxCapabilities(binary));
      const id = created?.sessionId;
      if (!id) throw new Error("Firefox のセッションを作れませんでした");
      client = new WebDriver(`http://127.0.0.1:${port}`, id);
      await client.send("POST", `/session/${id}/timeouts`, { implicit: 0, pageLoad: 20_000, script: 15_000 });
      await client.send("POST", `/session/${id}/moz/addon/install`, {
        path: extensionPath,
        temporary: mode !== "signed",
      });
    },
    async title() {
      return client.send("POST", `/session/${client.id}/execute/sync`, {
        script: "return document.title;",
        args: [],
      });
    },
    async navigate(url) {
      await client.send("POST", `/session/${client.id}/url`, { url });
    },
    async runPage(source, attribute) {
      const script = `
        const done = arguments[arguments.length - 1];
        document.documentElement.removeAttribute(${JSON.stringify(attribute)});
        const element = document.createElement("script");
        element.textContent = ${JSON.stringify(source)};
        document.documentElement.appendChild(element);
        const started = Date.now();
        const timer = setInterval(() => {
          const value = document.documentElement.getAttribute(${JSON.stringify(attribute)});
          if (value !== null) {
            clearInterval(timer);
            done(value);
          } else if (Date.now() - started > 10000) {
            clearInterval(timer);
            done("timeout");
          }
        }, 50);
      `;
      return client.send("POST", `/session/${client.id}/execute/async`, { script, args: [] });
    },
    async closeMeetingTab() {
      const current = await client.send("GET", `/session/${client.id}/window`);
      await client.send("POST", `/session/${client.id}/window/new`, { type: "tab" });
      await client.send("POST", `/session/${client.id}/window`, { handle: current });
      await client.send("DELETE", `/session/${client.id}/window`);
    },
    async dispose() {
      try {
        await disposeAll(dir, [
          async () => {
            if (!client) return;
            await Promise.race([
              client.send("DELETE", `/session/${client.id}`).catch(() => {}),
              sleep(5_000),
            ]);
          },
          async () => {
            try {
              process.kill(-child.pid, "SIGKILL");
            } catch {
              try {
                child.kill("SIGKILL");
              } catch {
                // 終了済み
              }
            }
            child.stdout?.destroy();
            child.stderr?.destroy();
          },
          async () => removeWorkDir(tmp),
        ]);
      } finally {
        unregister();
      }
    },
    browserNote() {
      return redact(stderr.text || stdout.text).slice(-2_000);
    },
  };
  return session;
}

export async function startChromium(chromium) {
  const ids = extensionIds();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "kiroscribe-browser-e2e-"));
  const tmp = runtimeTmp();
  fs.mkdirSync(path.join(dir, "tmp"), { recursive: true });
  const userData = path.join(dir, "user-data");
  fs.mkdirSync(userData, { recursive: true });
  const { logPath, wrapper } = writeHost(dir);
  const manifest = hostManifest(wrapper, ids, "chromium");
  const config = path.join(dir, ".config");
  for (const name of ["chromium", "google-chrome"]) {
    writeJson(path.join(config, name, "NativeMessagingHosts", `${HOST_NAME}.json`), manifest);
  }
  writeJson(path.join(userData, "NativeMessagingHosts", `${HOST_NAME}.json`), manifest);

  let context = null;
  let browserPid = null;
  const notes = [];
  const unregister = registerCleanup(() => {
    if (browserPid === null) return;
    try {
      process.kill(browserPid, "SIGKILL");
    } catch {
      // 終了済み
    }
  });

  const session = {
    logPath,
    version: ids.version,
    async open() {
      context = await chromium.launchPersistentContext(userData, {
        // 同梱の headless shell は拡張機能を読めない。chromium チャンネルは、通常の Chromium を headless で起動する。
        channel: "chromium",
        headless: true,
        acceptDownloads: false,
        ignoreHTTPSErrors: true,
        ignoreDefaultArgs: ["--disable-extensions"],
        env: isolatedEnv(dir, tmp),
        args: [
          `--disable-extensions-except=${EXTENSION_DIR}`,
          `--load-extension=${EXTENSION_DIR}`,
          "--use-fake-device-for-media-stream",
          "--use-fake-ui-for-media-stream",
          `--host-resolver-rules=MAP ${MEET_HOST} 127.0.0.1`,
          "--ignore-certificate-errors",
        ],
      });
      const browser = context.browser();
      const proc = typeof browser?.process === "function" ? browser.process() : browser?.process;
      browserPid = proc?.pid ?? null;
      const remember = (text) => {
        notes.push(redact(text));
        if (notes.length > 20) notes.shift();
      };
      context.on("page", (page) => {
        page.on("pageerror", (error) => remember(error?.message ?? String(error)));
      });
      context.on("serviceworker", (worker) => {
        worker.on("console", (message) => {
          if (message.type() === "error") remember(message.text());
        });
      });
    },
    page: null,
    async navigate(url) {
      this.page = context.pages()[0] ?? (await context.newPage());
      await this.page.goto(url, { waitUntil: "domcontentloaded", timeout: 20_000 });
    },
    async title() {
      return this.page.title();
    },
    async runPage(source) {
      return this.page.evaluate(async (body) => {
        document.documentElement.removeAttribute("data-kiro");
        const element = document.createElement("script");
        element.textContent = body;
        document.documentElement.appendChild(element);
        const started = Date.now();
        while (document.documentElement.getAttribute("data-kiro") === null) {
          if (Date.now() - started > 10_000) return "timeout";
          await new Promise((resolve) => setTimeout(resolve, 50));
        }
        return document.documentElement.getAttribute("data-kiro");
      }, source);
    },
    async closeMeetingTab() {
      const extra = await context.newPage();
      await extra.goto("about:blank");
      await this.page.close();
    },
    async dispose() {
      try {
        await disposeAll(dir, [
          async () => {
            if (!context) return;
            await Promise.race([context.close().catch(() => {}), sleep(5_000)]);
          },
          async () => {
            if (browserPid === null) return;
            try {
              process.kill(browserPid, "SIGKILL");
            } catch {
              // 終了済み
            }
          },
          async () => removeWorkDir(tmp),
        ]);
      } finally {
        unregister();
      }
    },
    browserNote() {
      return notes.join("\n");
    },
  };
  return session;
}

const START_MIC = `
document.documentElement.removeAttribute("data-kiro");
navigator.mediaDevices.getUserMedia({ audio: true }).then(function (stream) {
  window.__kiroStream = stream;
  document.documentElement.setAttribute("data-kiro", String(stream.getAudioTracks().length));
}, function (error) {
  document.documentElement.setAttribute("data-kiro", "error:" + (error && error.name ? error.name : "failed"));
});
`;

const STOP_MIC = `
var stream = window.__kiroStream;
if (stream && stream.getTracks) {
  stream.getTracks().forEach(function (track) { track.stop(); });
}
document.documentElement.setAttribute("data-kiro", "stopped");
`;

/** hello、page-start、mics の 1 と 0、tab-closed を、この順で確かめる */
export async function exercise(session, url) {
  await session.open();
  await session.navigate(url);
  const title = await session.title();
  if (title !== TITLE_MARKER) throw new Error("模擬の会議ページを開けませんでした");
  await waitFor(session.logPath, (messages) => messages.some((message) => message?.kind === "hello"), "hello");
  await waitFor(
    session.logPath,
    (messages) => messages.some((message) => message?.kind === "page-start" && message.frameId === 0),
    "page-start",
  );
  const started = await session.runPage(START_MIC, "data-kiro");
  if (started !== "1") throw new Error(`音声トラックを始められませんでした (${redact(started)})`);
  await waitFor(
    session.logPath,
    (messages) => messages.some((message) => message?.kind === "mics" && message.micCount === 1),
    "mics の 1",
  );
  const stopped = await session.runPage(STOP_MIC, "data-kiro");
  if (stopped !== "stopped") throw new Error("音声トラックを止められませんでした");
  await waitFor(
    session.logPath,
    (messages) => {
      const on = messages.findIndex((message) => message?.kind === "mics" && message.micCount === 1);
      return on !== -1 && messages.slice(on + 1).some((message) => message?.kind === "mics" && message.micCount === 0);
    },
    "mics の 0",
  );
  await session.closeMeetingTab();
  await waitFor(
    session.logPath,
    (messages) => messages.some((message) => message?.kind === "tab-closed"),
    "tab-closed",
  );
  const parsed = readMessages(session.logPath);
  const problems = [...parsed.problems, ...signalProblems(parsed.messages, { version: session.version, forbidden: [ROOM_MARKER, TITLE_MARKER] })];
  if (problems.length > 0) {
    throw new Error(`${problems.join("。")}。届いた通知: ${summarize(parsed.messages) || "なし"}`);
  }
  return parsed.messages;
}

export function saveFailure(name, error, note) {
  const dir = path.join(ROOT, "e2e", "artifacts", "browser", name);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, "error.txt"), `${redact(error?.message ?? error)}\n${redact(note ?? "")}\n`);
}
