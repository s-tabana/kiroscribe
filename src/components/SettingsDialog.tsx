import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { SETTINGS_SAVED_ERROR_PREFIX, errorMessage, useBackend, type Backend } from "../lib/backend";
import { useModelLists, type ModelListSource } from "../hooks/useModelLists";
import { useUpdateActions, type Updater } from "../hooks/useUpdater";
import { shortDateTimeLabel } from "../lib/dates";
import {
  claudeOptions,
  modelListError,
  modelNotice,
  openAiTranscriptionOptions,
  pickerOptions,
  type ModelOption,
} from "../lib/models";
import {
  DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL,
  TRANSCRIPTION_MODEL,
  type ApiKeyStatus,
  type AudioDevice,
  type HelpTab,
  type ModelListView,
  type Provider,
  type RevisedSettings,
  type Settings,
  type TranscriptionProvider,
} from "../lib/types";
import {
  OPENROUTER_BASE_URL,
  TRANSCRIPTION_PROVIDERS,
  TRANSCRIPTION_PROVIDER_LABEL,
  customBaseUrlOrigin,
  normalizeCustomBaseUrl,
} from "../lib/transcription";
import { CompanionSection } from "./CompanionSection";
import { MeetingDetectionSection } from "./MeetingDetectionSection";
import { HelpDialog } from "./HelpDialog";
import { Markdown } from "./Markdown";
import { UpdateProgress } from "./UpdateBanner";
import { CloseIcon, ExternalLinkIcon, KeyIcon, LogoMark } from "./icons";

interface SettingsDialogProps {
  updater: Updater;
  onClose(): void;
}

/** API キーを発行するページ（「その他」では表示しない） */
const API_KEY_PAGES: Partial<Record<Provider, string>> = {
  openai: "https://platform.openai.com/api-keys",
  openrouter: "https://openrouter.ai/keys",
  anthropic: "https://platform.claude.com/settings/keys",
};
const LANGUAGES = [
  { value: "ja", label: "日本語" },
  { value: "en", label: "English" },
  { value: "auto", label: "自動判定" },
];

// 保存失敗の理由は、いずれかの画面で表示するまで保持する。
type SaveError = { kind: "error"; text: string };
const unseenErrors = new WeakMap<Backend, SaveError>();
const pendingWrites = new WeakMap<Backend, Promise<unknown>>();
/** 保存が終わっていない設定の保存で送った、自動録音の値（画面を開き直した後の読み直しが使う） */
const pendingSentAuto = new WeakMap<Backend, boolean>();

async function trackWrite<T>(backend: Backend, write: Promise<T>, sentAuto?: boolean): Promise<T> {
  pendingWrites.set(backend, write);
  if (sentAuto !== undefined) pendingSentAuto.set(backend, sentAuto);
  else pendingSentAuto.delete(backend);
  try {
    return await write;
  } catch (err) {
    unseenErrors.set(backend, { kind: "error", text: errorMessage(err) });
    throw err;
  } finally {
    if (pendingWrites.get(backend) === write) {
      pendingWrites.delete(backend);
      pendingSentAuto.delete(backend);
    }
  }
}

/** 自動録音の保存値と、その通し番号の組（画面が持っている最新のもの） */
interface AutoRecord {
  value: boolean;
  revision: number;
}

/** 画面で変えて保存していない、自動録音の値 */
interface AutoEdit {
  value: boolean;
  /** 画面で変えた時点で知っていた通し番号。これより新しいトレイの切り替えがあれば、変えた値は使わない。 */
  known: number;
  /** 最後に保存を送った後に変えたか */
  afterSend: boolean;
}

/** 自分の保存の結果を含む値の受け取り方 */
interface OwnSave {
  /** 保存で送った自動録音の値 */
  sent: boolean;
  /** 保存の応答なら true。保存はできて後の処理が失敗した後の、読み直しなら false。 */
  response: boolean;
}

/** 通し番号は、画面の設定には持たない。保存に渡す設定へ入らないようにする。 */
function withoutRevision({ autoRecordRevision, ...settings }: RevisedSettings): Settings {
  return settings;
}

/**
 * 保存・読み取りの前から画面で変えた項目を残して、保存値と合わせる。
 * 自動録音の表示は通し番号で決めるので、呼び出し側が `shownAutoRecord` の値で置き換える。
 */
function mergeSavedSettings(sent: Settings, stored: Settings, shown: Settings): Settings {
  const result = { ...stored };
  const keepEdit = <K extends keyof Settings>(key: K) => {
    if (shown[key] !== sent[key]) result[key] = shown[key];
  };
  (Object.keys(sent) as (keyof Settings)[]).forEach(keepEdit);
  if (shown.transcriptionProvider !== sent.transcriptionProvider) result.transcriptionModel = shown.transcriptionModel;
  return result;
}

