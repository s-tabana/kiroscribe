import type { TranscriptionProvider } from "./types";

export const OPENROUTER_BASE_URL = "https://openrouter.ai/api/v1";
export const CUSTOM_URL_MAX_LEN = 2048;

export const MSG_INVALID_CUSTOM_URL =
  "接続先 URL は https:// で始まる有効な URL を入力してください（ユーザー名・パスワード・クエリ・フラグメントは含められません）";
export const MSG_MISSING_CUSTOM_MODEL = "文字起こしのモデル名を入力してください";
export const MSG_SAVE_CUSTOM_URL_FIRST =
  "接続先 URL を保存してから、OpenAI 互換 API のキーを保存してください";

export const TRANSCRIPTION_PROVIDERS: ReadonlyArray<{ value: TranscriptionProvider; label: string }> = [
  { value: "openai", label: "OpenAI" },
  { value: "openrouter", label: "OpenRouter" },
  { value: "custom", label: "その他（OpenAI 互換）" },
];

export const TRANSCRIPTION_PROVIDER_LABEL: Record<TranscriptionProvider, string> = {
  openai: "OpenAI",
  openrouter: "OpenRouter",
  custom: "OpenAI 互換 API",
};

const NON_WHITESPACE_CONTROL = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/;
const WHITESPACE_OR_CONTROL = /[\s\u0000-\u001f\u007f-\u009f]/;

/**
 * 「その他（OpenAI 互換）」の接続先 URL を検証し、末尾の `/` と `/audio/transcriptions` を除いて返す。
 * 不正な場合は null。
 */
export function normalizeCustomBaseUrl(raw: string): string | null {
  if (NON_WHITESPACE_CONTROL.test(raw)) return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > CUSTOM_URL_MAX_LEN) return null;
  if (WHITESPACE_OR_CONTROL.test(trimmed)) return null;
  if (trimmed.includes("?") || trimmed.includes("#")) return null;
  if (!trimmed.slice(0, 8).toLowerCase().startsWith("https://")) return null;
  const authority = trimmed.slice(8).split("/", 1)[0];
  if (!authority || authority.includes("@") || authority.includes("\\")) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (
    parsed.protocol !== "https:" ||
    !parsed.hostname ||
    parsed.username !== "" ||
    parsed.password !== "" ||
    parsed.search !== "" ||
    parsed.hash !== ""
  ) {
    return null;
  }
  let normalized = parsed.toString().replace(/\/+$/, "");
  if (normalized.endsWith("/audio/transcriptions")) {
    normalized = normalized.slice(0, -"/audio/transcriptions".length).replace(/\/+$/, "");
  }
  return normalized;
}

/** 有効な「その他（OpenAI 互換）」接続先 URL からオリジン（`https://<ホスト>[:<ポート>]`）を返す。 */
export function customBaseUrlOrigin(raw: string): string | null {
  const normalized = normalizeCustomBaseUrl(raw);
  if (!normalized) return null;
  try {
    return new URL(normalized).origin;
  } catch {
    return null;
  }
}
