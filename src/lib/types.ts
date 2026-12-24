// Rust 側（kiroscribe-core）の serde 定義と対応する型。フィールド名は camelCase。

export interface Note {
  id: string;
  title: string;
  /** 会議中に自分で書いたメモ */
  userNotes: string;
  /** AI が仕上げた議事録（Markdown）。未生成なら null */
  enhancedNotes: string | null;
  enhancedAt: number | null;
  createdAt: number;
  updatedAt: number;
}

export interface NoteSummary {
  id: string;
  title: string;
  preview: string;
  hasEnhanced: boolean;
  createdAt: number;
  updatedAt: number;
}

export interface NotePatch {
  title?: string;
  userNotes?: string;
  enhancedNotes?: string;
}

/** OpenAI の文字起こしモデル。選択肢はこれだけ。 */
export const TRANSCRIPTION_MODEL = "gpt-transcribe" as const;
/** OpenRouter の文字起こしモデルの最初の値。 */
export const DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL = "openai/gpt-transcribe" as const;

export type TranscriptionProvider = "openai" | "openrouter" | "custom";

export interface Settings {
  language: string;
  /** 文字起こしの接続先（OpenAI・OpenRouter・その他） */
  transcriptionProvider: TranscriptionProvider;
  /** 「その他（OpenAI 互換）」の接続先ベース URL（https://...） */
  transcriptionBaseUrl: string;
  /** 文字起こしのモデル。OpenAI のときは gpt-transcribe、OpenRouter の初期値は openai/gpt-transcribe */
  transcriptionModel: string;
  claudeModel: string;
  inputDeviceId: string | null;
  captureSystemAudio: boolean;
  myName: string;
  /** 会議を検出したら自動で録音する */
  autoRecordMeetings: boolean;
  /** Windows の起動時に起動してタスクトレイに常駐する */
  launchAtLogin: boolean;
  /** 見つけた新しいバージョンを自動でインストールする（既定はオフで、知らせるだけ） */
  autoUpdate: boolean;
  /** 会議の相棒（録音中に、聞かれたことに答える資料を探す） */
  companion: boolean;
  /** 会議の相棒の判定と選択に使う Claude のモデル */
  companionModel: string;
  /** 会議の相棒が、Kiroscribe の過去のノートからも探す */
  companionNotes: boolean;
  /** 会議の相棒が、Chrome と Edge の履歴とブックマークからも探す */
  companionBrowser: boolean;
  /** 履歴とブックマークを探すプロファイル */
  browserProfiles: BrowserProfileRef[];
}

/** 対象のブラウザ */
export type BrowserKind = "chrome" | "edge";

/** 選んだプロファイル（ユーザーデータのフォルダの中の、フォルダの名前で指す） */
export interface BrowserProfileRef {
  browser: BrowserKind;
  dir: string;
}

/**
 * 設定と、自動録音の保存値の通し番号の組。設定の読み取り・保存の応答と、設定が画面の外で変わったときの通知は、この形で届く。
 * 番号は、自動録音の保存値が変わるたびと、トレイで保存するたびに 1 つ進む。起動の間だけ有効で、起動のたびに 0 から始まる。
 * 画面は、持っている番号より新しい値だけを自動録音の表示に使う。
 */
export type RevisedSettings = Settings & { autoRecordRevision: number };

export type Provider = "openai" | "openrouter" | "custom" | "anthropic";

/** 接続先の一覧の 1 件（本体の `ModelChoice`） */
export interface ModelChoice {
  id: string;
  displayName: string | null;
  /** 提供の終了予定日（YYYY-MM-DD） */
  retiresOn: string | null;
  deprecated: boolean;
  /** 選択に出すか（出さないモデルは、選んでいるときの知らせにだけ使う） */
  selectable: boolean;
  /** 会議の相棒の選択に出すか */
  companion: boolean;
}