export function SettingsDialog({ onClose, updater }: SettingsDialogProps) {
  const backend = useBackend();
  const [settings, setSettings] = useState<Settings | null>(null);
  const [keys, setKeys] = useState<ApiKeyStatus | null>(null);
  const [message, setMessage] = useState<{ kind: "ok" | "error"; text: string } | null>(null);
  const [previousWrite] = useState(() => pendingWrites.get(backend));
  const [previousSentAuto] = useState(() => pendingSentAuto.get(backend));
  const [saving, setSaving] = useState<"settings" | "apiKey" | null>(previousWrite ? "settings" : null);
  const mounted = useRef(false);

  useEffect(() => {
    if (message && unseenErrors.get(backend) === message) unseenErrors.delete(backend);
  }, [backend, message]);
  const [devices, setDevices] = useState<AudioDevice[]>([]);
  const [deviceError, setDeviceError] = useState<string | null>(null);
  const [helpTab, setHelpTab] = useState<HelpTab | null>(null);
  const panelRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    backend
      .listAudioDevices()
      .then(setDevices)
      .catch((err) => setDeviceError(errorMessage(err)));
  }, [backend]);

  /** 最後に読んだ保存値。保存前から画面で変えた項目を見分ける基準にする。 */
  const saved = useRef<Settings | null>(null);
  const [savedSettings, setSavedSettings] = useState<Settings | null>(null);
  const screenCustomUrl = normalizeCustomBaseUrl(settings?.transcriptionBaseUrl ?? "");
  const savedCustomUrl = normalizeCustomBaseUrl(savedSettings?.transcriptionBaseUrl ?? "");
  const listSources: ModelListSource[] = [{ provider: "anthropic", source: keys?.anthropic ? "" : null }];
  if (settings) {
    const provider = settings.transcriptionProvider;
    // 「その他」は保存してある URL から取るので、画面の URL が同じときだけ使う
    const customSource = savedCustomUrl === screenCustomUrl ? savedCustomUrl : null;
    listSources.push({
      provider,
      source: !keys?.[provider] ? null : provider === "custom" ? customSource : "",
    });
  }
  const {
    view: modelList,
    loading: modelListLoading,
    invalidate: invalidateModelList,
  } = useModelLists(listSources, saving !== null);

  const rememberSavedSettings = useCallback(
    (stored: Settings) => {
      const before = saved.current?.transcriptionBaseUrl;
      // 本体は URL の変更で「その他」の一覧を破棄するので、画面も持っている一覧を捨てる
      if (before !== undefined && before !== stored.transcriptionBaseUrl) invalidateModelList("custom");
      saved.current = stored;
      setSavedSettings(stored);
    },
    [invalidateModelList],
  );
  /**
   * 持っている自動録音の保存値と通し番号。読み取り・保存の応答・通知のどれから届いた値も、
   * `adoptAutoRecord` で受け取る。届く順番は推測しない。
   */
  const autoRecord = useRef<AutoRecord | null>(null);
  const autoEdit = useRef<AutoEdit | null>(null);
  /**
   * いちばん新しい番号の保存値を持ち、画面で変えた値を使い続けるかを決める。
   * 画面で変えた値は、その後に新しいトレイの切り替えがあるか、保存した後に変えていなければ使わない。
   * `own` が無い値（通知と、自分の保存を含まない読み取り）の新しい番号は、トレイの切り替えである。
   */
  const adoptAutoRecord = useCallback((incoming: RevisedSettings, own?: OwnSave) => {
    const { autoRecordMeetings: value, autoRecordRevision: revision } = incoming;
    if (!autoRecord.current || revision > autoRecord.current.revision) autoRecord.current = { value, revision };
    const edit = autoEdit.current;
    if (!edit) return;
    const newer = revision > edit.known;
    // 自分の保存の結果が送った値と違うときは、その新しい番号はトレイの切り替えである。
    if (own ? !edit.afterSend || (newer && value !== own.sent) : newer) autoEdit.current = null;
    // 保存の応答に含まれる切り替えは、保存の書き込みより前のものである。後から届く通知で、変えた値を消さない。
    else if (own?.response) edit.known = Math.max(edit.known, revision);
  }, []);
  /** 画面に出す自動録音の値。画面で変えた値がなければ、持っている保存値。 */
  const shownAutoRecord = useCallback(
    () => autoEdit.current?.value ?? autoRecord.current?.value,
    [],
  );
  /** 持っている値を、画面の表示と、保存値の控えに反映する。最初の読み取りが終わるまでは何もしない。 */
  const showAutoRecord = useCallback(() => {
    const before = saved.current;
    const held = autoRecord.current;
    const shownValue = shownAutoRecord();
    if (!before || !held || shownValue === undefined) return;
    rememberSavedSettings({ ...before, autoRecordMeetings: held.value });
    setSettings((shown) => shown && { ...shown, autoRecordMeetings: shownValue });
  }, [rememberSavedSettings, shownAutoRecord]);
  /** 接続先を切り替えても、編集中のモデル名を接続先ごとに保つ */
  const modelDrafts = useRef<Partial<Record<TranscriptionProvider, { value: string; edited: boolean }>>>({});

  useEffect(() => {
    mounted.current = true;
    let active = true;
    let unsubscribe: (() => void) | undefined;

    const load = async () => {
      // 購読の登録前に切り替えた値も読み込めるように、登録の完了を待つ。
      unsubscribe = await backend.onSettingsChanged((notice) => {
        // 古い表示のまま保存してトレイの変更を元に戻さないよう、変更項目だけ反映する。
        // トレイから変更できる設定を増やすときは、ここにも追加する。
        if (!active) return;
        adoptAutoRecord(notice);
        showAutoRecord();
      });
      if (!active) return unsubscribe();

      let refreshing = false;
      const read = async (refresh: boolean, own?: OwnSave) => {
        const [response, status] = await Promise.all([backend.getSettings(), backend.getApiKeyStatus()]);
        if (!active || (!refresh && refreshing)) return;
        adoptAutoRecord(response, own);
        const auto = autoRecord.current?.value ?? response.autoRecordMeetings;
        const shownValue = shownAutoRecord() ?? auto;
        const next = { ...withoutRevision(response), autoRecordMeetings: auto };
        const before = saved.current;
        rememberSavedSettings(next);
        const provider = next.transcriptionProvider;
        const draft = modelDrafts.current[provider];
        const model = draft?.edited ? draft : { value: next.transcriptionModel, edited: false };
        modelDrafts.current[provider] = model;
        setSettings((shown) => {
          if (!shown || !before) return { ...next, autoRecordMeetings: shownValue };
          const merged = mergeSavedSettings(before, next, shown);
          merged.autoRecordMeetings = shownValue;
          if (merged.transcriptionProvider === provider) merged.transcriptionModel = model.value;
          return merged;
        });
        setKeys((current) => refresh ? status : current ?? status);
      };

      const initial = read(false);
      if (!previousWrite) return initial;
      // 初回の応答が遅れて届いても、保存後に読み直した値を戻さない。
      void initial.catch(() => undefined);
      // 前の画面の設定の保存は、成功したときは応答を、保存はできて後の処理が失敗したときは
      // 読み直しを、自分の保存の結果として扱う。保存できなかったときは、どちらも扱わない。
      let own: OwnSave | undefined;
      try {
        const result = await previousWrite;
        if (active && previousSentAuto !== undefined) {
          adoptAutoRecord(result as RevisedSettings, { sent: previousSentAuto, response: true });
          showAutoRecord();
        }
      } catch (err) {
        if (previousSentAuto !== undefined && errorMessage(err).startsWith(SETTINGS_SAVED_ERROR_PREFIX)) {
          own = { sent: previousSentAuto, response: false };
        }
      }
      if (!active) return;
      refreshing = true;
      try {
        await read(true, own);
      } finally {
        if (active) setSaving(null);
      }
    };

    const dispose = () => {
      active = false;
      mounted.current = false;
      unsubscribe?.();
      unsubscribe = undefined;
    };
    const showFailure = () => {
      const error = unseenErrors.get(backend);
      if (active && error) setMessage(error);
    };
    if (previousWrite) void previousWrite.catch(showFailure);
    else showFailure();
    void load().catch((err) => {
      if (!active) return;
      if (!saved.current) {
        unsubscribe?.();
        unsubscribe = undefined;
      }
      setSaving(null);
      setMessage((current) => current ?? { kind: "error", text: errorMessage(err) });
    });
    return dispose;
  }, [backend, previousWrite, previousSentAuto, rememberSavedSettings, adoptAutoRecord, shownAutoRecord, showAutoRecord]);

  useEffect(() => {
    panelRef.current?.focus();
  }, []);

  useEffect(() => {
    // 上にヘルプを開いている間の Esc は、ヘルプだけを閉じる
    if (helpTab) return;
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && !e.isComposing && e.keyCode !== 229 && onClose();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose, helpTab]);

  const update = <K extends keyof Settings>(key: K, value: Settings[K]) =>
    setSettings((prev) => (prev ? { ...prev, [key]: value } : prev));

  const changeTranscriptionProvider = (next: TranscriptionProvider) => {
    setSettings((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        transcriptionProvider: next,
        transcriptionModel: modelDrafts.current[next]?.value ?? (
          next === "openai" ? TRANSCRIPTION_MODEL : next === "openrouter" ? DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL : ""
        ),
      };
    });
  };

  const updateTranscriptionModel = (value: string) => {
    if (!settings) return;
    modelDrafts.current[settings.transcriptionProvider] = { value, edited: true };
    update("transcriptionModel", value);
  };

  /**
   * 保存に失敗したあとに、保存値とキーの状態を読み直す。画面で変えた項目は残す。
   * `own` は、設定は保存できていて、後の処理だけが失敗したとき。
   */
  const reloadSavedState = async (own?: OwnSave) => {
    const [response, status] = await Promise.all([backend.getSettings(), backend.getApiKeyStatus()]);
    adoptAutoRecord(response, own);
    const auto = autoRecord.current?.value ?? response.autoRecordMeetings;
    rememberSavedSettings({ ...withoutRevision(response), autoRecordMeetings: auto });
    showAutoRecord();
    setKeys(status);
  };

  const refreshApiKeyStatus = () => backend.getApiKeyStatus().then(setKeys).catch(() => undefined);

  const save = async () => {
    if (!settings || saving) return;
    setSaving("settings");
    const sent = settings.autoRecordMeetings;
    const edit = autoEdit.current;
    if (edit) {
      edit.afterSend = false;
      // 持っている番号の保存値は判断に使い終えている。失敗の後の読み直しで、新しい切り替えとみなさない。
      edit.known = Math.max(edit.known, autoRecord.current?.revision ?? edit.known);
    }
    try {
      // 画面で変えていない自動録音は、保存値を変えないよう本体に伝える。
      const changed = sent !== savedSettings?.autoRecordMeetings;
      const { deletedCustomKey, ...response } = await trackWrite(
        backend,
        backend.saveSettings(settings, changed),
        sent,
      );
      if (!mounted.current) return;
      adoptAutoRecord(response, { sent, response: true });
      const auto = autoRecord.current?.value ?? response.autoRecordMeetings;
      const shownValue = shownAutoRecord() ?? auto;
      const stored = { ...withoutRevision(response), autoRecordMeetings: auto };
      rememberSavedSettings(stored);
      const provider = settings.transcriptionProvider;
      if ((modelDrafts.current[provider]?.value ?? settings.transcriptionModel) === settings.transcriptionModel) {
        modelDrafts.current[provider] = { value: stored.transcriptionModel, edited: false };
      }
      setSettings((shown) => {
        if (!shown) return shown;
        const merged = mergeSavedSettings(settings, stored, shown);
        merged.autoRecordMeetings = shownValue;
        return merged;
      });
      if (deletedCustomKey) setKeys((status) => (status ? { ...status, custom: false } : status));
      await refreshApiKeyStatus();
      const text =
        deletedCustomKey
          ? "設定を保存しました。接続先のホストが変わったため、OpenAI 互換 API のキーを削除しました"
          : "設定を保存しました";
      setMessage({ kind: "ok", text });
    } catch (err) {
      if (!mounted.current) return;
      setMessage(unseenErrors.get(backend) ?? { kind: "error", text: errorMessage(err) });
      const own = errorMessage(err).startsWith(SETTINGS_SAVED_ERROR_PREFIX) ? { sent, response: false } : undefined;
      await reloadSavedState(own).catch(() => undefined);
    } finally {
      setSaving(null);
    }
  };

  const saveApiKey = async (provider: Provider, value: string, message: string) => {
    if (saving) return false;
    setSaving("apiKey");
    try {
      setKeys(await trackWrite(backend, backend.setApiKey(provider, value)));
      invalidateModelList(provider);
      setMessage({ kind: "ok", text: message });
      return true;
    } catch (err) {
      if (!mounted.current) return false;
      setMessage(unseenErrors.get(backend) ?? { kind: "error", text: errorMessage(err) });
      await refreshApiKeyStatus();
      return false;
    } finally {
      setSaving(null);
    }
  };

  const transcriptionProvider: TranscriptionProvider = settings?.transcriptionProvider ?? "openai";
  const transcriptionLabel = TRANSCRIPTION_PROVIDER_LABEL[transcriptionProvider];
  const transcriptionKeyConfigured =
    transcriptionProvider === "openai"
      ? (keys?.openai ?? false)
      : transcriptionProvider === "openrouter"
        ? (keys?.openrouter ?? false)
        : (keys?.custom ?? false);
  const savedCustomOrigin = customBaseUrlOrigin(savedSettings?.transcriptionBaseUrl ?? "");
  const draftCustomOrigin = customBaseUrlOrigin(settings?.transcriptionBaseUrl ?? "");
  const customKeySaveDisabledReason =
    transcriptionProvider !== "custom"
      ? undefined
      : !savedCustomOrigin
        ? "下の「録音・文字起こし」で接続先 URL とモデルを「設定を保存」してから、キーを保存してください。"
        : draftCustomOrigin !== savedCustomOrigin
          ? keys?.custom
            ? "接続先のホストが変わるため、「設定を保存」を押すと前のホスト用のキーは削除されます。保存後に新しいキーを入力してください。"
            : "変更した接続先 URL を「設定を保存」してから、キーを保存してください。"
          : undefined;

  const claudeList = modelList("anthropic");
  const transcriptionList = settings ? modelList(settings.transcriptionProvider) : undefined;
  const transcriptionNotice = settings
    ? modelNotice(transcriptionList, settings.transcriptionModel, "transcription")
    : null;
  const transcriptionListError = modelListError(
    "文字起こし",
    transcriptionList,
    transcriptionProvider === "openai" ? "アプリに入っている一覧を表示しています。" : "モデル名を入力して保存できます。",
  );
  const claudeListError = modelListError("Anthropic ", claudeList, "アプリに入っている一覧を表示しています。");

  return (
    <>
      <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
        <div
          className="modal"
          role="dialog"
          aria-modal="true"
          aria-labelledby="settings-title"
          ref={panelRef}
          tabIndex={-1}
        >
          <header className="modal-header">
            <h2 id="settings-title">設定</h2>
            <button type="button" className="icon-button" onClick={onClose} aria-label="閉じる">
              <CloseIcon />
            </button>
          </header>

          <div className="modal-body">
            <section className="settings-section">
              <h3>API キー</h3>
              <p className="hint">
                キーはこの PC の
                <strong>{keys?.storage ?? "資格情報ストア"}</strong>
                に保存され、画面には表示されません。
              </p>
              <ApiKeyField
                key={transcriptionProvider}
                provider={transcriptionProvider}
                label={transcriptionLabel}
                purpose={
                  transcriptionProvider === "openrouter"
                    ? `会議音声の文字起こしに使います（送り先: ${OPENROUTER_BASE_URL}）`
                    : "会議音声の文字起こしに使います"
                }
                issueUrl={API_KEY_PAGES[transcriptionProvider]}
                configured={transcriptionKeyConfigured}
                saveDisabledReason={customKeySaveDisabledReason}
                busy={saving !== null}
                onSave={saveApiKey}
                onError={(text) => setMessage({ kind: "error", text })}
              />
              <ApiKeyField
                provider="anthropic"
                label="Anthropic（Claude）"
                purpose="議事録の作成、AI チャット、会議の相棒に使います"
                issueUrl={API_KEY_PAGES.anthropic}
                configured={keys?.anthropic ?? false}
                busy={saving !== null}
                onSave={saveApiKey}
                onError={(text) => setMessage({ kind: "error", text })}
              />
            </section>

            {settings && (
              <>
                <section className="settings-section">
                  <h3>録音・文字起こし</h3>
                  <div className="field-full">
                    <label className="field">
                      <span>接続先</span>
                      <select
                        value={settings.transcriptionProvider}
                        aria-describedby={
                          settings.transcriptionProvider === "openrouter" ? "openrouter-url-hint" : undefined
                        }
                        onChange={(e) => changeTranscriptionProvider(e.target.value as TranscriptionProvider)}
                      >
                        {TRANSCRIPTION_PROVIDERS.map((p) => (
                          <option key={p.value} value={p.value}>
                            {p.label}
                          </option>
                        ))}
                      </select>
                    </label>
                    {settings.transcriptionProvider === "openrouter" && (
                      <p id="openrouter-url-hint" className="hint">
                        送り先は {OPENROUTER_BASE_URL} に固定されます。
                      </p>
                    )}
                  </div>
                  {settings.transcriptionProvider === "custom" && (
                    <div className="field-full">
                      <label className="field">
                        <span>接続先 URL</span>
                        <input
                          type="text"
                          value={settings.transcriptionBaseUrl}
                          autoComplete="off"
                          spellCheck={false}
                          placeholder="https://example.com/v1"
                          aria-describedby="custom-url-hint"
                          onChange={(e) => update("transcriptionBaseUrl", e.target.value)}
                        />
                      </label>
                      <p id="custom-url-hint" className="hint">
                        https:// で始まるベース URL を入力します（末尾の / や /audio/transcriptions は自動で除きます）。
                      </p>
                    </div>
                  )}
                  <div className="field-row field-full">
                    <label className="field">
                      <span>言語</span>
                      <select
                        value={settings.language}
                        onChange={(e) => update("language", e.target.value)}
                      >
                        {LANGUAGES.map((l) => (
                          <option key={l.value} value={l.value}>
                            {l.label}
                          </option>
                        ))}
                      </select>
                    </label>
                    <ModelField loading={modelListLoading(settings.transcriptionProvider)}>
                      <span>モデル</span>
                      {settings.transcriptionProvider === "openai" ? (
                        <ModelSelect
                          options={openAiTranscriptionOptions(transcriptionList)}
                          value={settings.transcriptionModel}
                          onChange={updateTranscriptionModel}
                        />
                      ) : (
                        <input
                          type="text"
                          value={settings.transcriptionModel}
                          autoComplete="off"
                          spellCheck={false}
                          aria-describedby={
                            settings.transcriptionProvider === "custom" ? "custom-model-hint" : undefined
                          }
                          placeholder={
                            settings.transcriptionProvider === "openrouter"
                              ? DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL
                              : "例: whisper-1"
                          }
                          onChange={(e) => updateTranscriptionModel(e.target.value)}
                        />
                      )}
                    </ModelField>
                  </div>
                  {settings.transcriptionProvider === "custom" && (
                    <p id="custom-model-hint" className="hint field-full">
                      モデル名が分からないときは、仮の名前で保存し、API キーを保存した後に一覧から選び直せます。
                    </p>
                  )}
                  {/* 欄は取得中から出し、取得が終わっても下の項目の位置が変わらないようにする */}
                  {settings.transcriptionProvider !== "openai" &&
                    (transcriptionList?.models || modelListLoading(settings.transcriptionProvider)) && (
                    <ModelPicker
                      key={settings.transcriptionProvider}
                      list={transcriptionList}
                      value={settings.transcriptionModel}
                      onChange={updateTranscriptionModel}
                    />
                  )}
                  <ModelListMessages
                    error={modelListLoading(settings.transcriptionProvider) ? null : transcriptionListError}
                    notices={[transcriptionNotice]}
                  />
                  <label className="field">
                    <span>マイク</span>
                    <select
                      value={settings.inputDeviceId ?? ""}
                      onChange={(e) => update("inputDeviceId", e.target.value || null)}
                    >
                      <option value="">
                        既定のマイク
                        {devices.find((d) => d.isDefault) ? `（${devices.find((d) => d.isDefault)!.name}）` : ""}
                      </option>
                      {devices.map((d) => (
                        <option key={d.id} value={d.id}>
                          {d.name}
                        </option>
                      ))}
                      {settings.inputDeviceId && !devices.some((d) => d.id === settings.inputDeviceId) && (
                        <option value={settings.inputDeviceId}>（見つからないデバイス）</option>
                      )}
                    </select>
                    {deviceError && <small className="error-text">{deviceError}</small>}
                  </label>
                  <label className="check">
                    <input
                      type="checkbox"
                      checked={settings.captureSystemAudio}
                      onChange={(e) => update("captureSystemAudio", e.target.checked)}
                    />
                    <span>
                      相手の声（PC から流れる音声）も取り込む
                      <small>
                        {"オンライン会議の相手の声を「相手」として文字起こしします。" +
                          "スピーカーで聞くとマイクにも相手の声が入り二重に記録されるため、ヘッドホンをおすすめします。"}
                      </small>
                    </span>
                  </label>
                </section>

                <MeetingDetectionSection
                  settings={settings}
                  onAutoRecordChange={(value) => {
                    autoEdit.current = { value, known: autoRecord.current?.revision ?? 0, afterSend: true };
                    update("autoRecordMeetings", value);
                  }}
                  onLaunchChange={(value) => update("launchAtLogin", value)}
                  onError={(text) => setMessage({ kind: "error", text })}
                />

                <section className="settings-section">
                  <h3>AI 議事録・チャット</h3>
                  <div className="field-row">
                    <ModelField loading={modelListLoading("anthropic")}>
                      <span>Claude のモデル</span>
                      <ModelSelect
                        options={claudeOptions(claudeList, "chat")}
                        value={settings.claudeModel}
                        onChange={(value) => update("claudeModel", value)}
                      />
                    </ModelField>
                    <label className="field">
                      <span>議事録での自分の呼び名</span>
                      <input
                        value={settings.myName}
                        placeholder="自分"
                        onChange={(e) => update("myName", e.target.value)}
                      />
                    </label>
                  </div>
                  <ModelListMessages
                    error={modelListLoading("anthropic") ? null : claudeListError}
                    notices={[modelNotice(claudeList, settings.claudeModel, "chat")]}
                  />
                </section>

                <CompanionSection
                  settings={settings}
                  onCompanionChange={(value) => update("companion", value)}
                  onNotesChange={(value) => update("companionNotes", value)}
                  onBrowserChange={(value) => update("companionBrowser", value)}
                  onBrowserProfilesChange={(value) => update("browserProfiles", value)}
                  onError={(text) => setMessage({ kind: "error", text })}
                  modelField={
                    <ModelField loading={modelListLoading("anthropic")}>
                      <span>相棒のモデル</span>
                      <ModelSelect
                        options={claudeOptions(claudeList, "companion")}
                        value={settings.companionModel}
                        onChange={(value) => update("companionModel", value)}
                      />
                    </ModelField>
                  }
                  modelMessages={
                    <ModelListMessages
                      error={null}
                      notices={[modelNotice(claudeList, settings.companionModel, "companion")]}
                    />
                  }
                />
              </>
            )}

            <AboutSection
              updater={updater}
              autoUpdate={settings?.autoUpdate ?? null}
              onAutoUpdateChange={(value) => update("autoUpdate", value)}
              onOpenHelp={setHelpTab}
            />
          </div>

          <footer className="modal-footer">
            {message && (
              <p className={message.kind === "ok" ? "ok-text" : "error-text"} role="status">
                {message.text}
              </p>
            )}
            <button type="button" className="button" onClick={onClose}>
              閉じる
            </button>
            <button
              type="button"
              className="button button-primary"
              onClick={save}
              disabled={!settings || saving !== null}
            >
              {saving === "settings" ? "保存中…" : "設定を保存"}
            </button>
          </footer>
        </div>
      </div>
      {helpTab && <HelpDialog initialTab={helpTab} onClose={() => setHelpTab(null)} />}
    </>
  );
}

