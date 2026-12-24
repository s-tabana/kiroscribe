import { createContext, useContext } from "react";
import { invoke as tauriInvoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { ask, save } from "@tauri-apps/plugin-dialog";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import type {
  AiKind,
  ApiKeyStatus,
  AudioDevice,
  BrowserListing,
  ChatMessage,
  CompanionLive,
  CompanionNotice,
  CompanionView,
  CompanionWindowPayload,
  DebugLogStatus,
  DeltaEvent,
  ExportOptions,
  ExportResult,
  Guide,
  LevelEvent,
  LogSubmission,
  LogSubmitProgress,
  MeetingSignalStatus,
  ModelListView,
  Note,
  NotePatch,
  NoteSummary,
  OpenCompanionDetailRequest,
  OpenNoteRequest,
  PopupPayload,
  Provider,
  RecordingErrorEvent,
  RecordingStatus,
  SearchIndexStatus,
  ReleaseNotes,
  Segment,
  RevisedSettings,
  Settings,
  TranscriptBreak,
  UpdateStatus,
} from "./types";
import { createMemoryBackend } from "./memoryBackend";

export type Unsubscribe = () => void;

/**
 * 画面から見たバックエンド。Tauri 上では Rust のコマンドを呼び、
 * ブラウザ（デザイン確認用のプレビュー）やテストではメモリ上の実装を使う。
 */
export interface Backend {
  /** プレビュー実装かどうか（画面に注記を出すため） */
  readonly isPreview: boolean;
  listNotes(): Promise<NoteSummary[]>;
  /**
   * 検索の文字を、タイトル・自分のメモ・議事録・文字起こしのどれかに含むノートの ID を返す
   * （大文字と小文字は区別しない）
   */
  searchNotes(query: string): Promise<string[]>;
  createNote(): Promise<Note>;
  getNote(id: string): Promise<Note>;
  updateNote(id: string, patch: NotePatch): Promise<Note>;
  deleteNote(id: string): Promise<void>;
  getSettings(): Promise<RevisedSettings>;
  /** 前のホスト用のキーを削除したときは deletedCustomKey を返す。 */
  saveSettings(settings: Settings, autoRecordChanged?: boolean): Promise<RevisedSettings & { deletedCustomKey?: true }>;
  getApiKeyStatus(): Promise<ApiKeyStatus>;
  /** 空文字を渡すと削除。値は保存後に画面へ返さない */
  setApiKey(provider: Provider, value: string): Promise<ApiKeyStatus>;
  /** 保存してあるモデルの一覧を返す。通信しない */
  getModelList(provider: Provider): Promise<ModelListView>;
  /**
   * 接続先からモデルの一覧を取り直して返す。失敗したときは、保存してある一覧と理由を返す。
   * キーが未登録のときは通信しない。「その他」は保存してある接続先 URL から取る
   */
  refreshModelList(provider: Provider): Promise<ModelListView>;
  /** 確認ダイアログ。kind は見た目（既定は警告。削除などの取り消せない操作用） */
  confirm(message: string, title?: string, kind?: "warning" | "info"): Promise<boolean>;

  // ---- 会議の相棒の資料の索引 ----
  getSearchIndexStatus(): Promise<SearchIndexStatus>;
  /** フォルダを選ぶダイアログ（本体が出す）で選んだフォルダを、探すフォルダに足す。取り消したら null */
  addSearchFolder(): Promise<SearchIndexStatus | null>;
  removeSearchFolder(path: string): Promise<SearchIndexStatus>;
  /** 「中身を送らない」を切り替える */
  setSearchFolderNoContent(path: string, value: boolean): Promise<SearchIndexStatus>;
  /** 索引を空にして作り直す（相棒がオフなら、理由のメッセージで reject する） */
  rebuildSearchIndex(): Promise<SearchIndexStatus>;
  /**
   * 索引の状態の知らせを待ち受ける。`onReady` は、待ち受けの登録が済んだときに呼ぶ
   * （それより前に届いた知らせは受け取れないので、登録が済んでから状態を読み直す）
   */
  onSearchIndexStatus(cb: (status: SearchIndexStatus) => void, onReady?: () => void): Unsubscribe;

  // ---- 会議の相棒の結果 ----
  getCompanionState(noteId: string): Promise<CompanionView>;
  openCompanionFile(noteId: string, segmentId: number): Promise<void>;
  openCompanionNote(noteId: string, segmentId: number): Promise<string>;
  /** ブラウザの資料を、既定のブラウザで開く（いまも索引にある URL だけ） */
  openCompanionPage(noteId: string, segmentId: number): Promise<void>;
  /** 設定の欄に一覧にする、Chrome と Edge のプロファイル */
  getBrowserProfiles(): Promise<BrowserListing[]>;
  appendCompanionResult(noteId: string, segmentId: number): Promise<Note>;
  onCompanionUpdated(cb: (live: CompanionLive) => void, onReady?: () => void): Unsubscribe;
  onCompanionNotice(cb: (notice: CompanionNotice) => void): Unsubscribe;

  // ---- 会議の相棒の専用ウィンドウ ----
  getCompanionWindowState(): Promise<CompanionWindowPayload | null>;
  expandCompanionWindow(): Promise<CompanionWindowPayload | null>;
  collapseCompanionWindow(): Promise<CompanionWindowPayload | null>;
  closeCompanionWindow(): Promise<void>;
  resizeCompanionWindow(height: number): Promise<void>;
  openCompanionNoteInMain(noteId: string, segmentId: number): Promise<void>;
  openCompanionDetail(noteId: string, segmentId: number): Promise<void>;
  onCompanionWindowUpdate(cb: (payload: CompanionWindowPayload) => void, onReady?: () => void): Unsubscribe;
  onOpenCompanionDetail(cb: (req: OpenCompanionDetailRequest) => void): Unsubscribe;

  // ---- 録音・文字起こし ----
  listAudioDevices(): Promise<AudioDevice[]>;
  listSegments(noteId: string): Promise<Segment[]>;
  /** 文字起こしの区切り（開始時刻順）。区切りのないノートは空 */
  listTranscriptBreaks(noteId: string): Promise<TranscriptBreak[]>;
  getRecordingStatus(): Promise<RecordingStatus>;
  startRecording(noteId: string): Promise<RecordingStatus>;
  pauseRecording(): Promise<RecordingStatus>;
  resumeRecording(): Promise<RecordingStatus>;
  /** 停止し、残りの文字起こしが終わってから解決する */
  stopRecording(): Promise<RecordingStatus>;
  onRecordingStatus(cb: (status: RecordingStatus) => void, onReady?: () => void): Unsubscribe;
  onSegment(cb: (segment: Segment) => void, onReady?: () => void): Unsubscribe;
  /** 文字起こしのあるノートで録音が始まり、区切りが付いた */
  onTranscriptBreak(cb: (added: TranscriptBreak) => void): Unsubscribe;
  onLevel(cb: (event: LevelEvent) => void): Unsubscribe;
  onRecordingError(cb: (event: RecordingErrorEvent) => void): Unsubscribe;
  // ---- AI 議事録・チャット ----
  /** メモと文字起こしから議事録を作って保存し、更新後のノートを返す。途中経過は onEnhanceDelta */
  enhanceNote(noteId: string): Promise<Note>;
  cancelAi(noteId: string, kind: AiKind): Promise<void>;
  onEnhanceDelta(cb: (event: DeltaEvent) => void, onReady?: () => void): Unsubscribe;
  listChatMessages(noteId: string): Promise<ChatMessage[]>;
  /** 質問を送り、保存された回答を返す。途中経過は onChatDelta */
  sendChatMessage(noteId: string, content: string): Promise<ChatMessage>;
  clearChatMessages(noteId: string): Promise<void>;
  onChatDelta(cb: (event: DeltaEvent) => void): Unsubscribe;

  // ---- 書き出し ----
  exportMarkdown(noteId: string, options: ExportOptions): Promise<ExportResult>;
  copyText(text: string): Promise<void>;
  /** 保存ダイアログを出して Markdown を保存する。保存したパス、取り消したら null */
  saveMarkdown(noteId: string, options: ExportOptions, fileName: string): Promise<string | null>;

  // ---- 会議の自動検出 ----
  /** 自動検出でノートが作られた */
  onNoteCreated(cb: (note: Note) => void, onReady?: () => void): Unsubscribe;
  /** 自動録音を開始できずに本体が空のノートを削除した */
  onNoteDeleted(cb: (id: string) => void, onReady?: () => void): Unsubscribe;
  /** ポップアップから「ノートを開く」「議事録を作成」が押された */
  onOpenNote(cb: (request: OpenNoteRequest) => void): Unsubscribe;
  onOpenSettings(cb: () => void): Unsubscribe;
  /** ポップアップ用 */
  getPopupState(): Promise<PopupPayload | null>;
  /** 回答を待つ残りミリ秒。確認が終了していれば null */
  getRecordingCheckRemaining(noteId: string, deadline: number): Promise<number | null>;
  onPopupUpdate(cb: (payload: PopupPayload) => void, onReady?: () => void): Unsubscribe;
  closePopup(): Promise<void>;
  openNoteFromPopup(noteId: string, enhance: boolean): Promise<void>;
  openSettingsFromPopup(): Promise<void>;
  /**
   * 会議が終わったかの確認に答える。keep なら録音を続け、そうでなければ止めて保存する。
   * deadline は回答の照合用の期限。すでに終了した確認への答えは録音に反映しない。
   */
  answerRecordingCheck(noteId: string, deadline: number, keep: boolean): Promise<void>;
  /**
   * 録音セッションだけを根拠に会議を検出したときの、録音前の確認に答える。
   * record が true なら録音を始め、false なら録音せずポップアップを閉じる。
   * requestId は確認の識別番号（もう出していない確認への答えは、録音に触れない）
   */
  answerMeetingConfirm(requestId: number, record: boolean): Promise<void>;
  /** 信号の源ごとの状態（ブラウザの拡張機能、Slack、Zoom の会議の窓、マイクの使用） */
  getMeetingSignalStatus(): Promise<MeetingSignalStatus>;
  /** 状態が変わったとき。番号（revision）が小さい知らせは、画面が捨てる */
  onMeetingSignalStatus(cb: (status: MeetingSignalStatus) => void, onReady?: () => void): Unsubscribe;
  /**
   * Chromium 系に読み込むフォルダと、Firefox 系の署名済み xpi のフォルダを開く。
   * 開けなかったときは、パスを含まない理由で reject する
   */
  openMeetingExtension(): Promise<void>;

  // ---- デバッグ用のログ ----
  /** 「詳しい記録」の期限（オフなら verboseUntil が null） */
  getDebugLogStatus(): Promise<DebugLogStatus>;
  /** 「詳しい記録」を切り替える（オンにすると 24 時間） */
  setDebugVerbose(enabled: boolean): Promise<DebugLogStatus>;
  /**
   * 画面の出来事をデバッグ用のログに書く。本体は許可リストで検証した出来事と欄だけを残す。
   * 自由記述のエラー文・本文・ローカルのパス・利用者名・API キーは渡さない。
   * 書けなくても reject しない
   */
  writeDebugLog(level: "info" | "error", event: string, fields?: Record<string, unknown>): Promise<void>;
  /**
   * 保存ダイアログを出して、デバッグ用のログ（ログ・会議の検出の記録・環境の情報をまとめた zip）を保存する。
   * 保存したパス、取り消したら null
   */
  saveDebugBundle(fileName: string): Promise<string | null>;
  /**
   * デバッグ用のログを zip にまとめて、ログの回収の入口に送る。返すのは提出の番号と受け取った時刻。
   * 送れなかったら理由のメッセージで reject する。進み具合は onLogSubmitProgress
   */
  submitDebugLogs(requestId: string): Promise<LogSubmission>;
  onLogSubmitProgress(cb: (progress: LogSubmitProgress) => void): Promise<Unsubscribe>;

  // ---- バージョン・ヘルプ ----
  getAppVersion(): Promise<string>;
  /** 使い方。取得できないときは保存済みか同梱の内容が返る（source で分かる） */
  getGuide(): Promise<Guide>;
  getReleaseNotes(): Promise<ReleaseNotes>;
  /** https:// の URL を外部ブラウザで開く（アプリの画面は遷移させない） */
  openExternal(url: string): Promise<void>;

  // ---- アプリ内更新 ----
  getUpdateStatus(): Promise<UpdateStatus>;
  /** 手動の確認。確認できなかったら理由のメッセージで reject する */
  checkForUpdate(): Promise<UpdateStatus>;
  /** インストールする（まだならダウンロードしてから）。成功するとアプリが終了して起動し直される。進み具合は onUpdateStatus */
  installUpdate(): Promise<void>;
  onUpdateStatus(cb: (status: UpdateStatus) => void, onReady?: () => void): Unsubscribe;
  /**
   * 自動で更新したあと、ウィンドウを表示しているときに 1 回だけ、更新後のバージョンを返す。
   * 知らせるものがない・ウィンドウを閉じている間は null
   */
  takeUpdateNotice(): Promise<string | null>;
  /** 閉じていたメインウィンドウが表示された */
  onMainShown(cb: () => void, onReady?: () => void): Unsubscribe;
  /** 設定が、設定画面の外（タスクトレイのメニュー）で変わった。保存後の設定と、自動録音の通し番号が渡る */
  onSettingsChanged(cb: (settings: RevisedSettings) => void): Promise<Unsubscribe>;
}

function subscribeAsync<T>(event: string, cb: (payload: T) => void): Promise<Unsubscribe> {
  return listen<T>(event, (e) => cb(e.payload));
}

/** Tauri のイベント購読を、同期的に解除できる形にする。`onReady` は、購読の登録が済んだときに呼ぶ */
function subscribe<T>(event: string, cb: (payload: T) => void, onReady?: () => void): Unsubscribe {
  let disposed = false;
  let unlisten: (() => void) | null = null;
  void subscribeAsync<T>(event, cb).then((fn) => {
    if (disposed) fn();
    else {
      unlisten = fn;
      onReady?.();
    }
  });
  return () => {
    disposed = true;
    unlisten?.();
  };
}

/** `ui.command_failed` に書く固定のエラー分類（自由記述のエラー文はログへ送らない）。 */
export type UiCommandErrorKind =
  | "notFound"
  | "missingApiKey"
  | "authError"
  | "rateLimit"
  | "apiError"
  | "network"
  | "timeout"
  | "database"
  | "secretStore"
  | "audio"
  | "busy"
  | "cancelled"
  | "refused"
  | "invalidInput"
  | "io"
  | "permissionDenied"
  | "signature"
  | "releaseNotFound"
  | "unsupportedTarget"
  | "tooLarge"
  | "notConfigured"
  | "commandError"
  | "error"
  | "unknown";

/**
 * 本体が返す固定の文の先頭と、その分類。
 * 長い方を先に採用する。後ろに続く自由な文（パスや OS の文）は見ない。
 */
const COMMAND_ERROR_PREFIXES: ReadonlyArray<readonly [string, UiCommandErrorKind]> = [
  ["音声デバイスのエラー:", "audio"],
  ["マイクが見つかりません", "audio"],
  ["音声の出力デバイスが見つかりません", "audio"],
  ["相手の声（システム音声）の取り込みは Windows のみ対応しています", "audio"],
  ["録音していません", "audio"],
  ["録音を停止してから更新してください", "busy"],
  ["AI が議事録や回答を作成しています。終わってから更新してください", "busy"],
  ["更新を実行中です", "busy"],
  ["前の録音の文字起こしを仕上げています。", "busy"],
  ["別のノートで録音中です。", "busy"],
  ["録音中のノートは削除できません。", "busy"],
  ["このノートの議事録を作成中です", "busy"],
  ["回答を作成中です", "busy"],
  ["デバッグ用のログを提出しています。", "busy"],
  ["アプリを終了しています", "busy"],
  ["応答がなくタイムアウトしました", "timeout"],
  ["相棒: 時間切れ", "timeout"],
  ["ログを送れませんでした。応答がなく時間切れになりました", "timeout"],
  ["ログを送れませんでした。", "network"],
  ["接続できませんでした。", "network"],
  ["通信に失敗しました", "network"],
  ["ログを送れませんでした。送り先につながりませんでした。", "network"],
  ["ログを送れませんでした。通信に失敗しました", "network"],
  ["更新を確認できませんでした。インターネット接続を確認して", "network"],
  ["更新をダウンロードできませんでした。インターネット接続を確認して", "network"],
  ["API キーが設定されていません", "missingApiKey"],
  ["OpenAI の API キーが正しくないか、権限がありません", "authError"],
  ["OpenRouter の API キーが正しくないか、権限がありません", "authError"],
  ["OpenAI 互換 API の API キーが正しくないか、権限がありません", "authError"],
  ["Anthropic の API キーが正しくないか、権限がありません", "authError"],
  ["OpenAI の利用上限に達しました", "rateLimit"],
  ["OpenRouter の利用上限に達しました", "rateLimit"],
  ["OpenAI 互換 API の利用上限に達しました", "rateLimit"],
  ["Anthropic の利用上限に達しました", "rateLimit"],
  ["ログの提出が続いたため、送り先が受け付けませんでした。", "rateLimit"],
  ["中止しました", "cancelled"],
  ["データベースエラー:", "database"],
  ["ノートのデータベースを開けません", "database"],
  ["以前のアプリ（Kiroku）のデータを引き継げませんでした:", "database"],
  ["データベース（", "database"],
  ["設定を読み込めませんでした:", "database"],
  ["資格情報ストアのエラー:", "secretStore"],
  ["API キーの保存先を開けませんでした:", "secretStore"],
  ["設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした", "secretStore"],
  ["ノートが見つかりません", "notFound"],
  ["ファイルが見つかりません（移動または削除された可能性があります）", "notFound"],
  ["相棒の結果が見つかりません", "notFound"],
  ["このページは、ブラウザの履歴とブックマークの索引にありません", "notFound"],
  ["このリンクは開けません", "invalidInput"],
  ["このフォルダは一覧にありません", "notFound"],
  ["公開されているリリースがありません", "notFound"],
  ["Chromium 系に読み込む拡張機能のフォルダがありません", "notFound"],
  ["Firefox 系に入れる署名済みの拡張機能がありません", "notFound"],
  ["すでに追加してあるフォルダと中身が重なるため", "invalidInput"],
  ["フォルダを選んでください", "invalidInput"],
  ["フォルダを選べませんでした:", "invalidInput"],
  ["ショートカットやリンク（ジャンクション・シンボリックリンク）のフォルダは追加できません。", "invalidInput"],
  ["保存できるのは .md / .markdown / .txt ファイルだけです", "invalidInput"],
  ["保存できるのは .zip ファイルだけです", "invalidInput"],
  ["質問を入力してください", "invalidInput"],
  ["メモも文字起こしもないため、議事録を作れません。", "invalidInput"],
  ["このリンクは開けません（https:// で始まるリンクだけを開けます）", "invalidInput"],
  ["接続先 URL は https:// で始まる有効な URL を入力してください", "invalidInput"],
  ["文字起こしのモデル名を入力してください", "invalidInput"],
  ["接続先 URL を保存してから、OpenAI 互換 API のキーを保存してください", "invalidInput"],
  ["ファイルを保存できませんでした:", "io"],
  ["ファイルを開けませんでした", "io"],
  ["入出力エラー:", "io"],
  ["ブラウザを開けませんでした:", "io"],
  ["フォルダを追加できません:", "io"],
  ["ログは送りましたが、送り先の応答を読めませんでした", "io"],
  ["自動起動の登録先を開けません:", "io"],
  ["自動起動に登録できません:", "io"],
  ["自動起動の登録を消せません:", "io"],
  ["拡張機能を入れるフォルダを開けませんでした", "io"],
  ["ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました", "signature"],
  ["更新の情報を取得できませんでした。", "releaseNotFound"],
  ["このパソコンの環境向けの更新は配布されていません", "unsupportedTarget"],
  ["ログが大きすぎるため", "tooLarge"],
  ["ログの送り先がまだ設定されていないため、", "notConfigured"],
  ["OpenAI がエラーを返しました（HTTP ", "apiError"],
  ["OpenRouter がエラーを返しました（HTTP ", "apiError"],
  ["OpenAI 互換 API がエラーを返しました（HTTP ", "apiError"],
  ["OpenAI の応答を読み取れませんでした", "apiError"],
  ["OpenRouter の応答を読み取れませんでした", "apiError"],
  ["OpenAI 互換 API の応答を読み取れませんでした", "apiError"],
  ["Anthropic がエラーを返しました（HTTP ", "apiError"],
  ["GitHub から取得できませんでした（HTTP ", "apiError"],
  ["ログの送り先がエラーを返しました（HTTP ", "apiError"],
  ["ログを送れませんでした: ", "apiError"],
  ["議事録を作成できませんでした（応答が空でした）。", "apiError"],
  ["回答が空でした。", "apiError"],
  ["使い方の内容が空でした", "apiError"],
  ["Claude がこの内容への回答を控えました。", "refused"],
  ["更新を確認できませんでした:", "commandError"],
  ["更新をインストールできませんでした:", "commandError"],
  ["デバッグ用のログをまとめられませんでした:", "commandError"],
  ["デバッグ用のログを書けない状態です", "commandError"],
  ["新しいバージョンは見つかっていません。先に更新を確認してください", "commandError"],
  ["会議の相棒がオフのときは、索引を作り直せません", "commandError"],
  ["データの変換に失敗しました:", "commandError"],
];

function kindByFixedPrefix(message: string): UiCommandErrorKind | undefined {
  let matched: { length: number; kind: UiCommandErrorKind } | undefined;
  for (const [prefix, kind] of COMMAND_ERROR_PREFIXES) {
    if (message.startsWith(prefix) && (matched === undefined || prefix.length > matched.length)) {
      matched = { length: prefix.length, kind };
    }
  }
  return matched?.kind;
}

/**
 * ログの提出で、入口の説明の前後をアプリの固定の文が囲み、末尾がアプリの付ける「（HTTP 429）」のとき。
 * 入口の説明そのものは見ない。
 */
function isLogSubmitRateLimit(message: string): boolean {
  return message.startsWith("ログを送れませんでした: ") && message.endsWith("（HTTP 429）");
}

/** 固定の文の先頭に一致した分類。一致しなければ undefined。 */
export function commandErrorKindByPrefix(message: string): UiCommandErrorKind | undefined {
  if (isLogSubmitRateLimit(message)) return "rateLimit";
  return kindByFixedPrefix(message);
}

/** 本体のコマンドが返したエラーを固定の分類名に変換する（元の文面はログに出さない）。 */
export function classifyCommandError(err: unknown): UiCommandErrorKind {
  if (typeof err === "string") {
    return commandErrorKindByPrefix(err) ?? "commandError";
  }
  if (err instanceof Error) return "error";
  return "unknown";
}

/**
 * 本体のコマンドを呼ぶ。失敗したら、どのコマンドがどの分類で失敗したかをデバッグ用のログに書いてから、失敗を返す
 * （ログに書くのはコマンドの名前と固定のエラー分類だけ。引数とエラー文の本文は書かない）。
 */
async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await tauriInvoke<T>(command, args);
  } catch (err) {
    if (command !== "write_debug_log") {
      const fields = { command, kind: classifyCommandError(err) };
      void tauriInvoke("write_debug_log", { level: "error", event: "ui.command_failed", fields }).catch(() => undefined);
    }
    throw err;
  }
}

