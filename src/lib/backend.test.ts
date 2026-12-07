import { beforeEach, describe, expect, it, vi } from "vitest";

// Tauri の API を差し替えて、画面が本体と OS のダイアログに何を渡すかを確かめる
const tauri = vi.hoisted(() => ({ invoke: vi.fn(), save: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: tauri.invoke, isTauri: () => true }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ ask: vi.fn(), save: tauri.save }));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ writeText: vi.fn() }));

import { classifyCommandError, createTauriBackend, errorMessage } from "./backend";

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

  it("[LOG-008][LOG-009] 本体のコマンドが失敗したら、コマンド名と固定のエラー分類だけをデバッグ用のログに書き、画面には元の失敗を返す", async () => {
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

  it("[LOG-008][LOG-009] パスを含むフォルダエラーも固定のエラー分類だけを記録し、元の文面をログに送らない", async () => {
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

  it("[LOG-008][LOG-009] マイクが無い録音開始は音声の失敗にし、文の途中の「接続」では通信にしない", async () => {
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
    expect(classifyCommandError("ログを送れませんでした: 提出が多すぎます。1 時間ほど待ってください（HTTP 429）")).toBe(
      "rateLimit",
    );
  });

  it("[LOG-008][LOG-009] 保存失敗の後ろに続くパスの「接続」は、入出力の失敗のままにする", async () => {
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

  it("[LOG-011] 保存先のダイアログで選べる種類は ZIP（.zip）だけで、選んだ場所を本体に渡す。取り消したら何もしない", async () => {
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
