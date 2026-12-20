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

function listener(pid, name) {
  return pid && name ? `待ち受け中（PID ${pid}、${name}）` : "待ち受け中（プロセスは確認不可）";
}

// /proc の一覧を読んだ後にプロセスが終了したり、接続が閉じたりする。
function readProcess(read) {
  try {
    return read();
  } catch (error) {
    if (!["ENOENT", "ESRCH", "EACCES"].includes(error.code)) throw error;
  }
}

// :: が IPv6 専用（ipv6Only）かどうかは、どちらの OS の一覧でも判別できない。
// 127.0.0.1 を明示した待ち受けがあれば、一覧の順序にかかわらず優先する。
function selectListener(listeners, port, id, loopback) {
  if (loopback || !listeners.has(port)) listeners.set(port, id);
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
      selectListener(listeners, port, inode, loopback);
    }
  }
  const sockets = new Map();
  const states = new Map();
  for (const [port, inode] of listeners) {
    states.set(port, listener());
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
      states.set(sockets.get(socket), listener(pid, name));
      sockets.delete(socket);
      if (!sockets.size) return states;
    }
  }
  return states;
}

function windowsListeners() {
  const script = [
    "$ErrorActionPreference = 'Stop'",
    "[Console]::OutputEncoding = [Text.Encoding]::UTF8",
    "netstat.exe -ano",
    "if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }",
    'Get-Process | ForEach-Object { "{0} {1}" -f $_.Id, $_.ProcessName }',
  ].join("\n");
  const output = execFileSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
    encoding: "utf8", windowsHide: true, timeout: 2_000, stdio: ["ignore", "pipe", "ignore"],
  });
  const names = new Map();
  const listeners = new Map();
  for (const line of output.split(/\r?\n/)) {
    const pair = /^(\d+) (.+)$/.exec(line);
    if (pair) names.set(pair[1], pair[2]);
    const match = /^\s*TCP\s+(\S+):(\d+)\s+(?:0\.0\.0\.0|\[::\]):0\s+\S+\s+(\d+)\s*$/i.exec(line);
    if (!match) continue;
    const [, host, port, pid] = match;
    const loopback = host === "127.0.0.1" || host.toLowerCase() === "[::ffff:127.0.0.1]";
    if (loopback || host === "0.0.0.0" || host === "[::]") {
      selectListener(listeners, Number(port), pid, loopback);
    }
  }
  const states = new Map();
  for (const [port, pid] of listeners) states.set(port, listener(Number(pid), names.get(pid)));
  return states;
}

export function driverState(driver, name, port, nativePort) {
  const running = driver.pid && driver.exitCode === null && driver.signalCode === null;
  const ports = nativePort ? [port, nativePort] : [port];
  let states;
  try {
    const listeners = process.platform === "win32" ? windowsListeners() : linuxListeners(ports);
    states = ports.map((number) => listeners.get(number) ?? "待ち受けなし");
  } catch (error) {
    states = ports.map(() => `待ち受けの確認不可（${error.code ?? error.status ?? error.signal ?? error.name}）`);
  }
  const details = [`${name}（ポート ${port}）は${running ? "実行中" : "停止中"}、${states[0]}`];
  if (nativePort) {
    const native = process.platform === "win32" ? "msedgedriver" : "WebKitWebDriver";
    details.push(`${native}（ポート ${nativePort}）は${states[1]}`);
  }
  return { message: details.join("。\n") + "。" };
}