interface ModelSelectProps {
  options: ModelOption[];
  value: string;
  onChange(value: string): void;
}

/** モデルの選択。保存済みの値が一覧にないときは、その値を末尾に出して選んだままにする（別のモデルに置き換えない） */
function ModelSelect({ options, value, onChange }: ModelSelectProps) {
  return (
    <select value={value} onChange={(e) => onChange(e.target.value)}>
      {options.map((option) => (
        <option key={option.value} value={option.value}>
          {option.label}
        </option>
      ))}
      {!options.some((option) => option.value === value) && <option value={value}>{value}</option>}
    </select>
  );
}

/** モデルの欄。取得中の知らせは項目名の行に重ねて出し、出し入れで他の項目の位置を変えない */
function ModelField({ loading, children }: { loading: boolean; children: ReactNode }) {
  return (
    <div className="model-field">
      <label className="field">{children}</label>
      {loading && <p className="hint model-list-loading">モデルの一覧を取得しています。</p>}
    </div>
  );
}

interface ModelPickerProps {
  /** 接続先の一覧（1 度も読めていない間は undefined） */
  list: ModelListView | undefined;
  value: string;
  onChange(value: string): void;
}

/** モデル名の入力欄を残したまま、接続先の一覧から名前で絞り込んで選ぶ欄 */
function ModelPicker({ list, value, onChange }: ModelPickerProps) {
  const [filter, setFilter] = useState("");
  const options = pickerOptions(list, filter);
  return (
    <div className="field-row field-full">
      <label className="field">
        <span>一覧を名前で絞り込む</span>
        <input
          type="search"
          value={filter}
          disabled={!list?.models}
          autoComplete="off"
          spellCheck={false}
          onChange={(e) => setFilter(e.target.value)}
          onKeyDown={(e) => {
            // 文字があるときの Esc は、文字の消去だけに使う（設定画面を閉じる処理へ伝えない）
            if (e.key !== "Escape" || !filter || e.nativeEvent.isComposing || e.keyCode === 229) return;
            e.preventDefault();
            e.stopPropagation();
            setFilter("");
          }}
        />
      </label>
      <label className="field">
        <span>一覧から選ぶ</span>
        <select
          disabled={!list?.models}
          value={options.some((option) => option.value === value) ? value : ""}
          onChange={(e) => e.target.value && onChange(e.target.value)}
        >
          <option value="">{list?.models ? `選んでください（${options.length} 件）` : "取得中です"}</option>
          {options.map((option) => (
            <option key={option.value} value={option.value}>
              {option.label}
            </option>
          ))}
        </select>
      </label>
    </div>
  );
}

