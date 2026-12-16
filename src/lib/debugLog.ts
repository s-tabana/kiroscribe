import type { Backend } from "./backend";

/** `ui.error` / `ui.unhandled_rejection` に書く固定のエラー分類（自由記述のエラー文は送らない）。 */
export type UiErrorKind =
  | "typeError"
  | "referenceError"
  | "rangeError"
  | "syntaxError"
  | "uriError"
  | "domException"
  | "abortError"
  | "error"
  | "string"
  | "unknown";

/** 捕捉されなかったエラーの型名だけを固定の分類にする（エラー文の本文は読まない）。 */
export function classifyUiError(reason: unknown): UiErrorKind {
  if (typeof DOMException !== "undefined" && reason instanceof DOMException) {
    return reason.name === "AbortError" ? "abortError" : "domException";
  }
  if (reason instanceof Error) {
    switch (reason.name) {
      case "TypeError":
        return "typeError";
      case "ReferenceError":
        return "referenceError";
      case "RangeError":
        return "rangeError";
      case "SyntaxError":
        return "syntaxError";
      case "URIError":
        return "uriError";
      case "AbortError":
        return "abortError";
      default:
        return "error";
    }
  }
  if (typeof reason === "string") return "string";
  return "unknown";
}

const BUNDLED_ASSET_PATTERN = /^assets\/([A-Za-z0-9_-]{1,64})\.(js|mjs)$/;

/**
 * アプリに同梱されたバンドルアセット（`assets/<name>.js` または `.mjs`）のときだけ相対名を返す。
 * ローカルパス・`file://`・外部 URL・クエリ文字列は除外する。
 */
export function bundledAssetFile(source: string | undefined, targetOrigin?: string): string | undefined {
  if (!source) return undefined;
  let parsed: URL;
  try {
    parsed = new URL(source);
  } catch {
    return undefined;
  }
  const isTauriOrigin =
    parsed.protocol === "tauri:" ||
    ((parsed.protocol === "http:" || parsed.protocol === "https:") &&
      (parsed.hostname === "tauri.localhost" || (targetOrigin !== undefined && parsed.origin === targetOrigin)));
  if (!isTauriOrigin) return undefined;
  const rel = parsed.pathname.replace(/^\/+/, "");
  const matched = BUNDLED_ASSET_PATTERN.exec(rel);
  if (!matched) return undefined;
  if (matched[1].toLowerCase().startsWith("sk-")) return undefined;
  return rel;
}

/**
 * 画面の出来事をデバッグ用のログに書く: 画面を開いたことと、捕捉されなかったエラーの分類。
 * 書くのは画面の種別・固定のエラー分類・アプリ同梱アセット名と行番号だけで、エラー文やノートの内容は書かない。
 * 戻り値を呼ぶと、書くのをやめる。
 */
export function installDebugLogging(
  backend: Backend,
  target: Window,
  view: "main" | "popup" | "companion",
): () => void {
  const write = (level: "info" | "error", event: string, fields?: Record<string, unknown>) => {
    void backend.writeDebugLog(level, event, fields).catch(() => undefined);
  };
  const targetOrigin =
    target.location && (target.location.protocol === "http:" || target.location.protocol === "https:")
      ? target.location.origin
      : undefined;
  const onError = (event: ErrorEvent) => {
    const file = bundledAssetFile(event.filename, targetOrigin);
    const fields: Record<string, unknown> = {
      view,
      kind: classifyUiError(event.error ?? event.message),
    };
    if (file !== undefined) {
      fields.file = file;
      if (typeof event.lineno === "number" && Number.isInteger(event.lineno) && event.lineno > 0) {
        fields.line = event.lineno;
      }
    }
    write("error", "ui.error", fields);
  };
  const onRejection = (event: PromiseRejectionEvent) => {
    write("error", "ui.unhandled_rejection", { view, kind: classifyUiError(event.reason) });
  };
  target.addEventListener("error", onError);
  target.addEventListener("unhandledrejection", onRejection);
  write("info", "ui.loaded", { view });
  return () => {
    target.removeEventListener("error", onError);
    target.removeEventListener("unhandledrejection", onRejection);
  };
}
