import { beforeEach, describe, expect, it, vi } from "vitest";

// Tauri の API を差し替えて、画面が本体と OS のダイアログに何を渡すかを確かめる
const tauri = vi.hoisted(() => ({ listen: vi.fn(), invoke: vi.fn(), save: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: tauri.invoke, isTauri: () => true }));
vi.mock("@tauri-apps/api/event", () => ({ listen: tauri.listen }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ ask: vi.fn(), save: tauri.save }));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ writeText: vi.fn() }));

import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";

import { classifyCommandError, commandErrorKindByPrefix, createTauriBackend, errorMessage } from "./backend";

const OPTIONS = { minutes: true, notes: false, transcript: true };

describe("ファイルへの保存（Tauri 上）", () => {
  beforeEach(() => {
    tauri.invoke.mockReset().mockResolvedValue(undefined);
    tauri.save.mockReset();
  });

  it("[SHR-009] 保存先のダイアログで選べる種類は「Markdown（.md）」と「テキスト（.txt）」", async () => {
    tauri.save.mockResolvedValue("C:\\Users\\me\\Documents\\定例.txt");

    const saved = await createTauriBackend().saveMarkdown("note-1", OPTIONS, "2026-11-20 定例.md");

    expect(tauri.save).toHaveBeenCalledExactlyOnceWith({
      defaultPath: "2026-11-20 定例.md",
      filters: [
        { name: "Markdown", extensions: ["md"] },
        { name: "テキスト", extensions: ["txt"] },
      ],
    });
    // 選んだ保存先を、そのまま本体に渡す
    expect(tauri.invoke).toHaveBeenCalledExactlyOnceWith("save_markdown", {
      noteId: "note-1",
      options: OPTIONS,
      path: "C:\\Users\\me\\Documents\\定例.txt",
    });
    expect(saved).toBe("C:\\Users\\me\\Documents\\定例.txt");
  });

  it("[SHR-008] 保存先のダイアログを取り消したら、何も書かない", async () => {
    tauri.save.mockResolvedValue(null);

    const saved = await createTauriBackend().saveMarkdown("note-1", OPTIONS, "2026-11-20 定例.md");

    expect(saved).toBeNull();
    expect(tauri.invoke).not.toHaveBeenCalled();
  });
});

describe("errorMessage", () => {
  it("[ERR-011] 本体のエラー（文字列）はそのまま、理由の分からない失敗は「不明なエラーが発生しました」にする", () => {
    expect(errorMessage("ノートが見つかりません: abc")).toBe("ノートが見つかりません: abc");
    expect(errorMessage(new Error("失敗しました"))).toBe("失敗しました");
    expect(errorMessage({ code: 42 })).toBe("不明なエラーが発生しました");
    expect(errorMessage(undefined)).toBe("不明なエラーが発生しました");
  });
});

