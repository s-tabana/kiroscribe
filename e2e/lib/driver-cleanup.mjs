// 通常終了では終了コードを維持し、中断時には同じ信号で終了する。
const cleanups = new Set();

export function onTestExit(cleanup) {
  cleanups.add(cleanup);
  process.on("exit", cleanup);
}

if (process.platform === "linux") {
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.once(signal, () => {
      try {
        for (const cleanup of cleanups) cleanup();
      } finally {
        process.kill(process.pid, signal);
      }
    });
  }

  // node --test の本体だけが SIGHUP で終了すると、ファイルごとの子には信号が届かない。
  if (process.env.NODE_TEST_CONTEXT) {
    const parent = process.ppid;
    setInterval(() => {
      if (process.ppid !== parent) process.kill(process.pid, "SIGHUP");
    }, 100).unref();
  }
}
