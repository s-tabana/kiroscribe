import { afterEach, describe, expect, it } from "vitest";
import { bundledAssetFile, classifyUiError, installDebugLogging } from "./debugLog";
import { createMemoryBackend } from "./memoryBackend";

describe("installDebugLogging", () => {
  let uninstall: (() => void) | null = null;
  afterEach(() => uninstall?.());

  it("[LOG-008][LOG-059] 画面を開いたことと、捕捉されなかったエラーの固定分類・同梱アセット名だけをログに書く", async () => {
    const backend = createMemoryBackend();
    uninstall = installDebugLogging(backend, window, "main");

    window.dispatchEvent(
      new ErrorEvent("error", {
        message: "Uncaught TypeError: C:\\Users\\taro\\secret.txt is undefined",
        error: new TypeError("C:\\Users\\taro\\secret.txt is undefined"),
        filename: "tauri://localhost/assets/index-abc123.js?v=1",
        lineno: 42,
      }),
    );
    window.dispatchEvent(
      new ErrorEvent("error", {
        message: "file error",
        error: new ReferenceError("D:\\顧客\\見積書.xlsx"),
        filename: "file:///C:/Users/taro/app.js",
        lineno: 99,
      }),
    );
    const rejection = new Event("unhandledrejection") as PromiseRejectionEvent;
    Object.defineProperty(rejection, "reason", { value: "C:\\Users\\taro\\ノートを保存できませんでした" });
    window.dispatchEvent(rejection);

    expect(backend.debugLog).toEqual([
      { level: "info", event: "ui.loaded", fields: { view: "main" } },
      {
        level: "error",
        event: "ui.error",
        fields: { view: "main", kind: "typeError", file: "assets/index-abc123.js", line: 42 },
      },
      {
        level: "error",
        event: "ui.error",
        fields: { view: "main", kind: "referenceError" },
      },
      {
        level: "error",
        event: "ui.unhandled_rejection",
        fields: { view: "main", kind: "string" },
      },
    ]);

    uninstall();
    uninstall = null;
    window.dispatchEvent(new ErrorEvent("error", { message: "after" }));
    expect(backend.debugLog).toHaveLength(4);
  });

  it("[LOG-009][LOG-060][LOG-061] 同梱アセット以外の URL・ローカルパス・API キー風の名前は file から除外する", () => {
    expect(bundledAssetFile("tauri://localhost/assets/index-Ab12_34.js?token=secret")).toBe("assets/index-Ab12_34.js");
    expect(bundledAssetFile("https://tauri.localhost/assets/chunk-1.mjs")).toBe("assets/chunk-1.mjs");
    expect(bundledAssetFile("file:///C:/Users/taro/assets/index-1.js")).toBeUndefined();
    expect(bundledAssetFile("https://evil.example.com/assets/index-1.js")).toBeUndefined();
    expect(bundledAssetFile("tauri://localhost/assets/../secret.js")).toBeUndefined();
    expect(bundledAssetFile("tauri://localhost/assets/sk-secret.js")).toBeUndefined();
    expect(bundledAssetFile("C:\\Users\\taro\\index.js")).toBeUndefined();

    expect(classifyUiError(new RangeError("secret"))).toBe("rangeError");
    expect(classifyUiError(new DOMException("aborted", "AbortError"))).toBe("abortError");
    expect(classifyUiError({ nested: "secret" })).toBe("unknown");
  });

  it("[LOG-008] 相棒のウィンドウの種別（companion）を ui.loaded に記録する", () => {
    const backend = createMemoryBackend();
    uninstall = installDebugLogging(backend, window, "companion");
    expect(backend.debugLog).toEqual([{ level: "info", event: "ui.loaded", fields: { view: "companion" } }]);
  });
});