describe("デバッグ用のログ（Tauri 上）", () => {
  beforeEach(() => {
    tauri.invoke.mockReset().mockResolvedValue(undefined);
    tauri.save.mockReset();
  });

  it("[LOG-008][LOG-059] 本体のコマンドが失敗したら、コマンド名と固定のエラー分類だけをデバッグ用のログに書き、画面には元の失敗を返す", async () => {
    tauri.invoke.mockImplementation(async (command: string) => {
      if (command === "start_recording") throw "マイクが見つかりません: C:\\Users\\taro\\device";
      return undefined;
    });

    await expect(createTauriBackend().startRecording("note-1")).rejects.toBe(
      "マイクが見つかりません: C:\\Users\\taro\\device",
    );

    // 引数（ノート ID）と自由記述のエラー本文（ローカルパスを含む場合がある）は書かない
    expect(tauri.invoke).toHaveBeenLastCalledWith("write_debug_log", {
      level: "error",
      event: "ui.command_failed",
      fields: { command: "start_recording", kind: "audio" },
    });
  });

  it("[LOG-008][LOG-059][LOG-060] パスを含むフォルダエラーも固定のエラー分類だけを記録し、元の文面をログに送らない", async () => {
    tauri.invoke.mockImplementation(async (command: string) => {
      if (command === "add_search_folder") {
        throw "すでに追加してあるフォルダと中身が重なるため、追加できません。中のフォルダや、それを含むフォルダは、どちらか一方だけを追加してください。登録してあるフォルダは、一覧で確認できます";
      }
      return undefined;
    });

    await expect(createTauriBackend().addSearchFolder()).rejects.toContain("すでに追加してあるフォルダ");

    expect(tauri.invoke).toHaveBeenLastCalledWith("write_debug_log", {
      level: "error",
      event: "ui.command_failed",
      fields: { command: "add_search_folder", kind: "invalidInput" },
    });
  });

  it("[LOG-008][LOG-059] マイクが無い録音開始は音声の失敗にし、文の途中の「接続」では通信にしない", async () => {
    const missingMic =
      "音声デバイスのエラー: マイクが見つかりません。接続と Windows のプライバシー設定（マイクへのアクセス）を確認してください";
    tauri.invoke.mockImplementation(async (command: string) => {
      if (command === "start_recording") throw missingMic;
      return undefined;
    });

    await expect(createTauriBackend().startRecording("note-1")).rejects.toBe(missingMic);
    expect(tauri.invoke).toHaveBeenLastCalledWith("write_debug_log", {
      level: "error",
      event: "ui.command_failed",
      fields: { command: "start_recording", kind: "audio" },
    });
  });

  it("[LOG-008] 更新を見送る固定の文は、作業中として分類する", () => {
    expect(classifyCommandError("録音を停止してから更新してください")).toBe("busy");
    expect(classifyCommandError("AI が議事録や回答を作成しています。終わってから更新してください")).toBe("busy");
    expect(classifyCommandError("更新を実行中です")).toBe("busy");
    expect(classifyCommandError("新しいバージョンは見つかっていません。先に更新を確認してください")).toBe(
      "commandError",
    );
    expect(classifyCommandError("入出力エラー: 接続が拒否されました")).toBe("io");
    expect(classifyCommandError("データベースエラー: 接続が拒否されました")).toBe("database");
    expect(
      classifyCommandError("OpenAI の API キーが正しくないか、権限がありません（HTTP 401: 詳細）"),
    ).toBe("authError");
    expect(
      classifyCommandError("OpenRouter の API キーが正しくないか、権限がありません（HTTP 401: 詳細）"),
    ).toBe("authError");
    expect(
      classifyCommandError("OpenAI 互換 API の API キーが正しくないか、権限がありません（HTTP 403: 詳細）"),
    ).toBe("authError");
    expect(classifyCommandError("OpenRouter の利用上限に達しました。しばらく待ってから試してください（HTTP 429: 詳細）")).toBe(
      "rateLimit",
    );
    expect(classifyCommandError("OpenAI 互換 API がエラーを返しました（HTTP 500）: 詳細")).toBe("apiError");
    expect(classifyCommandError("OpenAI の応答を読み取れませんでした")).toBe("apiError");
    expect(classifyCommandError("OpenRouter の応答を読み取れませんでした")).toBe("apiError");
    expect(
      classifyCommandError("OpenAI 互換 API の応答を読み取れませんでした。接続先 URL を確認してください"),
    ).toBe("apiError");
    expect(
      classifyCommandError(
        "設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした（資格情報ストアのエラー: 詳細）。前のキーは新しいホストには送られません。もう一度「設定を保存」を押してください",
      ),
    ).toBe("secretStore");
    expect(classifyCommandError("API キーが設定されていません（OpenRouter）。設定画面から入力してください")).toBe(
      "missingApiKey",
    );
    expect(
      classifyCommandError(
        "接続先 URL は https:// で始まる有効な URL を入力してください（ユーザー名・パスワード・クエリ・フラグメントは含められません）",
      ),
    ).toBe("invalidInput");
    expect(classifyCommandError("文字起こしのモデル名を入力してください")).toBe("invalidInput");
    expect(classifyCommandError("接続先 URL を保存してから、OpenAI 互換 API のキーを保存してください")).toBe(
      "invalidInput",
    );
    expect(classifyCommandError("ログを送れませんでした: 提出が多すぎます。1 時間ほど待ってください（HTTP 429）")).toBe(
      "rateLimit",
    );
    expect(classifyCommandError("ログを送れませんでした。応答がなく時間切れになりました（詳細）")).toBe("timeout");
    expect(classifyCommandError("ログを送れませんでした: 別の説明です（HTTP 429）")).toBe("rateLimit");
    expect(classifyCommandError("ログを送れませんでした: 別の説明です（HTTP 500）")).toBe("apiError");
    expect(classifyCommandError("ログを送れませんでした: 別の説明です（HTTP 429）。続き")).toBe("apiError");
    expect(classifyCommandError("入出力エラー: 詳細（HTTP 429）")).toBe("io");
    expect(classifyCommandError("接続できませんでした。詳細（HTTP 429）")).toBe("network");
    expect(classifyCommandError("このノートの議事録を作成中です")).toBe("busy");
    expect(classifyCommandError("回答を作成中です")).toBe("busy");
    expect(classifyCommandError("拡張機能を入れるフォルダを開けませんでした")).toBe("io");
    expect(classifyCommandError("Chromium 系に読み込む拡張機能のフォルダがありません")).toBe("notFound");
    expect(classifyCommandError("Firefox 系に入れる署名済みの拡張機能がありません")).toBe("notFound");
    expect(classifyCommandError("ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました")).toBe(
      "signature",
    );
    expect(classifyCommandError("このパソコンの環境向けの更新は配布されていません")).toBe("unsupportedTarget");
    expect(
      classifyCommandError(
        "更新の情報を取得できませんでした。まだリリースが公開されていないか、一時的に取得できない状態です",
      ),
    ).toBe("releaseNotFound");
    expect(classifyCommandError("ログが大きすぎるため送れません（21 MB。上限は 20 MB）。後続")).toBe("tooLarge");
    expect(
      classifyCommandError(
        "ログが大きすぎるため、送り先が受け付けませんでした（上限は 20 MB）。「デバッグ用のログを保存…」で保存して、別の方法で渡してください",
      ),
    ).toBe("tooLarge");
    expect(
      classifyCommandError(
        "ログの送り先がまだ設定されていないため、送れません。「デバッグ用のログを保存…」で保存して、別の方法で渡してください（使えない送り先: x）",
      ),
    ).toBe("notConfigured");
    expect(classifyCommandError("メモも文字起こしもないため、議事録を作れません。メモを書くか録音してから試してください")).toBe(
      "invalidInput",
    );
    expect(classifyCommandError("使い方の内容が空でした")).toBe("apiError");
    expect(classifyCommandError("公開されているリリースがありません")).toBe("notFound");
    expect(classifyCommandError("このフォルダは一覧にありません")).toBe("notFound");
    expect(classifyCommandError("データの変換に失敗しました: expected value")).toBe("commandError");
  });

  it("[LOG-008][LOG-059][LOG-060] 保存失敗の後ろに続くパスの「接続」は、入出力の失敗のままにする", async () => {
    const failed = "ファイルを保存できませんでした: D:\\接続\\notes.txt";
    tauri.save.mockResolvedValue("D:\\out.md");
    tauri.invoke.mockImplementation(async (command: string) => {
      if (command === "save_markdown") throw failed;
      return undefined;
    });

    await expect(
      createTauriBackend().saveMarkdown("note-1", OPTIONS, "2026-11-20 定例.md"),
    ).rejects.toBe(failed);
    expect(tauri.invoke).toHaveBeenLastCalledWith("write_debug_log", {
      level: "error",
      event: "ui.command_failed",
      fields: { command: "save_markdown", kind: "io" },
    });
    const logged = JSON.stringify(tauri.invoke.mock.calls.at(-1));
    expect(logged).not.toContain("接続");
    expect(logged).not.toContain("notes.txt");
  });

  it("[LOG-008] ログを書くこと自体が失敗しても、失敗にせず、ログを書き直そうとしない", async () => {
    tauri.invoke.mockRejectedValue("書けません");

    await expect(createTauriBackend().writeDebugLog("info", "ui.loaded", { view: "main" })).resolves.toBeUndefined();

    expect(tauri.invoke).toHaveBeenCalledOnce();
  });

  it("[LOG-070] 保存先のダイアログで選べる種類は ZIP（.zip）だけで、選んだ場所を本体に渡す。取り消したら何もしない", async () => {
    tauri.save.mockResolvedValue("C:\\Users\\me\\Desktop\\debug.zip");

    const saved = await createTauriBackend().saveDebugBundle("kiroscribe-debug-20261127-1904.zip");

    expect(tauri.save).toHaveBeenCalledExactlyOnceWith({
      defaultPath: "kiroscribe-debug-20261127-1904.zip",
      filters: [{ name: "ZIP", extensions: ["zip"] }],
    });
    expect(tauri.invoke).toHaveBeenCalledExactlyOnceWith("save_debug_bundle", { path: "C:\\Users\\me\\Desktop\\debug.zip" });
    expect(saved).toBe("C:\\Users\\me\\Desktop\\debug.zip");

    tauri.invoke.mockClear();
    tauri.save.mockResolvedValue(null);
    expect(await createTauriBackend().saveDebugBundle("x.zip")).toBeNull();
    expect(tauri.invoke).not.toHaveBeenCalled();
  });
});