export interface ModelListView {
  /** 保存してある一覧。1 度も取れていないときと、キーが未登録のときは null */
  models: ModelChoice[] | null;
  /** 直前の取得に失敗した理由 */
  error: string | null;
}

export interface ApiKeyStatus {
  openai: boolean;
  openrouter: boolean;
  custom: boolean;
  anthropic: boolean;
  /** 保存先の説明（例: Windows 資格情報マネージャー） */
  storage: string;
}

export const DEFAULT_SETTINGS: Settings = {
  language: "ja",
  transcriptionProvider: "openai",
  transcriptionBaseUrl: "",
  transcriptionModel: TRANSCRIPTION_MODEL,
  claudeModel: "claude-opus-5-6",
  inputDeviceId: null,
  captureSystemAudio: true,
  myName: "",
  autoRecordMeetings: true,
  launchAtLogin: true,
  autoUpdate: false,
  companion: true,
  companionModel: "claude-haiku-5-5",
  companionNotes: true,
  companionBrowser: false,
  browserProfiles: [],
};

// ---- 会議の相棒の資料の索引 ----

/** ブラウザの履歴やブックマークを読めなかった理由 */
export type BrowserReadReason = "missing" | "unopenable" | "writing" | "copyFailed" | "unsupported";

/** 読めなかったプロファイルの履歴かブックマーク 1 件 */
export interface BrowserFailure {
  browser: BrowserKind;
  /** プロファイルのフォルダの名前 */
  dir: string;
  kind: "history" | "bookmark";
  reason: BrowserReadReason;
}

export interface BrowserProfile extends BrowserProfileRef {
  /** 画面に出す名前 */
  name: string;
}

/** ブラウザごとのプロファイルの一覧。読めなければ理由を持つ */
export interface BrowserListing {
  browser: BrowserKind;
  profiles: BrowserProfile[];
  failure: BrowserReadReason | null;
}

/**
 * off = 相棒がオフで索引を作っていない（中身を消し終えている）、erasing = オフにして中身を消している
 * （消せないときは消し終えるまで消し直す）、building = 作っている・更新している、ready = できている
 */
export type IndexState = "off" | "erasing" | "building" | "ready";

/** 探すフォルダの一覧の 1 行 */
export interface SearchFolderStatus {
  path: string;
  /** 「中身を送らない」 */
  noContent: boolean;
  /** 索引に入っているファイルの件数 */
  files: number;
  /** フォルダが見つからない（ドライブが外れているなど） */
  missing: boolean;
  /** ファイルが多く、一部だけを索引に入れている */
  truncated: boolean;
  /** 足したときのフォルダの実体を記録していないため、選び直すまで索引に入れない */
  unconfirmed: boolean;
}

export interface SearchIndexStatus {
  state: IndexState;
  /** 作っている途中なら、調べ終えたファイルの数と、見つけたファイルの数 */
  done: number;
  total: number;
  /** 索引に入っているファイルの件数 */
  files: number;
  /** 最後に索引を更新し終えた時刻 */
  updatedAt: number | null;
  folders: SearchFolderStatus[];
  /** 履歴かブックマークを読めなかったプロファイルと、その理由 */
  browser: BrowserFailure[];
  /** 状態が変わるたびに増える番号（これが小さい状態は古いので、新しい状態を上書きしない） */
  revision: number;
}

// ---- 録音・文字起こし ----

/** me = 自分（マイク）、them = 相手（PC から流れる音声） */
export type Speaker = "me" | "them";

export interface Segment {
  id: number;
  noteId: string;
  speaker: Speaker;
  startedAt: number;
  endedAt: number;
  text: string;
}

export interface CompanionResult {
  segmentId: number;
  source: "folder" | "note" | "browser";
  title: string;
  location: string;
  part: string | null;
  excerpt: string | null;
  passage: string | null;
  clues: string[];
  utterance: string;
}

export type CompanionBadge = { segmentId: number } & (
  | { state: "searching" | "notFound"; target: string }
  | { state: "found"; result: CompanionResult }
);