interface ModelListMessagesProps {
  error: string | null;
  notices: (string | null)[];
}

/** 一覧を取得できなかった理由と、選んでいるモデルについての知らせ */
function ModelListMessages({ error, notices }: ModelListMessagesProps) {
  return (
    <>
      {error && <p className="hint field-full">{error}</p>}
      {notices.map((notice) => notice && <p key={notice} className="hint field-full">{notice}</p>)}
    </>
  );
}

interface AboutSectionProps {
  updater: Updater;
  /** 設定「新しいバージョンを自動でインストールする」（設定を読み込むまでは null） */
  autoUpdate: boolean | null;
  onAutoUpdateChange(value: boolean): void;
  onOpenHelp(tab: HelpTab): void;
}

/** バージョンの表示、更新の確認と実行、自動更新の設定、ヘルプへのリンク */
function AboutSection({ updater, autoUpdate, onAutoUpdateChange, onOpenHelp }: AboutSectionProps) {
  const backend = useBackend();
  const [version, setVersion] = useState<string | null>(null);
  const { status } = updater;
  const { checking, message, check, install } = useUpdateActions(updater);
  const available = status.available;
  const idle = status.phase === "idle";

  // 更新の状態が変わったら読み直す（プレビューでは、更新の完了でバージョンが変わる）
  useEffect(() => {
    backend
      .getAppVersion()
      .then(setVersion)
      .catch(() => undefined);
  }, [backend, status.phase]);

  return (
    <section className="settings-section" aria-labelledby="about-title">
      <h3 id="about-title">このアプリについて</h3>
      <div className="about-row">
        <LogoMark size={30} />
        <strong className="about-version">Kiroscribe {version ?? ""}</strong>
        <button
          type="button"
          className="button"
          onClick={() => void check()}
          disabled={checking || !idle}
        >
          {checking ? "確認中…" : "更新を確認"}
        </button>
      </div>

      <div className="about-status" aria-live="polite">
        {available && idle && (
          <div className="about-update">
            <p>
              新しいバージョン <strong>{available.version}</strong>{" "}
              {status.ready ? "の準備ができました。ウィンドウを閉じると更新します" : "があります"}
            </p>
            <button type="button" className="button button-primary" onClick={() => void install()}>
              {status.ready ? "今すぐ更新" : "更新して再起動"}
            </button>
          </div>
        )}
        {!idle && <UpdateProgress updater={updater} />}
        {updater.installError && <p className="error-text">{updater.installError}</p>}
        {message && <p className={message.kind === "ok" ? "ok-text" : "error-text"}>{message.text}</p>}
      </div>

      {available?.notes && idle && (
        <details className="about-notes">
          <summary>{available.version} の変更点</summary>
          <Markdown text={available.notes} />
        </details>
      )}

      {autoUpdate !== null && (
        <label className="check">
          <input type="checkbox" checked={autoUpdate} onChange={(e) => onAutoUpdateChange(e.target.checked)} />
          <span>
            新しいバージョンを自動でインストールする
            <small>
              {"オンにすると、ウィンドウを閉じていて、録音もしていないときに更新します。" +
                "オフのときは、新しいバージョンがあることだけを知らせます。"}
            </small>
          </span>
        </label>
      )}

      <p className="about-links">
        <button type="button" className="link-button" onClick={() => onOpenHelp("guide")}>
          使い方
        </button>
        <button type="button" className="link-button" onClick={() => onOpenHelp("releases")}>
          リリースノート
        </button>
      </p>

      <DebugLogSave />
      <DebugLogSubmit />
    </section>
  );
}