/**
 * 画面に出ない固定の文。索引の内部と、画面へ返していない相棒の失敗。
 * 画面に出すようにしたら、一覧へ足してここから外す。
 */
const NOT_SHOWN_TO_THE_SCREEN = new Set([
  "索引の形が違います",
  "索引が壊れています",
  "索引の書き込みを、ファイルに反映できません",
  "過去のノートの原本が決まっていません",
  "相棒: 応答の形が違います",
  "相棒: ",
]);

// vitest は jsdom で動かす。import.meta.url は file にならないことがある。
// テストはリポジトリのルートで起動する。パスは path.join でつなぐ。
const ROOT = process.cwd();

function readRustString(source: string, start: number): { value: string; end: number } | undefined {
  if (source[start] !== '"') return undefined;
  let value = "";
  let i = start + 1;
  while (i < source.length) {
    const c = source[i];
    if (c === "\\") {
      const next = source[i + 1];
      if (next === "\n") {
        i += 2;
        continue;
      }
      if (next === "\r" && source[i + 2] === "\n") {
        i += 3;
        continue;
      }
      value += next === "n" ? "\n" : next === "t" ? "\t" : (next ?? "");
      i += 2;
      continue;
    }
    if (c === '"') return { value, end: i + 1 };
    value += c;
    i += 1;
  }
  return undefined;
}

