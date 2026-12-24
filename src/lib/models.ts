// 設定画面のモデルの選択肢と、選んでいるモデルについての知らせの文。

import { DEFAULT_SETTINGS, TRANSCRIPTION_MODEL, type ModelChoice, type ModelListView } from "./types";

export interface ModelOption {
  /** API に渡すモデル ID */
  value: string;
  label: string;
}

/** Claude のモデルの一覧を 1 度も取れていないときの選択肢。`note` は名前の後に添える説明 */
const BUILTIN_CLAUDE_MODELS = [
  { value: "claude-opus-5-6", name: "Claude Opus 5.6", note: "" },
  { value: "claude-sonnet-5-6", name: "Claude Sonnet 5.6", note: "（速くて安い）" },
  { value: "claude-opus-5-5", name: "Claude Opus 5.5", note: "" },
  { value: "claude-sonnet-5-5", name: "Claude Sonnet 5.5", note: "" },
  { value: "claude-haiku-5-5", name: "Claude Haiku 5.5", note: "（最も速くて安い）" },
  { value: "claude-fable-5-2", name: "Claude Fable 5.2", note: "（最も高性能・高価）" },
];

/** OpenAI の一覧を 1 度も取れていないときの、文字起こしのモデルの選択肢 */
const BUILTIN_TRANSCRIPTION_MODELS: ModelOption[] = [
  { value: "gpt-transcribe" satisfies typeof TRANSCRIPTION_MODEL, label: "gpt-transcribe（標準）" },
];

const lifecycleNote = (model: ModelChoice) => {
  if (model.retiresOn) return `（${model.retiresOn} に終了予定）`;
  return model.deprecated ? "（非推奨）" : "";
};

function toOptions(models: ModelChoice[], standard: string): ModelOption[] {
  return models.map((model) => ({
    value: model.id,
    label: `${model.displayName ?? model.id}${model.id === standard ? "（標準）" : ""}${lifecycleNote(model)}`,
  }));
}

/**
 * 議事録・チャットと、会議の相棒のモデルの選択肢。「（標準）」は用途ごとの最初の値に付ける。
 * 相棒には、応答の形式を指定できないモデルを出さない
 */
export function claudeOptions(view: ModelListView | undefined, use: "chat" | "companion"): ModelOption[] {
  const standard = use === "companion" ? DEFAULT_SETTINGS.companionModel : DEFAULT_SETTINGS.claudeModel;
  if (!view?.models) {
    return BUILTIN_CLAUDE_MODELS.map(({ value, name, note }) => ({
      value,
      label: `${name}${value === standard ? "（標準）" : ""}${note}`,
    }));
  }
  const models = use === "companion" ? view.models.filter((model) => model.companion) : view.models;
  return toOptions(models, standard);
}

/** OpenAI の文字起こしのモデルの選択肢 */
export function openAiTranscriptionOptions(view: ModelListView | undefined): ModelOption[] {
  const models = view?.models?.filter((model) => model.selectable) ?? [];
  return models.length > 0 ? toOptions(models, TRANSCRIPTION_MODEL) : BUILTIN_TRANSCRIPTION_MODELS;
}

/** 入力の欄と併せて出す、接続先の一覧の選択肢。`filter` は名前の一部（大文字と小文字を区別しない） */
export function pickerOptions(view: ModelListView | undefined, filter: string): ModelOption[] {
  const needle = filter.trim().toLowerCase();
  const models = (view?.models ?? []).filter(
    (model) =>
      model.selectable &&
      (model.id.toLowerCase().includes(needle) || (model.displayName ?? "").toLowerCase().includes(needle)),
  );
  return toOptions(models, "");
}

/** 選んでいるモデルについて知らせること。保存してあるモデルは書き換えない */
export function modelNotice(
  view: ModelListView | undefined,
  selected: string,
  use: "chat" | "companion" | "transcription",
): string | null {
  if (!view?.models || !selected) return null;
  const model = view.models.find((candidate) => candidate.id === selected);
  const name = `選んでいるモデル「${selected}」は`;
  if (model?.retiresOn) return `${name}、${model.retiresOn} に提供が終わる予定です。`;
  if (!model || !model.selectable) return `${name}、接続先の一覧にありません。`;
  if (use === "companion" && !model.companion) return `${name}、会議の相棒が使う応答の形式に対応していません。`;
  return model.deprecated ? `${name}非推奨です。` : null;
}

/** 一覧を取得できなかったときの文。`fallback` は、代わりに使うものの説明 */
export function modelListError(target: string, view: ModelListView | undefined, fallback: string): string | null {
  if (!view?.error) return null;
  const used = view.models ? "保存してある一覧を表示しています。" : fallback;
  return `${target}のモデルの一覧を取得できませんでした: ${view.error}。${used}`;
}
