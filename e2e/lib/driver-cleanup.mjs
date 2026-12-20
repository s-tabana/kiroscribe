// 通常終了では終了コードを維持し、中断時には同じ信号で終了する。
const cleanups = new Set();

export function onTestExit(cleanup) {
  cleanups.add(cleanup);
  return () => cleanups.delete(cleanup);
}

export function cleanupAll() {
  for (const cleanup of cleanups) {
    cleanups.delete(cleanup);
    try {
      cleanup();
    } catch {
      // 1件の失敗で残りの停止を中断しない。
    }
  }
}

process.on("exit", cleanupAll);
if (process.platform === "linux") {
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    function interrupt() {
      cleanupAll();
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
