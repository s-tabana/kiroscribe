// 通常終了では終了コードを維持し、中断時には同じ信号で終了する。
const cleanups = new Set();

export function onTestExit(cleanup) {
  cleanups.add(cleanup);
  return () => cleanups.delete(cleanup);
}

export function cleanupAll() {
  const pending = [];
  for (const cleanup of cleanups) {
    cleanups.delete(cleanup);
    try {
      pending.push(cleanup());
    } catch {
      // 1件の失敗で残りの停止を中断しない。
    }
  }
  return Promise.allSettled(pending);
}

process.on("exit", cleanupAll);
if (process.platform === "linux") {
  let interrupted = false;
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    async function interrupt() {
      if (interrupted) return;
      interrupted = true;
      // Chromium への終了要求が応答を待っていても、中断の待機は最長1.5秒とする。
      let timer;
      const timeout = new Promise((resolve) => { timer = setTimeout(resolve, 1_500); });
      await Promise.race([cleanupAll(), timeout]);
      clearTimeout(timer);
      process.off(signal, interrupt);
      process.kill(process.pid, signal);
    }
    process.on(signal, interrupt);
  }

  // node --test の本体だけが SIGHUP で終了すると、ファイルごとの子には信号が届かない。
  if (process.env.NODE_TEST_CONTEXT) {
    const parent = process.ppid;
    setInterval(() => {
      if (process.ppid !== parent) process.kill(process.pid, "SIGHUP");
    }, 100).unref();
  }
}
