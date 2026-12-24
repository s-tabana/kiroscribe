import { useCallback, useEffect, useRef, useState } from "react";
import { errorMessage, useBackend } from "../lib/backend";
import { useModalDialog } from "../hooks/useModalDialog";
import {
  browserExtensionStatusText,
  microphoneStatusText,
  slackStatusText,
  zoomWindowStatusText,
} from "../lib/meetingSignals";
import type { MeetingSignalStatus, Settings } from "../lib/types";
import { CloseIcon } from "./icons";

interface MeetingDetectionSectionProps {
  settings: Settings;
  onAutoRecordChange(value: boolean): void;
  onLaunchChange(value: boolean): void;
  onError(message: string): void;
}

/**
 * 設定の「会議の自動検出」。
 * オンとオフは「設定を保存」で保存する。信号の源の状態は、その場で本体から読む。
 */
export function MeetingDetectionSection({
  settings,
  onAutoRecordChange,
  onLaunchChange,
  onError,
}: MeetingDetectionSectionProps) {
  const backend = useBackend();
  const [status, setStatus] = useState<MeetingSignalStatus | null>(null);
  const [failed, setFailed] = useState(false);
  const [help, setHelp] = useState(false);
  const [opening, setOpening] = useState(false);
  const busy = useRef(false);
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const apply = useCallback((next: MeetingSignalStatus) => {
    setFailed(false);
    setStatus((current) => (current && current.revision > next.revision ? current : next));
  }, []);

  useEffect(() => {
    let active = true;
    const show = (next: MeetingSignalStatus) => {
      if (active) apply(next);
    };
    const load = () => {
      backend.getMeetingSignalStatus().then(show).catch((err) => {
        if (!active) return;
        setFailed(true);
        onErrorRef.current(errorMessage(err));
      });
    };
    load();
    const off = backend.onMeetingSignalStatus(show, load);
    return () => {
      active = false;
      off();
    };
  }, [apply, backend]);

  const install = async () => {
    if (busy.current) return;
    busy.current = true;
    setOpening(true);
    setHelp(true);
    try {
      await backend.openMeetingExtension();
    } catch (err) {
      onError(errorMessage(err));
    } finally {
      busy.current = false;
      setOpening(false);
    }
  };

  return (
    <section className="settings-section" aria-labelledby="meeting-detection-title">
      <h3 id="meeting-detection-title">会議の自動検出</h3>
      <label className="check">
        <input
          type="checkbox"
          checked={settings.autoRecordMeetings}
          onChange={(e) => onAutoRecordChange(e.target.checked)}
        />
        <span>
          会議を検出したら自動で録音・文字起こしする
          <small>
            ブラウザの会議は拡張機能で、Slack のハドルはログで、Zoom は会議の窓かマイクで、Teams と Discord
            はマイクで検出します。始まると新しいノートを作って録音し、終わって 20 秒たつと停止します。
          </small>
        </span>
      </label>
      <label className="check">
        <input
          type="checkbox"
          checked={settings.launchAtLogin}
          onChange={(e) => onLaunchChange(e.target.checked)}
        />
        <span>
          Windows の起動時に Kiroscribe を起動する
          <small>タスクトレイに常駐し、ウィンドウを閉じても会議の検出と録音を続けます。</small>
        </span>
      </label>

      <div className="signal-sources">
        <h4>信号の源</h4>
        {status ? (
          <>
            <h5>ブラウザの拡張機能</h5>
            <ul className="signal-browsers" aria-label="ブラウザの拡張機能">
              {status.browsers.map((browser) => (
                <li key={browser.id}>
                  <span>{browser.label}</span>
                  <span className={browser.state === "outdated" ? "signal-outdated" : undefined}>
                    {browserExtensionStatusText(browser)}
                  </span>
                </li>
              ))}
            </ul>
            <dl>
              <dt>Slack</dt>
              <dd>{slackStatusText(status.slack)}</dd>
              <dt>Zoom の会議の窓</dt>
              <dd>{zoomWindowStatusText(status.zoomWindow)}</dd>
              <dt>マイクの使用</dt>
              <dd>{microphoneStatusText(status.microphone)}</dd>
            </dl>
          </>
        ) : (
          <p className="hint">{failed ? "状態を表示できません" : "確認しています"}</p>
        )}
        <div className="signal-actions">
          <button type="button" className="button" onClick={install} disabled={opening}>
            拡張機能を入れる
          </button>
        </div>
      </div>
      {help && <ExtensionInstallHelp onClose={() => setHelp(false)} />}
    </section>
  );
}

/** ブラウザごとの、拡張機能の入れ方。フォルダを開けなくても表示する。 */
function ExtensionInstallHelp({ onClose }: { onClose(): void }) {
  const { dialogRef, onBackdropMouseDown } = useModalDialog(onClose);
  return (
    <div className="modal-backdrop modal-backdrop-top" onMouseDown={onBackdropMouseDown}>
      <div
        className="modal extension-help"
        role="dialog"
        aria-modal="true"
        aria-labelledby="extension-help-title"
        ref={dialogRef}
        tabIndex={-1}
      >
        <header className="modal-header">
          <h2 id="extension-help-title">拡張機能の入れ方</h2>
          <button type="button" className="icon-button" onClick={onClose} aria-label="入れ方を閉じる">
            <CloseIcon />
          </button>
        </header>
        <div className="modal-body">
          <p className="hint">
            開いたフォルダを使います。Chromium 系は拡張機能そのもののフォルダ、Firefox 系は署名済みのファイルがあるフォルダです。
          </p>
          <h3>Brave・Chrome・Edge</h3>
          <ol>
            <li>拡張機能のページを開きます。Brave は brave://extensions、Chrome は chrome://extensions、Edge は edge://extensions です。</li>
            <li>デベロッパー モードをオンにします。</li>
            <li>「パッケージ化されていない拡張機能を読み込む」で、開いた拡張機能のフォルダを選びます。</li>
          </ol>
          <h3>Zen・Firefox</h3>
          <ol>
            <li>about:addons を開きます。</li>
            <li>歯車のメニューから「ファイルからアドオンをインストール」を選びます。</li>
            <li>開いたフォルダの kiroscribe-meeting-signals.xpi を選び、確認で「追加」を押します。</li>
          </ol>
        </div>
        <footer className="modal-footer">
          <button type="button" className="button button-primary" onClick={onClose}>
            閉じる
          </button>
        </footer>
      </div>
    </div>
  );
}
