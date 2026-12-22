import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

// ast-grep test はコード片だけを調べる。scan で製品と同じ相対パスも検証する。
const root = mkdtempSync(join(tmpdir(), "kiroscribe-lint-"));
try {
  for (const path of ["sgconfig.yml", "lint/rules", "lint/utils"]) {
    cpSync(path, join(root, path), { recursive: true });
  }

  check("monotonic-time", "fn elapsed() { (now.wall_ms) - start.wall_ms }", [
    "crates/core/src/time.rs",
    "crates/core/src/meetings.rs",
    "crates/core/src/recording_check.rs",
    "crates/core/src/recorder.rs",
    "crates/core/src/session.rs",
    "crates/core/src/audio/capture.rs",
    "crates/core/src/debug_log/verbose.rs",
    "src-tauri/src/meeting_watch.rs",
    "src-tauri/src/recording.rs",
    "src-tauri/src/recording_check.rs",
    "src-tauri/src/companion/window.rs",
  ]);
  check("recording-timer", "const delta = Date.now() - previous.last;", [
    "src/hooks/useRecordingTime.ts",
    "src/lib/elapsed.ts",
  ]);
  check("companion-lock", "fn save() { recorder.with_companion(|_| show_main(app)); }", [
    "src-tauri/src/commands.rs",
    "src-tauri/src/companion/live.rs",
  ]);
  check("db-match", "fn load() { match state.db().load() { _ => show_main(app) } }", [
    "src-tauri/src/meeting_watch.rs",
  ]);
} finally {
  rmSync(root, { recursive: true, force: true });
}

function check(rule, code, paths) {
  for (const path of paths) {
    assert.ok(statSync(path).isFile(), path);
    const file = join(root, path);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, code);
  }

  const result = spawnSync("ast-grep", ["scan", "--json=compact", ...paths], {
    cwd: root,
    encoding: "utf8",
    shell: process.platform === "win32",
  });
  if (result.error) throw result.error;
  assert.equal(result.status, 1, rule + "\n" + result.stderr);
  const matches = JSON.parse(result.stdout);
  const files = matches.filter((m) => m.ruleId === rule).map((m) => m.file.replaceAll("\\", "/"));
  assert.deepEqual(files.sort(), paths.toSorted(), rule);
}