function fixedHead(value: string, consts: ReadonlyMap<string, string>): string {
  if (value.startsWith("{")) {
    const end = value.indexOf("}");
    const name = end > 1 ? value.slice(1, end) : "";
    const resolved = consts.get(name);
    if (resolved === undefined) return "";
    return resolved + fixedHead(value.slice(end + 1), consts);
  }
  let head = "";
  for (let i = 0; i < value.length; i += 1) {
    if (value[i] === "{" && value[i + 1] === "{") {
      head += "{";
      i += 1;
      continue;
    }
    if (value[i] === "{") break;
    head += value[i];
  }
  return head;
}

function stripComments(source: string): string {
  let out = "";
  let i = 0;
  while (i < source.length) {
    if (source.startsWith("//", i)) {
      const nl = source.indexOf("\n", i);
      i = nl < 0 ? source.length : nl;
      continue;
    }
    if (source.startsWith("/*", i)) {
      const end = source.indexOf("*/", i + 2);
      i = end < 0 ? source.length : end + 2;
      continue;
    }
    if (source[i] === '"') {
      const lit = readRustString(source, i);
      if (!lit) {
        out += source[i];
        i += 1;
        continue;
      }
      out += source.slice(i, lit.end);
      i = lit.end;
      continue;
    }
    out += source[i];
    i += 1;
  }
  return out;
}

function matchBrace(source: string, open: number): number {
  let depth = 0;
  let i = open;
  while (i < source.length) {
    if (source[i] === '"') {
      const lit = readRustString(source, i);
      if (!lit) return source.length;
      i = lit.end;
      continue;
    }
    if (source[i] === "{") depth += 1;
    else if (source[i] === "}") {
      depth -= 1;
      if (depth === 0) return i + 1;
    }
    i += 1;
  }
  return source.length;
}

function stripMarkedItems(source: string, marker: string): string {
  let out = "";
  let i = 0;
  while (i < source.length) {
    const at = source.indexOf(marker, i);
    if (at < 0) {
      out += source.slice(i);
      break;
    }
    out += source.slice(i, at);
    let j = at + marker.length;
    while (j < source.length && /\s/.test(source[j])) j += 1;
    const brace = source.indexOf("{", j);
    const semi = source.indexOf(";", j);
    if (brace < 0 && semi < 0) {
      i = source.length;
      break;
    }
    if (semi >= 0 && (brace < 0 || semi < brace)) {
      i = semi + 1;
      continue;
    }
    i = matchBrace(source, brace);
  }
  return out;
}

function productionRust(source: string): string {
  let text = stripComments(source);
  for (const marker of ['#[cfg(test)]', "#[cfg(all(test", '#[cfg(feature = "e2e")]', '#[cfg(all(feature = "e2e"']) {
    text = stripMarkedItems(text, marker);
  }
  return text;
}