/** 結果も失敗も使わない */
const ignore = (): undefined => undefined;

export function createTauriBackend(): Backend {
  return {
    isPreview: false,
    listNotes: () => invoke("list_notes"),
    searchNotes: (query) => invoke("search_notes", { query }),
    createNote: () => invoke("create_note"),
    getNote: (id) => invoke("get_note", { id }),
    updateNote: (id, patch) => invoke("update_note", { id, patch }),
    deleteNote: (id) => invoke("delete_note", { id }),
    getSettings: () => invoke("get_settings"),
    saveSettings: (settings, autoRecordChanged) => invoke("save_settings", { settings, autoRecordChanged }),
    getApiKeyStatus: () => invoke("get_api_key_status"),
    setApiKey: (provider, value) => invoke("set_api_key", { provider, value }),
    getModelList: (provider) => invoke("get_model_list", { provider }),
    refreshModelList: (provider) => invoke("refresh_model_list", { provider }),
    confirm: (message, title = "Kiroscribe", kind = "warning") => ask(message, { title, kind }),

    getSearchIndexStatus: () => invoke("get_search_index_status"),
    addSearchFolder: () => invoke("add_search_folder"),
    removeSearchFolder: (path) => invoke("remove_search_folder", { path }),
    setSearchFolderNoContent: (path, value) => invoke("set_search_folder_no_content", { path, value }),
    rebuildSearchIndex: () => invoke("rebuild_search_index"),
    onSearchIndexStatus: (cb, onReady) => subscribe("search-index-status", cb, onReady),

    getCompanionState: (noteId) => invoke("get_companion_state", { noteId }),
    openCompanionFile: (noteId, segmentId) => invoke("open_companion_file", { noteId, segmentId }),
    openCompanionNote: (noteId, segmentId) => invoke("open_companion_note", { noteId, segmentId }),
    openCompanionPage: (noteId, segmentId) => invoke("open_companion_page", { noteId, segmentId }),
    getBrowserProfiles: () => invoke("get_browser_profiles"),
    appendCompanionResult: (noteId, segmentId) => invoke("append_companion_result", { noteId, segmentId }),
    onCompanionUpdated: (cb, onReady) => subscribe("companion-updated", cb, onReady),
    onCompanionNotice: (cb) => subscribe("companion-notice", cb),
    getCompanionWindowState: () => invoke("get_companion_window_state"),
    expandCompanionWindow: () => invoke("expand_companion_window"),
    collapseCompanionWindow: () => invoke("collapse_companion_window"),
    closeCompanionWindow: () => invoke("close_companion_window"),
    resizeCompanionWindow: (height) => invoke("resize_companion_window", { height }),
    openCompanionNoteInMain: (noteId, segmentId) => invoke("open_companion_note_in_main", { noteId, segmentId }),
    openCompanionDetail: (noteId, segmentId) => invoke("open_companion_detail", { noteId, segmentId }),
    onCompanionWindowUpdate: (cb, onReady) => subscribe("companion-window", cb, onReady),
    onOpenCompanionDetail: (cb) => subscribe("open-companion-detail", cb),

    listAudioDevices: () => invoke("list_audio_devices"),
    listSegments: (noteId) => invoke("list_segments", { noteId }),
    listTranscriptBreaks: (noteId) => invoke("list_transcript_breaks", { noteId }),
    getRecordingStatus: () => invoke("get_recording_status"),
    startRecording: (noteId) => invoke("start_recording", { noteId }),
    pauseRecording: () => invoke("pause_recording"),
    resumeRecording: () => invoke("resume_recording"),
    stopRecording: () => invoke("stop_recording"),
    onRecordingStatus: (cb, onReady) => subscribe("recording-status", cb, onReady),
    onSegment: (cb, onReady) => subscribe("transcript-segment", cb, onReady),
    onTranscriptBreak: (cb) => subscribe("transcript-break", cb),
    onLevel: (cb) => subscribe("audio-level", cb),
    onRecordingError: (cb) => subscribe("recording-error", cb),
    enhanceNote: (noteId) => invoke("enhance_note", { noteId }),
    cancelAi: (noteId, kind) => invoke("cancel_ai", { noteId, kind }),
    onEnhanceDelta: (cb, onReady) => subscribe("enhance-delta", cb, onReady),
    listChatMessages: (noteId) => invoke("list_chat_messages", { noteId }),
    sendChatMessage: (noteId, content) => invoke("send_chat_message", { noteId, content }),
    clearChatMessages: (noteId) => invoke("clear_chat_messages", { noteId }),
    onChatDelta: (cb) => subscribe("chat-delta", cb),
    exportMarkdown: (noteId, options) => invoke("export_markdown", { noteId, options }),
    copyText: (text) => writeText(text),
    async saveMarkdown(noteId, options, fileName) {
      const path = await save({
        defaultPath: fileName,
        // 本体（save_markdown）が受け付ける拡張子は .md・.markdown・.txt
        filters: [
          { name: "Markdown", extensions: ["md"] },
          { name: "テキスト", extensions: ["txt"] },
        ],
      });
      if (!path) return null;
      await invoke("save_markdown", { noteId, options, path });
      return path;
    },
    onNoteCreated: (cb, onReady) => subscribe("note-created", cb, onReady),
    onNoteDeleted: (cb, onReady) => subscribe("note-deleted", cb, onReady),
    onOpenNote: (cb) => subscribe("open-note", cb),
    onOpenSettings: (cb) => subscribe("open-settings", () => cb()),
    getPopupState: () => invoke("get_popup_state"),
    getRecordingCheckRemaining: (noteId, deadline) => invoke("get_recording_check_remaining", { noteId, deadline }),
    onPopupUpdate: (cb, onReady) => subscribe("meeting-popup", cb, onReady),
    closePopup: () => invoke("close_popup"),
    openNoteFromPopup: (noteId, enhance) => invoke("open_note_from_popup", { noteId, enhance }),
    openSettingsFromPopup: () => invoke("open_settings_from_popup"),
    answerRecordingCheck: (noteId, deadline, keep) => invoke("answer_recording_check", { noteId, deadline, keep }),
    answerMeetingConfirm: (requestId, record) => invoke("answer_meeting_confirm", { requestId, record }),
    getMeetingSignalStatus: () => invoke("get_meeting_signal_status"),
    onMeetingSignalStatus: (cb, onReady) => subscribe("meeting-signal-status", cb, onReady),
    openMeetingExtension: () => invoke("open_meeting_extension"),
    getDebugLogStatus: () => invoke("get_debug_log_status"),
    setDebugVerbose: (enabled) => invoke("set_debug_verbose", { enabled }),
    // 書けなくても失敗にしない（画面の操作を、ログのために止めない）
    writeDebugLog: (level, event, fields) => invoke("write_debug_log", { level, event, fields }).then(ignore, ignore),
    async saveDebugBundle(fileName) {
      // 本体（save_debug_bundle）が受け付ける拡張子は .zip だけ
      const path = await save({ defaultPath: fileName, filters: [{ name: "ZIP", extensions: ["zip"] }] });
      if (!path) return null;
      await invoke("save_debug_bundle", { path });
      return path;
    },
    submitDebugLogs: (requestId) => invoke("submit_debug_logs", { requestId }),
    onLogSubmitProgress: (cb) => subscribeAsync("log-submit-progress", cb),

    getAppVersion: () => invoke("get_app_version"),
    getGuide: () => invoke("get_guide"),
    getReleaseNotes: () => invoke("get_release_notes"),
    openExternal: (url) => invoke("open_external", { url }),
    getUpdateStatus: () => invoke("get_update_status"),
    checkForUpdate: () => invoke("check_for_update"),
    installUpdate: () => invoke("install_update"),
    onUpdateStatus: (cb, onReady) => subscribe("update-status", cb, onReady),
    takeUpdateNotice: () => invoke("take_update_notice"),
    onMainShown: (cb, onReady) => subscribe("main-shown", () => cb(), onReady),
    onSettingsChanged: (cb) => subscribeAsync("settings-changed", cb),
  };
}

export function createDefaultBackend(): Backend {
  if (isTauri()) return createTauriBackend();
  const preview = createMemoryBackend({ seed: true, demo: true });
  // デザイン確認用: ブラウザのコンソールから __kiroscribePreview.simulateUpdate("9.9.9", { announce: true }) などで状態を作れる
  (window as { __kiroscribePreview?: unknown }).__kiroscribePreview = preview;
  return preview;
}

export const BackendContext = createContext<Backend | null>(null);

export function useBackend(): Backend {
  const backend = useContext(BackendContext);
  if (!backend) throw new Error("BackendContext が設定されていません");
  return backend;
}

/**
 * 設定は保存できていて、その後の処理（前のホスト用のキーの削除）だけが失敗したときの、エラーの文の先頭。
 * 本体（`src-tauri/src/commands.rs` の `save_settings_inner`）が付ける。
 */
export const SETTINGS_SAVED_ERROR_PREFIX = "設定は保存しましたが";

/** invoke の reject 値（Rust の CommandError は文字列）をメッセージにする */
export function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "不明なエラーが発生しました";
}
