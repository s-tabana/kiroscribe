import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const options = {
  skip: process.platform === "win32" && "Linux の GNU timeout と Bash を使用します。",
  timeout: 5000,
};

function run(t, scenario, ...args) {
  const root = join(process.cwd(), ".orca-tmp");
  mkdirSync(root, { recursive: true });
  const dir = mkdtempSync(join(root, "apt-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  function mock(name, body) {
    writeFileSync(join(dir, name), `#!/bin/bash\n${body}\n`, { mode: 0o755 });
  }
  mock("sudo", 'exec "$@"');
  mock("dpkg", 'echo "dpkg $*" >> calls');
  mock("apt-get", `
echo "$*" >> calls
case "$scenario:$1" in
  once:install) if [[ ! -f stopped ]]; then touch stopped; exec sleep 10; fi ;;
  always:install) exec sleep 10 ;;
  error:install) exit 100 ;;
  legacy:install) if [[ $4 == webkitgtk-webdriver ]]; then exit 100; fi ;;
esac`);

  const script = fileURLToPath(new URL("./apt-install.sh", import.meta.url));
  const result = spawnSync("bash", [script, ...args, "libssl-dev"], {
    cwd: dir,
    env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, scenario, APT_ATTEMPT_TIMEOUT: "0.5s" },
    encoding: "utf8",
    timeout: 4000,
  });
  assert.ifError(result.error);
  const calls = readFileSync(join(dir, "calls"), "utf8").trim().split("\n");
  return { ...result, calls };
}

const install = "install -y --no-install-recommends";
const first = ["update", `${install} libssl-dev`];
const retry = ["dpkg --configure -a", ...first];

test("初回の時間切れ後に dpkg の設定を完了して再試行する", options, (t) => {
  const result = run(t, "once");
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.calls, [...first, ...retry]);
});

test("3 回とも時間切れなら対象を表示して失敗する", options, (t) => {
  const result = run(t, "always");
  assert.equal(result.status, 124);
  assert.match(result.stderr, /3\/3.*libssl-dev/);
  assert.deepEqual(result.calls, [...first, ...retry, ...retry]);
});

test("時間切れ以外の失敗では再試行しない", options, (t) => {
  const result = run(t, "error");
  assert.equal(result.status, 100);
  assert.deepEqual(result.calls, first);
});

test("WebKitWebDriver の新しい名前で失敗した場合は旧名で導入する", options, (t) => {
  const result = run(t, "legacy", "--webdriver");
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.calls, [...first, `${install} webkitgtk-webdriver`, `${install} webkit2gtk-driver`]);
});