function constStrings(source: string): Map<string, string> {
  const consts = new Map<string, string>();
  const re = /const\s+([A-Za-z0-9_]+)\s*:\s*&str\s*=\s*"/g;
  for (const match of source.matchAll(re)) {
    const lit = readRustString(source, match.index + match[0].length - 1);
    if (lit) consts.set(match[1], lit.value);
  }
  return consts;
}

function stringLiterals(source: string): string[] {
  const values: string[] = [];
  let i = 0;
  while (i < source.length) {
    if (source[i] === '"') {
      const lit = readRustString(source, i);
      if (!lit) {
        i += 1;
        continue;
      }
      values.push(lit.value);
      i = lit.end;
      continue;
    }
    i += 1;
  }
  return values;
}

function functionBody(source: string, name: string): string | undefined {
  const at = source.search(new RegExp(`fn ${name}\\s*[(<]`));
  if (at < 0) return undefined;
  const open = source.indexOf("{", at);
  if (open < 0) return undefined;
  return source.slice(open, matchBrace(source, open));
}

function implBody(source: string, name: string): string | undefined {
  const at = source.indexOf(`impl ${name}`);
  if (at < 0) return undefined;
  const open = source.indexOf("{", at);
  if (open < 0) return undefined;
  return source.slice(open, matchBrace(source, open));
}

function argumentHead(source: string, i: number, consts: ReadonlyMap<string, string>): string | undefined {
  if (source.startsWith("format!", i)) {
    const quote = source.indexOf('"', i);
    if (quote < 0) return undefined;
    const lit = readRustString(source, quote);
    return lit ? fixedHead(lit.value, consts) : undefined;
  }
  if (source[i] === '"') {
    const lit = readRustString(source, i);
    return lit ? fixedHead(lit.value, consts) : undefined;
  }
  const ident = /^([A-Za-z_][A-Za-z0-9_]*)/.exec(source.slice(i));
  if (ident && consts.has(ident[1])) return consts.get(ident[1]);
  return undefined;
}

function skipBalanced(source: string, i: number): number {
  let depth = 0;
  while (i < source.length) {
    if (source[i] === '"') {
      const lit = readRustString(source, i);
      if (!lit) return source.length;
      i = lit.end;
      continue;
    }
    if (source[i] === "(") depth += 1;
    else if (source[i] === ")") {
      if (depth === 0) return i;
      depth -= 1;
    } else if (source[i] === "," && depth === 0) return i;
    i += 1;
  }
  return i;
}

/** `ai.begin` の 2 番目の引数（作業中として返す固定の文）。 */
function beginHeads(source: string, consts: ReadonlyMap<string, string>): string[] {
  const heads: string[] = [];
  const marker = ".begin(";
  let from = 0;
  while (from < source.length) {
    const at = source.indexOf(marker, from);
    if (at < 0) break;
    const comma = skipBalanced(source, at + marker.length);
    if (source[comma] === ",") {
      let i = comma + 1;
      while (i < source.length && /\s/.test(source[i])) i += 1;
      const head = argumentHead(source, i, consts);
      if (head) heads.push(head);
    }
    from = at + marker.length;
  }
  return heads;
}

function callHeads(source: string, marker: string, consts: ReadonlyMap<string, string>): string[] {
  const heads: string[] = [];
  let from = 0;
  while (from < source.length) {
    const at = source.indexOf(marker, from);
    if (at < 0) break;
    let i = at + marker.length;
    while (i < source.length && /\s/.test(source[i])) i += 1;
    const head = argumentHead(source, i, consts);
    if (head) heads.push(head);
    from = at + marker.length;
  }
  return heads;
}

function japanese(head: string): boolean {
  return /[\u3040-\u30ff\u4e00-\u9fff]/.test(head);
}

function rustFiles(dir: string, acc: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "e2e" || entry.name === "ipc_tests" || entry.name === "target") continue;
    const path = join(dir, entry.name);
    if (entry.isDirectory()) rustFiles(path, acc);
    else if (entry.name.endsWith(".rs") && entry.name !== "e2e.rs") acc.push(path);
  }
  return acc;
}

/**
 * 本体が画面に返す固定の文の先頭。
 * 集める場所は、呼び出しと、名前を書いた関数と型だけである。
 * 呼び出しは、CommandError、CoreError::Other、CoreError::http_with である。
 * ほかに、ai.begin の作業中の文、user_message の format!、autostart.rs の error、map_err(CommandError) の定数も見る。
 * 関数は、check_error_message、install_error_message、reqwest_summary、rejection_message、send_error、api_display である。
 * 型は、#[error] の文と、OpenInstallError の Display である。
 * 名前のない補助の関数や、別の型の Display が画面へ返す文は、このテストでは見つからない。
 */