/** デバッグ用のログのファイル名（例: kiroscribe-debug-20261127-1904.zip） */
export function debugBundleFileName(now: Date): string {
  const two = (n: number) => String(n).padStart(2, "0");
  const date = `${now.getFullYear()}${two(now.getMonth() + 1)}${two(now.getDate())}`;
  return `kiroscribe-debug-${date}-${two(now.getHours())}${two(now.getMinutes())}.zip`;
}

const DEBUG_LOG_EXIT_DETAILS =
  "ログには、終了理由、Windows のセッション終了通知、前回の終了記録の欠落も含まれます。" +
  "パニック時は、スレッド区分と進行中の処理区分を記録します。" +
  "ソース位置（ファイル・行・列）は、アプリ内の位置を確認できた場合に記録します。";

/**
 * デバッグ用のログ: 「詳しい記録」の切り替えと、ログをまとめた zip の保存
 * （会議を自動で検出できなかった・録音が止まった などのときに、原因を調べるため）
 */
function DebugLogSave() {
  const backend = useBackend();
  const [busy, setBusy] = useState(false);
  const [verboseUntil, setVerboseUntil] = useState<number | null | undefined>(undefined);
  // 切り替えの途中は、次の切り替えを受け付けない（続けて押すと、答えの順番が入れ替わり、表示と本体が食い違うため）
  const [switching, setSwitching] = useState(false);
  const [message, setMessage] = useState<{ kind: "ok" | "error"; text: string } | null>(null);

  useEffect(() => {
    if (switching || verboseUntil === null) return;
    let active = true;
    let timer: number | undefined;
    const refresh = async () => {
      try {
        const status = await backend.getDebugLogStatus();
        if (active) setVerboseUntil(status.verboseUntil);
      } catch {
        if (active && verboseUntil === undefined) setVerboseUntil(null);
      }
      if (active && verboseUntil !== undefined) timer = window.setTimeout(refresh, 2000);
    };
    if (verboseUntil === undefined) void refresh();
    else timer = window.setTimeout(refresh, 2000);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [backend, switching, verboseUntil]);

  const toggleVerbose = async (enabled: boolean) => {
    setMessage(null);
    setSwitching(true);
    try {
      const status = await backend.setDebugVerbose(enabled);
      setVerboseUntil(status.verboseUntil);
    } catch (err) {
      setMessage({ kind: "error", text: errorMessage(err) });
    } finally {
      setSwitching(false);
    }
  };

  const save = async () => {
    setBusy(true);
    setMessage(null);
    try {
      const path = await backend.saveDebugBundle(debugBundleFileName(new Date()));
      if (path) setMessage({ kind: "ok", text: `デバッグ用のログを保存しました: ${path}` });
    } catch (err) {
      setMessage({ kind: "error", text: errorMessage(err) });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="about-record">
      {verboseUntil !== undefined && (
        <label className="check">
          <input
            type="checkbox"
            checked={verboseUntil !== null}
            disabled={switching}
            onChange={(e) => void toggleVerbose(e.target.checked)}
          />
          <span>
            詳しい記録を残す（24 時間）
            <small>
              {verboseUntil !== null
                ? `${shortDateTimeLabel(verboseUntil)} まで、細かい出来事も記録します。時間が過ぎると、自動でオフに戻ります。`
                : "オンにすると、24 時間だけ、細かい出来事（文字起こしの 1 回ごとの結果など）も記録します。"}
            </small>
          </span>
        </label>
      )}
      <button type="button" className="link-button" onClick={() => void save()} disabled={busy}>
        デバッグ用のログを保存…
      </button>
      <small className="hint">
        {"不具合の原因を調べるための記録を、1 つの ZIP にまとめて保存します。" +
          "入るのは、アプリの動きの記録（起動と終了、更新の確認、会議の検出の判断、録音、文字起こしと AI の処理の成否・時間・エラー分類コード、モデルの一覧の取得の成否と件数）、" +
          "会議の検出の記録（マイク使用の開始・終了の時刻、録音セッションの状態、拡張機能の通知、Slack のログの状態、Zoom の会議の窓があるか。未知のブラウザ名は other、Zoom サブドメインは *.zoom.us）、" +
          "アプリと OS のバージョン、設定（API キー・呼び名・マイクは設定済みかどうかだけ、接続先・言語・モデルは既知の区分。「その他」の URL とホスト名は含めない）です。" +
          DEBUG_LOG_EXIT_DETAILS +
          "ログと会議の検出の記録に残すアプリ名は、既知の会議アプリ・ブラウザ・診断用の既知プロセス（update.exe・msedgewebview2.exe など）・Kiroscribe 自身の名前（置き場所を問わない。既知ストアアプリは正規化名）、" +
          "Windows の既定の Program Files・Program Files (x86)（通常は C: ドライブ）と、その中の WindowsApps 配下のアプリのうち ASCII の英数字と . _ - だけで構成され、.exe で終わる実行ファイル名、" +
          "ストアアプリのパッケージ名（ASCII の英数字と . _ - だけの名前。既知の発行元 ID 以外は publisher に置換）で、それ以外は other にまとめます。" +
          "録音・ノート・文字起こし・議事録・AI チャットの内容、API キー、窓やタブの題、ローカルのパス、利用者名、外部由来の自由記述エラー本文、パニックのメッセージは記録しません。" +
          "旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。"}
      </small>
      {message && (
        <p className={message.kind === "ok" ? "ok-text" : "error-text"} role="status">
          {message.text}
        </p>
      )}
    </div>
  );
}

/** 提出の前に出す確認の文 */
export const DEBUG_LOG_SUBMIT_CONFIRM =
  "デバッグ用のログを開発者に送ります。\n\n" +
  "送るもの: アプリの動きの記録（会議の検出の判断、処理の成否・時間・エラー分類コード、ノートごとの乱数の ID）、会議の検出の記録（マイク使用の開始・終了の時刻、録音セッションの状態、拡張機能の通知、Slack のログの状態、Zoom の会議の窓があるか。未知のブラウザ名は other、Zoom サブドメインは *.zoom.us）、" +
  "アプリと OS のバージョン、Windows のビルド番号、CPU の種類、ZIP を作った時刻、「詳しい記録を残す」の期限、設定（API キー・呼び名・マイクは設定済みかどうかだけ、会議の相棒・相手の声の取り込み・会議の自動検出・Windows の起動時の起動・自動更新はオン・オフ、接続先・言語・モデルは既知の区分。「その他」の URL とホスト名は含めない）\n" +
  DEBUG_LOG_EXIT_DETAILS + "\n" +
  "ログと会議の検出の記録に残すアプリ名: 既知の会議アプリ・ブラウザ・診断用の既知プロセス（update.exe・msedgewebview2.exe など）・Kiroscribe 自身の名前（置き場所を問わない。既知ストアアプリは正規化名）、" +
  "Windows の既定の Program Files・Program Files (x86)（通常は C: ドライブ）と、その中の WindowsApps 配下のアプリのうち ASCII の英数字と . _ - だけで構成され、.exe で終わる実行ファイル名、" +
  "ストアアプリのパッケージ名（ASCII の英数字と . _ - だけの名前。既知の発行元 ID 以外は publisher に置換）。それ以外は other\n" +
  "送らないもの: 録音・ノート・文字起こし・議事録・AI チャットの内容、API キー、窓やタブの題、ローカルのパス、利用者名、外部由来の自由記述エラー本文、パニックのメッセージ\n" +
  "旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。\n\n" +
  "提出には、このアプリの導入ごとに作る乱数の ID を添えます。利用者名や端末名は ID に含めません。\n\n" +
  "送ったログは開発者だけが見られる場所に置き、30 日で消します。\n" +
  "送ると、受付先が送信元の IP アドレスを、開発者だけが見られる場所に記録し、ログと同じく 30 日で消します。送りますか？";

/** オフラインのときの文 */
export const DEBUG_LOG_SUBMIT_OFFLINE =
  "インターネットにつながっていないため、ログを送れません。接続してから、もう一度お試しください";

type SubmitState =
  | { phase: "idle" }
  | { phase: "confirming" }
  | { phase: "packing" }
  | { phase: "sending"; percent: number }
  | { phase: "done"; id: string }
  | { phase: "error"; message: string };

function submissionBusy(state: SubmitState): boolean {
  return state.phase === "confirming" || state.phase === "packing" || state.phase === "sending";
}

function isOffline(): boolean {
  return typeof navigator !== "undefined" && navigator.onLine === false;
}

/** 設定画面を閉じても、確認から提出の完了まで同じ状態を使う。 */
function createLogSubmission(backend: Backend) {
  const listeners = new Set<() => void>();
  let state: SubmitState = { phase: "idle" };
  const setState = (next: SubmitState) => {
    state = next;
    listeners.forEach((listener) => listener());
  };

  const submit = async () => {
    if (submissionBusy(state)) return;
    if (isOffline()) {
      setState({ phase: "error", message: DEBUG_LOG_SUBMIT_OFFLINE });
      return;
    }
    const previous = state;
    setState({ phase: "confirming" });
    try {
      if (!(await backend.confirm(DEBUG_LOG_SUBMIT_CONFIRM, "デバッグ用のログを提出", "info"))) {
        setState(previous);
        return;
      }
      if (isOffline()) {
        setState({ phase: "error", message: DEBUG_LOG_SUBMIT_OFFLINE });
        return;
      }
      setState({ phase: "packing" });
      const requestId = crypto.getRandomValues(new Uint32Array(4)).join("-");
      let listening = true;
      const unsubscribe = await backend.onLogSubmitProgress((progress) => {
        if (!listening || progress.requestId !== requestId) return;
        const { sent, total } = progress;
        const percent = total > 0 ? Math.min(100, Math.floor((sent / total) * 100)) : 0;
        setState({ phase: "sending", percent });
      });
      let result;
      try {
        result = await backend.submitDebugLogs(requestId);
      } finally {
        listening = false;
        await Promise.resolve(unsubscribe()).catch(() => undefined);
      }
      setState({ phase: "done", id: result.id });
    } catch (err) {
      setState({ phase: "error", message: errorMessage(err) });
    }
  };

  return {
    submit,
    getState: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
}

const logSubmissions = new WeakMap<Backend, ReturnType<typeof createLogSubmission>>();

function DebugLogSubmit() {
  const backend = useBackend();
  let submission = logSubmissions.get(backend);
  if (!submission) {
    submission = createLogSubmission(backend);
    logSubmissions.set(backend, submission);
  }
  const state = useSyncExternalStore(submission.subscribe, submission.getState);

  return (
    <div className="about-record">
      <button type="button" className="link-button" onClick={submission.submit} disabled={submissionBusy(state)}>
        デバッグ用のログを提出…
      </button>
      <small className="hint">
        {"「デバッグ用のログを保存…」と同じ zip を、開発者に直接送ります。" +
          "保存したファイルを渡す手間がかかりません。送る前に、送るものを確かめる画面が出ます。"}
      </small>
      <div aria-live="polite">
        {state.phase === "packing" && <p role="status">ログをまとめています…</p>}
        {state.phase === "sending" && (
          <p role="status">
            ログを送っています… {state.percent}%
            <progress max={100} value={state.percent} aria-label="ログの送信" />
          </p>
        )}
        {state.phase === "done" && (
          <p className="ok-text" role="status">
            ログを提出しました。提出の番号: <strong>{state.id}</strong>（問い合わせるときに伝えてください）
            <button
              type="button"
              className="link-button"
              onClick={() => void backend.copyText(state.id).catch(() => undefined)}
            >
              番号をコピー
            </button>
          </p>
        )}
        {state.phase === "error" && (
          <p className="error-text" role="status">
            {state.message}
          </p>
        )}
      </div>
    </div>
  );
}

interface ApiKeyFieldProps {
  provider: Provider;
  label: string;
  purpose: string;
  /** キーを発行するページ（既定のブラウザで開く）。未指定のときはリンクを出さない */
  issueUrl?: string;
  configured: boolean;
  /** 保存を抑止している理由（未保存の URL があるときなど） */
  saveDisabledReason?: string;
  busy: boolean;
  onSave(provider: Provider, value: string, message: string): Promise<boolean>;
  onError(message: string): void;
}

function ApiKeyField({
  provider,
  label,
  purpose,
  issueUrl,
  configured,
  saveDisabledReason,
  busy,
  onSave,
  onError,
}: ApiKeyFieldProps) {
  const backend = useBackend();
  const [value, setValue] = useState("");

  const submit = async (next: string, doneMessage: string) => {
    if (await onSave(provider, next, doneMessage)) setValue("");
  };

  return (
    <div className="api-key">
      <div className="api-key-head">
        <KeyIcon size={16} />
        <strong>{label}</strong>
        <span className={`badge ${configured ? "badge-ok" : "badge-muted"}`}>
          {configured ? "設定済み" : "未設定"}
        </span>
      </div>
      <p className="hint">
        {purpose}
        {issueUrl && (
          <button
            type="button"
            className="link-button"
            aria-label={`${label} のキーを発行する`}
            onClick={() => backend.openExternal(issueUrl).catch((err) => onError(errorMessage(err)))}
          >
            キーを発行する
            <ExternalLinkIcon size={12} />
          </button>
        )}
      </p>
      {saveDisabledReason && <p className="hint">{saveDisabledReason}</p>}
      <form
        className="api-key-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (!busy && !saveDisabledReason && value.trim()) void submit(value, `${label} のキーを保存しました`);
        }}
      >
        <input
          type="password"
          value={value}
          autoComplete="off"
          spellCheck={false}
          disabled={Boolean(saveDisabledReason)}
          placeholder={configured ? "新しいキーで置き換える" : "キーを貼り付け"}
          aria-label={`${label} の API キー`}
          onChange={(e) => setValue(e.target.value)}
        />
        <button type="submit" className="button" disabled={busy || Boolean(saveDisabledReason) || !value.trim()}>
          保存
        </button>
        {configured && (
          <button
            type="button"
            className="button button-ghost"
            disabled={busy}
            onClick={() => void submit("", `${label} のキーを削除しました`)}
          >
            削除
          </button>
        )}
      </form>
    </div>
  );
}
