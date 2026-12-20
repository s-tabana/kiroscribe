#!/usr/bin/env node
// tauri-driver と geckodriver の代わりに、子プロセスを起動して待ち受ける。
import { fork } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import { once } from "node:events";

function serve(port) {
  return http.createServer((req, res) => {
    if (process.env.FAIL_AT && req.url.endsWith("/" + process.env.FAIL_AT)) {
      res.statusCode = 500;
      return res.end(JSON.stringify({ value: { message: "起動失敗" } }));
    }
    res.end(JSON.stringify({ value: { ready: true, sessionId: "mock" } }));
  }).listen(port, "127.0.0.1");
}

if (process.argv[2] === "native") {
  await once(serve(Number(process.argv[3])), "listening");
  process.send("ready");
} else {
  const port = Number(process.argv[process.argv.indexOf("--port") + 1]);
  const index = process.argv.indexOf("--native-port");
  const nativePort = index < 0 ? 0 : Number(process.argv[index + 1]);
  const child = fork(import.meta.filename, ["native", nativePort]);
  fs.appendFileSync(process.env.DRIVER_PIDS, `${process.pid} ${child.pid}\n`);
  await once(child, "message");
  serve(port);
}
