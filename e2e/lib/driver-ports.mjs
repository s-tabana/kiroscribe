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
const unknownOwner = "使用中（持ち主は確認不可）";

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

// Linux では tauri-driver が終了しても、子孫のプロセスグループは変わらない。
function groupMembers(pid) {
  const members = [];
  for (const entry of fs.readdirSync("/proc")) {
    if (!/^\d+$/.test(entry) || Number(entry) === pid) continue;
    try {
      const stat = fs.readFileSync(`/proc/${entry}/stat`, "utf8");
      // プロセス名には空白や閉じ括弧が含まれる場合がある。
      const [, , group] = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
      if (Number(group) === pid) members.push(Number(entry));
    } catch (error) {
      if (error.code !== "ENOENT" && error.code !== "ESRCH") throw error;
    }
  }
  return members;
}

function linuxListeners(pid, ports, running) {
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
    if (!pid || inode === "0") return unknownOwner;
    const owners = index === 0 ? (running ? [pid] : []) : groupMembers(pid);
    return owners.some((owner) => ownsSocket(owner, inode)) ? listening : occupied;
  });
}

function windowsListeners(pid, ports, running) {
  const script = [
    "$ErrorActionPreference = 'Stop'",
    "netstat.exe -ano -p TCP",
    "if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }",
    ports.length > 1
      ? 'Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId | ForEach-Object { "{0} {1}" -f $_.ProcessId, $_.ParentProcessId }'
      : "",
  ].join("\n");
  const output = execFileSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
    encoding: "utf8", windowsHide: true, timeout: 2_000,
  });
  const parents = new Map();
  const listeners = new Map();
  for (const line of output.split(/\r?\n/)) {
    const pair = /^(\d+) (\d+)$/.exec(line);
    if (pair) parents.set(Number(pair[1]), Number(pair[2]));
    const match = /^\s*TCP\s+(?:127\.0\.0\.1|0\.0\.0\.0):(\d+)\s+0\.0\.0\.0:0\s+\S+\s+(\d+)\s*$/.exec(line);
    if (match) listeners.set(Number(match[1]), Number(match[2]));
  }
  return ports.map((port, index) => {
    let owner = listeners.get(port);
    if (owner === undefined) return absent;
    if (!owner || !pid) return unknownOwner;
    if (index === 0) return running && owner === pid ? listening : occupied;
    if (owner === pid) return occupied;
    const seen = new Set();
    while (owner) {
      if (seen.has(owner) || !parents.has(owner)) return unknownOwner;
      seen.add(owner);
      owner = parents.get(owner);
      if (owner === pid) return listening;
    }
    return occupied;
  });
}

export function driverState(driver, name, port, nativePort) {
  const running = driver.pid && driver.exitCode === null && driver.signalCode === null;
  const ports = nativePort ? [port, nativePort] : [port];
  let states;
  try {
    const listeners = process.platform === "win32" ? windowsListeners : linuxListeners;
    states = listeners(driver.pid, ports, running);
  } catch (error) {
    states = ports.map(() => `待ち受けの確認不可（${error.code ?? error.status}）`);
  }
  const details = [`${name}（ポート ${port}）は${running ? "実行中" : "停止中"}、${states[0]}`];
  if (nativePort) {
    const native = process.platform === "win32" ? "msedgedriver" : "WebKitWebDriver";
    details.push(`${native}（ポート ${nativePort}）は${states[1]}`);
  }
  return { message: details.join("。\n") };
}