export interface CompanionLive {
  noteId: string;
  revision: number;
  status: "listening" | "apiKey" | "limit" | null;
  foundCount: number;
  badges: CompanionBadge[];
}

export interface CompanionView {
  results: CompanionResult[];
  live: CompanionLive | null;
}

export interface CompanionNotice {
  message: string;
  openSettings: boolean;
}

export type CompanionWindowDisplayMode = "pill" | "expanded";

export interface CompanionNotFoundItem {
  segmentId: number;
  target: string;
  remainingMs: number;
}

export interface CompanionWindowPayload {
  noteId: string;
  revision: number;
  mode: CompanionWindowDisplayMode;
  hasUnreadNew: boolean;
  limitReached: boolean;
  freshSegmentId: number | null;
  searching: string | null;
  notFound: CompanionNotFoundItem[];
  found: CompanionResult[];
}

export interface OpenCompanionDetailRequest {
  noteId: string;
  segmentId: number;
}

/** 文字起こしの区切り。文字起こしのあるノートで録音を始め直した位置 */
export interface TranscriptBreak {
  id: number;
  noteId: string;
  /** 何回目の録音か（最初の区切りが 2） */
  round: number;
  /** 録音を始めた時刻。これ以降に始まった発話が、この回に入る */
  startedAt: number;
}

export interface AudioDevice {
  id: string;
  name: string;
  isDefault: boolean;
}

export type RecordingState = "idle" | "recording" | "paused" | "finishing";

export interface RecordingStatus {
  noteId: string | null;
  state: RecordingState;
  /** runningSince より前の録音時間（一時停止を除く） */
  elapsedMs: number;
  /** 録音中ならその区間の開始時刻 */
  runningSince: number | null;
  sources: Speaker[];
}

export interface LevelEvent {
  speaker: Speaker;
  level: number;
}

export interface RecordingErrorEvent {
  noteId: string;
  message: string;
}

export const IDLE_STATUS: RecordingStatus = {
  noteId: null,
  state: "idle",
  elapsedMs: 0,
  runningSince: null,
  sources: [],
};

export const SPEAKER_LABEL: Record<Speaker, string> = { me: "自分", them: "相手" };

// ---- AI 議事録・チャット ----

export type ChatRole = "user" | "assistant";

export interface ChatMessage {
  id: number;
  noteId: string;
  role: ChatRole;
  content: string;
  createdAt: number;
}

/** 生成中の文字（議事録・チャットとも） */
export interface DeltaEvent {
  noteId: string;
  delta: string;
}

export type AiKind = "enhance" | "chat";

// ---- 書き出し ----

export interface ExportOptions {
  minutes: boolean;
  notes: boolean;
  transcript: boolean;
}

export interface ExportResult {
  markdown: string;
  /** 保存ダイアログの既定のファイル名 */
  fileName: string;
}

// ---- 会議の自動検出 ----

export type PopupPayload =
  | { kind: "recording"; app: string; noteId: string; title: string; captureOnly?: boolean }
  | { kind: "finishing"; app: string; noteId: string; title: string }
  | { kind: "stopped"; app: string; noteId: string; title: string }
  | { kind: "error"; app: string; message: string }
  /** 録音セッションだけを根拠に会議を検出したとき、録音を始めるかを聞いている */
  | { kind: "confirmStart"; app: string; requestId: number }
  /** 会議終了の確認。deadline は回答の照合にだけ使う。 */
  | { kind: "confirmEnd"; app: string; noteId: string; title: string; deadline: number }
  /** 会議が終わったかの確認に答えがなかったので、録音を止めた */
  | { kind: "stoppedUnanswered"; app: string; noteId: string; title: string };

export interface OpenNoteRequest {
  noteId: string;
  /** 開いたあと議事録の作成を始める */
  enhance: boolean;
}

/** ブラウザの拡張機能の接続。connected = 接続済み、missing = 未接続、outdated = 同梱より古い */
export type BrowserExtensionState = "connected" | "missing" | "outdated";

