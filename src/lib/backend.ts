import { createContext, useContext } from "react";
import { invoke as tauriInvoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { ask, save } from "@tauri-apps/plugin-dialog";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import type {
  AiKind,
  ApiKeyStatus,
  AudioDevice,
  ChatMessage,
  DebugLogStatus,
  DeltaEvent,
  ExportOptions,
  ExportResult,
  Guide,
  LevelEvent,
  LogSubmission,
  LogSubmitProgress,
  MeetingSignalStatus,
  Note,
  NotePatch,
  NoteSummary,
  OpenNoteRequest,
  PopupPayload,
  Provider,
  RecordingErrorEvent,
  RecordingStatus,
  SearchIndexStatus,
  ReleaseNotes,
  Segment,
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
  getSettings(): Promise<Settings>;
  saveSettings(settings: Settings): Promise<Settings>;
  getApiKeyStatus(): Promise<ApiKeyStatus>;
  /** 空文字を渡すと削除。値は保存後に画面へ返さない */
  setApiKey(provider: Provider, value: string): Promise<ApiKeyStatus>;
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
  onRecordingStatus(cb: (status: RecordingStatus) => void): Unsubscribe;
  onSegment(cb: (segment: Segment) => void): Unsubscribe;
  /** 文字起こしのあるノートで録音が始まり、区切りが付いた */
  onTranscriptBreak(cb: (added: TranscriptBreak) => void): Unsubscribe;
  onLevel(cb: (event: LevelEvent) => void): Unsubscribe;
  onRecordingError(cb: (event: RecordingErrorEvent) => void): Unsubscribe;
  // ---- AI 議事録・チャット ----
  /** メモと文字起こしから議事録を作って保存し、更新後のノートを返す。途中経過は onEnhanceDelta */
  enhanceNote(noteId: string): Promise<Note>;
  cancelAi(noteId: string, kind: AiKind): Promise<void>;
  onEnhanceDelta(cb: (event: DeltaEvent) => void): Unsubscribe;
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
  onNoteCreated(cb: (note: Note) => void): Unsubscribe;
  /** ポップアップから「ノートを開く」「議事録を作成」が押された */
  onOpenNote(cb: (request: OpenNoteRequest) => void): Unsubscribe;
  onOpenSettings(cb: () => void): Unsubscribe;
  /** ポップアップ用 */
  getPopupState(): Promise<PopupPayload | null>;
  onPopupUpdate(cb: (payload: PopupPayload) => void): Unsubscribe;
  closePopup(): Promise<void>;
  openNoteFromPopup(noteId: string, enhance: boolean): Promise<void>;
  openSettingsFromPopup(): Promise<void>;
  /**
   * 会議が終わったかの確認に答える。keep なら録音を続け、そうでなければ止めて保存する。
   * deadline は、答える確認の止める時刻（どの確認への答えかを表す。もう出していない確認への答えは、録音に触れない）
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
  onUpdateStatus(cb: (status: UpdateStatus) => void): Unsubscribe;
  /**
   * 自動で更新したあと、ウィンドウを表示しているときに 1 回だけ、更新後のバージョンを返す。
   * 知らせるものがない・ウィンドウを閉じている間は null
   */
  takeUpdateNotice(): Promise<string | null>;
  /** 閉じていたメインウィンドウが表示された */
  onMainShown(cb: () => void): Unsubscribe;
  /** 設定が、設定画面の外（タスクトレイのメニュー）で変わった。保存後の設定が渡る */
  onSettingsChanged(cb: (settings: Settings) => void): Unsubscribe;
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
  | "commandError"
  | "error"
  | "unknown";

/** 本体のコマンドが返したエラーを固定の分類名に変換する（元の文面はログに出さない）。 */
export function classifyCommandError(err: unknown): UiCommandErrorKind {
  if (typeof err === "string") {
    if (err.includes("API キーが設定されていません")) return "missingApiKey";
    if (err.includes("API キー") && (err.includes("正しくありません") || err.includes("権限"))) return "authError";
    if (err.includes("回数上限") || err.includes("429")) return "rateLimit";
    if (err.includes("タイムアウト") || err.includes("時間切れ")) return "timeout";
    if (err.includes("インターネット") || err.includes("接続") || err.includes("送り先につながりませんでした")) return "network";
    if (err.includes("中止")) return "cancelled";
    if (
      err.includes("録音中") ||
      err.includes("作成中") ||
      err.includes("仕上げています") ||
      err.includes("実行中") ||
      err.includes("提出しています")
    ) {
      return "busy";
    }
    if (err.includes("データベース")) return "database";
    if (err.includes("資格情報") || err.includes("保存先")) return "secretStore";
    if (err.includes("マイク") || err.includes("音声") || err.includes("録音していません")) return "audio";
    if (err.includes("見つかりません")) return "notFound";
    if (
      err.includes("重なります") ||
      err.includes("受け付けられません") ||
      err.includes("拡張子") ||
      err.includes("選べません") ||
      err.includes("使えません") ||
      err.includes("入力してください") ||
      err.includes("だけです")
    ) {
      return "invalidInput";
    }
    if (
      err.includes("保存できませんでした") ||
      err.includes("開けませんでした") ||
      err.includes("読めませんでした") ||
      err.includes("アクセスが拒否")
    ) {
      return "io";
    }
    if (err.includes("受付先") || err.includes("サーバー") || err.includes("API")) return "apiError";
    return "commandError";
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
    saveSettings: (settings) => invoke("save_settings", { settings }),
    getApiKeyStatus: () => invoke("get_api_key_status"),
    setApiKey: (provider, value) => invoke("set_api_key", { provider, value }),
    confirm: (message, title = "Kiroscribe", kind = "warning") => ask(message, { title, kind }),

    getSearchIndexStatus: () => invoke("get_search_index_status"),
    addSearchFolder: () => invoke("add_search_folder"),
    removeSearchFolder: (path) => invoke("remove_search_folder", { path }),
    setSearchFolderNoContent: (path, value) => invoke("set_search_folder_no_content", { path, value }),
    rebuildSearchIndex: () => invoke("rebuild_search_index"),
    onSearchIndexStatus: (cb, onReady) => subscribe("search-index-status", cb, onReady),

    listAudioDevices: () => invoke("list_audio_devices"),
    listSegments: (noteId) => invoke("list_segments", { noteId }),
    listTranscriptBreaks: (noteId) => invoke("list_transcript_breaks", { noteId }),
    getRecordingStatus: () => invoke("get_recording_status"),
    startRecording: (noteId) => invoke("start_recording", { noteId }),
    pauseRecording: () => invoke("pause_recording"),
    resumeRecording: () => invoke("resume_recording"),
    stopRecording: () => invoke("stop_recording"),
    onRecordingStatus: (cb) => subscribe("recording-status", cb),
    onSegment: (cb) => subscribe("transcript-segment", cb),
    onTranscriptBreak: (cb) => subscribe("transcript-break", cb),
    onLevel: (cb) => subscribe("audio-level", cb),
    onRecordingError: (cb) => subscribe("recording-error", cb),
    enhanceNote: (noteId) => invoke("enhance_note", { noteId }),
    cancelAi: (noteId, kind) => invoke("cancel_ai", { noteId, kind }),
    onEnhanceDelta: (cb) => subscribe("enhance-delta", cb),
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
    onNoteCreated: (cb) => subscribe("note-created", cb),
    onOpenNote: (cb) => subscribe("open-note", cb),
    onOpenSettings: (cb) => subscribe("open-settings", () => cb()),
    getPopupState: () => invoke("get_popup_state"),
    onPopupUpdate: (cb) => subscribe("meeting-popup", cb),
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
    onUpdateStatus: (cb) => subscribe("update-status", cb),
    takeUpdateNotice: () => invoke("take_update_notice"),
    onMainShown: (cb) => subscribe("main-shown", () => cb()),
    onSettingsChanged: (cb) => subscribe("settings-changed", cb),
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

/** invoke の reject 値（Rust の CommandError は文字列）をメッセージにする */
export function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error) return err.message;
  return "不明なエラーが発生しました";
}
