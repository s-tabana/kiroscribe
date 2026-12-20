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

const listening = "待ち受け中";
const occupied = "別のプロセスが使用中";
const absent = "待ち受けなし";

function ownsSocket(pid, inode) {
  const dir = `/proc/${pid}/fd`;
  try {
    for (const fd of fs.readdirSync(dir)) {
      try {
        if (fs.readlinkSync(`${dir}/${fd}`) === `socket:[${inode}]`) return true;
      } catch (error) {
        if (error.code !== "ENOENT") throw error; // 読み取り中に閉じた接続
      }
    }
  } catch (error) {
    if (error.code === "ENOENT") return false;
    // 終了後に親がまだ回収していない子プロセスは、fd を参照できない。
    if (error.code === "EACCES" && /^State:\s+Z/m.test(fs.readFileSync(`/proc/${pid}/status`, "utf8"))) return false;
    throw error;
  }
  return false;
}

// tauri-driver は /status をそのまま転送する。
// 同じ応答を返す別の WebDriver もあるので、待ち受けているプロセスを照合する。
function linuxListeners(pid, ports) {
  const children = pid && ports.length > 1
    ? fs.readFileSync(`/proc/${pid}/task/${pid}/children`, "utf8").trim().split(/\s+/).filter(Boolean)
    : [];
  const sockets = new Map();
  for (const line of fs.readFileSync("/proc/net/tcp", "utf8").split("\n")) {
    const [, local, , state, , , , , , inode] = line.trim().split(/\s+/);
    if (state !== "0A") continue; // TCP_LISTEN
    const [host, port] = local.split(":");
    if (host === "0100007F" || host === "00000000") sockets.set(parseInt(port, 16), inode);
  }
  return ports.map((port, index) => {
    const inode = sockets.get(port);
    if (!inode) return absent;
    const owners = index === 0 ? [pid] : children;
    if (owners.some((owner) => owner && ownsSocket(owner, inode))) return listening;
    return occupied;
  });
}

function windowsListeners(pid, ports, timeout) {
  const script = [
    "$ErrorActionPreference = 'Stop'",
    pid && ports.length > 1
      ? `Get-CimInstance Win32_Process -Filter 'ParentProcessId = ${pid}' | ForEach-Object { $_.ProcessId }`
      : "",
    "netstat.exe -ano -p TCP",
    "exit $LASTEXITCODE",
  ].join("\n");
  const output = execFileSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
    encoding: "utf8", windowsHide: true, timeout,
  });
  const children = new Set();
  const listeners = new Map();
  for (const line of output.split(/\r?\n/)) {
    if (/^\d+$/.test(line)) children.add(Number(line));
    const match = /^\s*TCP\s+(?:127\.0\.0\.1|0\.0\.0\.0):(\d+)\s+0\.0\.0\.0:0\s+\S+\s+(\d+)\s*$/.exec(line);
    if (match) listeners.set(Number(match[1]), Number(match[2]));
  }
  return ports.map((port, index) => {
    const owner = listeners.get(port);
    if (!owner) return absent;
    return (index === 0 ? owner === pid : children.has(owner)) ? listening : occupied;
  });
}

export function driverState(driver, name, port, nativePort, timeout) {
  const running = driver.pid && driver.exitCode === null && driver.signalCode === null;
  const ports = nativePort ? [port, nativePort] : [port];
  let states;
  try {
    const listeners = process.platform === "win32" ? windowsListeners : linuxListeners;
    states = listeners(running ? driver.pid : null, ports, timeout);
  } catch (error) {
    states = ports.map(() => `待ち受けの確認不可（${error.code ?? error.status}）`);
  }
  const details = [`${name}（ポート ${port}）は${running ? "実行中" : "停止中"}、${states[0]}`];
  if (nativePort) {
    const native = process.platform === "win32" ? "msedgedriver" : "WebKitWebDriver";
    details.push(`${native}（ポート ${nativePort}）は${states[1]}`);
  }
  return { ready: states.every((state) => state === listening), message: details.join("。\n") };
}
