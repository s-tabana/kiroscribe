#!/usr/bin/env node
// tauri-driver と geckodriver の代わりに、子プロセスを起動して待ち受ける。
import { fork } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import http from "node:http";
import { once } from "node:events";

async function serve() {
  const server = http.createServer((req, res) => {
    if (process.env.FAIL_AT && req.url.endsWith("/" + process.env.FAIL_AT)) {
      res.statusCode = 500;
      return res.end(JSON.stringify({ value: { message: "起動失敗" } }));
    }
    res.end(JSON.stringify({ value: { ready: true, sessionId: "mock" } }));
  }).listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
}

if (process.argv[2] === "native") {
  process.send(await serve());
} else {
  const child = fork(import.meta.filename, ["native"]);
  const dir = process.env.DRIVER_DIR;
  if (dir) fs.appendFileSync(path.join(dir, "pids"), `${process.pid} ${child.pid}\n`);
  const [nativePort] = await once(child, "message");
  const port = await serve();
  if (dir) {
    const file = path.join(dir, process.argv.includes("--native-port") ? "app" : "firefox");
    fs.writeFileSync(file + ".tmp", String(port));
    fs.renameSync(file + ".tmp", file);
  } else {
    console.log(JSON.stringify({ port, nativePort, pid: process.pid, nativePid: child.pid }));
  }
}