function fixedCommandHeads(): string[] {
  const files = [...rustFiles(join(ROOT, "src-tauri/src")), ...rustFiles(join(ROOT, "crates/core/src"))];
  const stripped = files.map((file) => ({ file, source: productionRust(readFileSync(file, "utf8")) }));
  const services = new Set<string>();
  for (const { source } of stripped) {
    for (const match of source.matchAll(/service:\s*"([^"]+)"/g)) services.add(match[1]);
  }
  const heads: string[] = [];
  const push = (head: string | undefined) => {
    if (head && japanese(head) && !NOT_SHOWN_TO_THE_SCREEN.has(head)) heads.push(head);
  };

  for (const { file, source } of stripped) {
    const consts = constStrings(source);
    for (const marker of ["CommandError(", "CoreError::Other(", "CoreError::http_with("]) {
      for (const head of callHeads(source, marker, consts)) push(head);
    }
    for (const head of beginHeads(source, consts)) push(head);
    for (const match of source.matchAll(/#\[error\("((?:[^"\\]|\\.)*)"\)\]/g)) {
      push(fixedHead(match[1].replaceAll('\\"', '"'), consts));
    }
    for (const match of source.matchAll(/user_message:\s*format!\s*\(\s*"/g)) {
      const lit = readRustString(source, match.index + match[0].length - 1);
      if (lit) push(fixedHead(lit.value, consts));
    }
    if (file.endsWith(join("src", "autostart.rs"))) {
      for (const head of callHeads(source, "error(", consts)) push(`${head}: `);
    }
    if (source.includes("map_err(CommandError)")) {
      for (const match of source.matchAll(/(?:Err\(|\|\|\s*)([A-Za-z_][A-Za-z0-9_]*)\.to_string\(\)/g)) {
        push(consts.get(match[1]));
      }
    }
    for (const name of ["check_error_message", "install_error_message", "reqwest_summary", "rejection_message"]) {
      const body = functionBody(source, name);
      if (!body) continue;
      for (const literal of stringLiterals(body)) push(fixedHead(literal, consts));
    }
    const sendError = functionBody(source, "send_error");
    if (sendError) {
      for (const literal of stringLiterals(sendError)) {
        const head = fixedHead(literal, consts);
        push(literal.includes("{") ? head : `ログを送れませんでした。${literal}`);
      }
    }
    const api = functionBody(source, "api_display");
    if (api) {
      for (const literal of stringLiterals(api)) {
        if (!literal.includes("{service}")) continue;
        for (const service of services) push(fixedHead(literal.replaceAll("{service}", service), consts));
      }
    }
    const install = implBody(source, "OpenInstallError");
    if (install) {
      for (const literal of stringLiterals(install)) push(fixedHead(literal, consts));
    }
  }
  return heads;
}

describe("本体の固定の文と分類の一覧", () => {
  it("[LOG-008] 画面に返す固定の文は、先頭が一覧にある", () => {
    const heads = fixedCommandHeads();
    // ソースを1件も読めないと、未分類が空のまま通る。
    expect(heads).toContain("回答を作成中です");
    const uncovered = [...new Set(heads.filter((head) => commandErrorKindByPrefix(head) === undefined))];
    expect(uncovered).toEqual([]);
  });
});

it.each([
  ["onRecordingStatus", "recording-status"],
  ["onNoteCreated", "note-created"],
  ["onNoteDeleted", "note-deleted"],
  ["onPopupUpdate", "meeting-popup"],
  ["onUpdateStatus", "update-status"],
  ["onMainShown", "main-shown"],
  ["onEnhanceDelta", "enhance-delta"],
] as const)("[IPC-005] %s は %s の登録後に完了を知らせる", async (method, event) => {
  let finish!: (off: () => void) => void;
  const registered = new Promise<() => void>((resolve) => { finish = resolve; });
  tauri.listen.mockReturnValueOnce(registered);
  const ready = vi.fn();
  const off = vi.fn();
  const unsubscribe = createTauriBackend()[method](vi.fn(), ready);
  expect(tauri.listen).toHaveBeenLastCalledWith(event, expect.any(Function));
  expect(ready).not.toHaveBeenCalled();
  finish(off);
  await registered;
  expect(ready).toHaveBeenCalledOnce();
  unsubscribe();
  expect(off).toHaveBeenCalledOnce();
});
