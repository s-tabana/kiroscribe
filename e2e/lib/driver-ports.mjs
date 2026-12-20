import { execFileSync } from "node:child_process";
import fs from "node:fs";
import net from "node:net";

/** 必要なポートをすべて確保するまで、先に選んだ番号を解放しない。 */
export async function freePorts(count) {
  const servers = [];
  try {
    while (servers.length < count) {
      const server = net.createServer();
      await new Promise((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", resolve);
      });
      servers.push(server);
    }
    return servers.map((server) => server.address().port);
  } finally {
    await Promise.all(servers.map((server) => new Promise((resolve) => server.close(resolve))));
  }
}

function listener({ ipv6Wildcard }, pid, name) {
  const state = pid && name ? `待ち受け中（PID ${pid}、${name}）` : "待ち受け中（プロセスは確認不可）";
  return ipv6Wildcard ? state + "（IPv4 の接続を受けるかは確認不可）" : state;
}

// /proc の一覧を読んだ後にプロセスが終了したり、接続が閉じたりする。
function readProcess(read) {
  try {
    return read();
  } catch (error) {
    if (!["ENOENT", "ESRCH", "EACCES"].includes(error.code)) throw error;
  }
}

// :: が IPv6 専用かどうかは一覧から判別できない。
function selectListener(listeners, port, id, loopback, ipv4Wildcard) {
  const current = listeners.get(port);
  if (!current || loopback || (ipv4Wildcard && current.ipv6Wildcard)) {
    listeners.set(port, { id, ipv6Wildcard: !loopback && !ipv4Wildcard });
  }
}

function linuxListeners(ports) {
  const listeners = new Map();
  const tcp = fs.readFileSync("/proc/net/tcp", "utf8");
  const tcp6 = readProcess(() => fs.readFileSync("/proc/net/tcp6", "utf8")) ?? "";
  for (const line of `${tcp}\n${tcp6}`.split("\n")) {
    const [, local, , state, , , , , , inode] = line.trim().split(/\s+/);
    if (state !== "0A") continue; // TCP_LISTEN
    const [host, hex] = local.split(":");
    const port = parseInt(hex, 16);
    if (!ports.includes(port)) continue;
    // /proc はアドレスを 32 ビットごとにリトルエンディアンで表す。
    const loopback = host === "0100007F" || host === "0000000000000000FFFF00000100007F";
    if (loopback || host === "00000000" || host === "00000000000000000000000000000000") {
      selectListener(listeners, port, inode, loopback, host === "00000000");
    }
  }
  const sockets = new Map();
  const states = new Map();
  for (const [port, entry] of listeners) {
    const inode = entry.id;
    states.set(port, listener(entry));
    if (inode !== "0") sockets.set(`socket:[${inode}]`, port);
  }
  if (!sockets.size) return states;
  for (const pid of fs.readdirSync("/proc")) {
    if (!/^\d+$/.test(pid)) continue;
    const dir = `/proc/${pid}/fd`;
    for (const fd of readProcess(() => fs.readdirSync(dir)) ?? []) {
      const socket = readProcess(() => fs.readlinkSync(`${dir}/${fd}`));
      if (!sockets.has(socket)) continue;
      const name = readProcess(() => fs.readFileSync(`/proc/${pid}/comm`, "utf8").trim());
      if (!name) continue;
      const port = sockets.get(socket);
      states.set(port, listener(listeners.get(port), pid, name));
      sockets.delete(socket);
      if (!sockets.size) return states;
    }
  }
  return states;
}

function windowsListeners(ports) {
  const options = { encoding: "utf8", windowsHide: true, stdio: ["ignore", "pipe", "ignore"] };
  const limit = 2_000;
  const deadline = performance.now() + limit;
  const output = execFileSync("netstat.exe", ["-ano"], { ...options, timeout: limit });
  const listeners = new Map();
  for (const line of output.split(/\r?\n/)) {
    const match = /^\s*TCP\s+(\S+):(\d+)\s+(?:0\.0\.0\.0|\[::\]):0\s+\S+\s+(\d+)\s*$/i.exec(line);
    if (!match || !ports.includes(Number(match[2]))) continue;
    const [, host, port, pid] = match;
    const loopback = host === "127.0.0.1" || host.toLowerCase() === "[::ffff:127.0.0.1]";
    if (loopback || host === "0.0.0.0" || host === "[::]") {
      selectListener(listeners, Number(port), pid, loopback, host === "0.0.0.0");
    }
  }
  const states = new Map();
  if (!listeners.size) return states;
  const timeout = Math.floor(deadline - performance.now());
  if (timeout <= 0) throw Object.assign(new Error(), { code: "ETIMEDOUT" });
  const tasks = execFileSync("tasklist.exe", ["/fo", "csv", "/nh"], { ...options, timeout });
  const names = new Map();
  for (const line of tasks.split(/\r?\n/)) {
    const row = /^"([^"]+)","(\d+)",/.exec(line);
    if (row) names.set(row[2], row[1].replace(/\.exe$/i, ""));
  }
  for (const [port, entry] of listeners) {
    states.set(port, listener(entry, Number(entry.id), names.get(entry.id)));
  }
  return states;
}

export function driverState(driver, name, port, nativePort) {
  const running = driver.pid && driver.exitCode === null && driver.signalCode === null;
  const ports = nativePort ? [port, nativePort] : [port];
  const start = performance.now();
  let states;
  try {
    const listeners = process.platform === "win32" ? windowsListeners(ports) : linuxListeners(ports);
    states = ports.map((number) => listeners.get(number) ?? "待ち受けなし");
  } catch (error) {
    states = ports.map(() => `待ち受けの確認不可（${error.code ?? error.status ?? error.signal ?? error.name}）`);
  }
  const details = [`${name}（ポート ${port}）は${running ? "実行中" : "停止中"}、${states[0]}`];
  if (nativePort) {
    const native = process.platform === "win32" ? "msedgedriver" : "WebKitWebDriver";
    details.push(`${native}（ポート ${nativePort}）は${states[1]}`);
  }
  details.push("待ち受けの取得時間は" + (performance.now() - start).toFixed(1) + "ミリ秒");
  return { message: details.join("。\n") + "。" };
}