/** Slack の検出方法とマイクで判定する理由。 */
export type SlackSignalMode = "log" | "logMissing" | "startUnavailable" | "logShapeChanged";

/** マイクの使用の欄に出す、デスクトップの会議アプリ */
export type MeetingSignalApp = "slackHuddle" | "zoom" | "teams" | "discord";

/** ブラウザ 1 つ分の、拡張機能の状態 */
export interface BrowserExtensionStatus {
  id: string;
  label: string;
  state: BrowserExtensionState;
  /** hello の版。接続済みのときだけ入る */
  version: string | null;
}

/** 設定の「会議の自動検出」に出す、信号の源ごとの状態 */
export interface MeetingSignalStatus {
  /** 画面が、これより小さい番号の知らせを捨てる */
  revision: number;
  browsers: BrowserExtensionStatus[];
  slack: SlackSignalMode;
  zoomWindow: boolean;
  microphone: MeetingSignalApp[];
}

// ---- ヘルプ（使い方・リリースノート） ----

/** 表示している内容の出どころ。network = いま取得、cache = 前回取得して保存した内容、bundled = アプリ同梱 */
export type ContentSource = "network" | "cache" | "bundled";

export interface Guide {
  markdown: string;
  source: ContentSource;
  /** 取得した時刻（同梱版なら null） */
  fetchedAt: number | null;
}

export interface ReleaseNote {
  /** タグ名（例: v0.2.0） */
  tagName: string;
  /** タグ名から先頭の v を除いたもの。アプリのバージョンと比べる */
  version: string;
  name: string;
  /** 公開日時。ISO 8601、または日付だけ（2026-11-21） */
  publishedAt: string | null;
  /** 本文（Markdown） */
  body: string;
  /** GitHub のリリースページ */
  htmlUrl: string | null;
}

export interface ReleaseNotes {
  releases: ReleaseNote[];
  /** unavailable は取得できず、保存済みの内容もない状態 */
  source: "network" | "cache" | "unavailable";
  fetchedAt: number | null;
}

export type HelpTab = "guide" | "releases";

// ---- アプリ内更新 ----

export interface AvailableUpdate {
  version: string;
  /** リリースノートの本文（Markdown） */
  notes: string | null;
  publishedAt: number | null;
}

/** downloading = ダウンロード中、installing = インストーラを起動している（このあとアプリが終了する） */
export type UpdatePhase = "idle" | "downloading" | "installing";

export interface UpdateStatus {
  /** アプリの起動ごとに 0 から始まり、状態が変わるたびに増える番号 */
  revision: number;
  /** 見つかった新しい版（なければ null） */
  available: AvailableUpdate | null;
  /** 最後に確認できた時刻 */
  checkedAt: number | null;
  phase: UpdatePhase;
  downloadedBytes: number;
  /** ダウンロードする大きさ（分からなければ null） */
  totalBytes: number | null;
  /** ダウンロードが済んでいて、ウィンドウを閉じると自動でインストールする（自動更新がオンのときだけ true になる） */
  ready: boolean;
}

export const NO_UPDATE: UpdateStatus = {
  revision: 0,
  available: null,
  checkedAt: null,
  phase: "idle",
  downloadedBytes: 0,
  totalBytes: null,
  ready: false,
};

/** デバッグ用のログの状態 */
export interface DebugLogStatus {
  /** 「詳しい記録」の期限（UNIX ミリ秒）。オフなら null */
  verboseUntil: number | null;
}

/** デバッグ用のログを入口が受け付けたときの応答 */
export interface LogSubmission {
  /** 提出の番号（例: KS-20261127-7F3A） */
  id: string;
  /** 入口が受け取った時刻（ISO 8601） */
  receivedAt: string;
}

/** デバッグ用のログの提出の進み具合（バイト） */
export interface LogSubmitProgress {
  requestId: string;
  sent: number;
  total: number;
}
