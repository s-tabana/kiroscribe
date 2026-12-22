import { useCallback, useEffect, useRef, useState } from "react";
import { errorMessage, useBackend } from "../lib/backend";
import type { PopupPayload } from "../lib/types";
import { formatElapsed } from "../lib/elapsed";
import { displayTitle } from "../lib/notes";
import { useRecordingElapsed, useRemaining } from "../hooks/useRecordingTime";
import { useRecordingStatus } from "../hooks/useRecordingStatus";
import { CloseIcon, LogoMark, SparklesIcon, StopIcon } from "./icons";

/** 停止を知らせたあと、自動で閉じるまでの時間 */
const AUTO_CLOSE_MS = 30_000;

/** 録音中のノートについての表示（録音中・会議が終わったかの確認） */
type LivePayload = Extract<PopupPayload, { kind: "recording" | "confirmEnd" }>;

function stoppedOf(shown: { app: string; noteId: string; title: string }): PopupPayload {
  return { kind: "stopped", app: shown.app, noteId: shown.noteId, title: shown.title };
}

/**
 * 会議を検出したときに画面右下に出す小さなウィンドウ。
 * 録音の開始・停止を知らせ、ノートを開く・停止する・議事録を作るの操作を受け付ける。
 */
export function MeetingPopup() {
  const backend = useBackend();
  const [payload, setPayload] = useState<PopupPayload | null>(null);
  const [busy, setBusy] = useState(false);
  /** このポップアップの「停止」で止めた（会議が終わって自動で止まったのではない） */
  const [stoppedHere, setStoppedHere] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const status = useRecordingStatus(backend);
  const elapsed = useRecordingElapsed(status, payload?.kind === "recording" || payload?.kind === "confirmEnd");
  const remaining = useRemaining(backend, payload?.kind === "confirmEnd" ? payload : null);
  /** このポップアップが自分で出した仕上げ中の表示（本体からの知らせで入れ替わったら、あとから上書きしない） */
  const localFinishing = useRef<PopupPayload | null>(null);

  useEffect(() => {
    // 購読開始の前後に内容を取得する。表示へ反映した取得や通知より古い応答は使わない。
    let active = true;
    let latest = 0;
    /** 表示へ反映した取得・通知の番号 */
    let applied = 0;
    let notified = false;
    const show = (next: PopupPayload) => {
      localFinishing.current = null;
      setPayload(next);
      setStoppedHere(false);
    };
    const load = () => {
      const request = ++latest;
      void backend
        .getPopupState()
        .then((p) => {
          if (!active || request <= applied || !p) return;
          applied = request;
          show(p);
        })
        // 失敗したときは、ほかの取得の応答か通知の内容を表示する
        .catch(() => undefined);
    };
    load();
    const off = backend.onPopupUpdate(
      (p) => {
        notified = true;
        applied = ++latest;
        show(p);
      },
      // 通知は内容の全体を持つので、受け取っていれば読み直さない
      () => {
        if (!notified) load();
      },
    );
    return () => {
      active = false;
      off();
    };
  }, [backend]);

  // 録音を止めたあとは、しばらくしたら自動で閉じる
  useEffect(() => {
    if (payload?.kind !== "stopped") return;
    const timer = setTimeout(() => void backend.closePopup(), AUTO_CLOSE_MS);
    return () => clearTimeout(timer);
  }, [payload, backend]);

  /** 利用者が止めた録音の、仕上げ中の表示にする */
  const showFinishing = useCallback((shown: LivePayload) => {
    const next: PopupPayload = { kind: "finishing", app: shown.app, noteId: shown.noteId, title: shown.title };
    localFinishing.current = next;
    setStoppedHere(true);
    setPayload(next);
    return next;
  }, []);

  // 知らせている録音が、このポップアップの外（メインウィンドウの「停止」など）で止まったら、表示を合わせる。
  // 録音中・確認の表示のまま残ると、その「停止」が、あとから始めた別の録音を止めてしまう。
  // 停止の表示にするのは、仕上げ（保存）が終わってから
  const sawRecording = useRef<string | null>(null);
  useEffect(() => {
    if (
      !payload ||
      payload.kind === "error" ||
      payload.kind === "stopped" ||
      payload.kind === "stoppedUnanswered" ||
      payload.kind === "confirmStart"
    )
      return;
    const mine = status.noteId === payload.noteId;
    const ended = !mine || status.state === "idle";
    if (payload.kind === "recording" || payload.kind === "confirmEnd") {
      if (mine && (status.state === "recording" || status.state === "paused")) {
        sawRecording.current = payload.noteId;
      } else if (mine && status.state === "finishing") {
        showFinishing(payload);
      } else if (ended && sawRecording.current === payload.noteId) {
        setPayload(stoppedOf(payload));
      }
    } else if (stoppedHere && ended && !busy) {
      // 利用者が止めた録音の仕上げが終わった（答えがなく止めるとき・会議の終了で止めるときは、本体からの知らせを待つ）
      setPayload(stoppedOf(payload));
    }
  }, [payload, status, stoppedHere, busy, showFinishing]);

  if (!payload) return <div className="popup" />;

  const stop = async () => {
    if (payload.kind !== "recording") return;
    setBusy(true);
    try {
      // 止めるのは、このポップアップが知らせている録音だけ（もう終わっていたら、表示を合わせるだけにする）
      const current = await backend.getRecordingStatus();
      if (current.noteId !== payload.noteId || current.state === "idle") {
        setPayload(stoppedOf(payload));
        return;
      }
      const local = showFinishing(payload);
      await backend.stopRecording();
      // 本体が先に知らせていたら（停止の表示など）、そのままにする
      setPayload((shown) => (shown === local ? stoppedOf(payload) : shown));
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  /** 会議が終わったかの確認に答える（keep なら録音を続ける） */
  const answer = async (keep: boolean) => {
    if (payload.kind !== "confirmEnd") return;
    const asked = payload;
    setBusy(true);
    try {
      const local = keep ? null : showFinishing(asked);
      // 止めたときは、仕上げが終わってから停止の表示にする（本体からの知らせか、録音の状態を見て）
      await backend.answerRecordingCheck(asked.noteId, asked.deadline, keep);
      if (local) {
        // 答えが受け付けられず、録音が続いている: 確認の表示に戻す（本体からの知らせがあれば、そちらを出す）
        const current = await backend.getRecordingStatus();
        const recording = current.noteId === asked.noteId && (current.state === "recording" || current.state === "paused");
        if (recording && localFinishing.current === local) {
          localFinishing.current = null;
          setStoppedHere(false);
          setPayload(asked);
        }
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  /** 録音前の確認に答える（record なら録音を始める） */
  const answerStart = async (record: boolean) => {
    if (payload.kind !== "confirmStart") return;
    const asked = payload;
    setBusy(true);
    try {
      await backend.answerMeetingConfirm(asked.requestId, record);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const recordingThis = (noteId: string) => status.noteId === noteId && status.state !== "idle";

  return (
    <div className={`popup popup-${payload.kind}`} role="alertdialog" aria-label="会議の自動録音">
      <header className="popup-header" data-tauri-drag-region>
        <LogoMark size={18} />
        <span className="popup-app" data-tauri-drag-region>
          {payload.app}
        </span>
        <button
          type="button"
          className="icon-button"
          onClick={() => void backend.closePopup()}
          aria-label="閉じる"
          title={payload.kind === "recording" || payload.kind === "confirmEnd" ? "閉じる（録音は続きます）" : "閉じる"}
        >
          <CloseIcon size={14} />
        </button>
      </header>

      {payload.kind === "confirmStart" && (
        <>
          <p className="popup-message">
            <strong>録音を始めますか？</strong>
            <span>会議と確かめられるまでは録音しません</span>
          </p>
          <div className="popup-actions">
            <button type="button" className="button" onClick={() => void answerStart(false)} disabled={busy}>
              録音しない
            </button>
            <button
              type="button"
              className="button button-primary"
              onClick={() => void answerStart(true)}
              disabled={busy}
            >
              録音する
            </button>
          </div>
        </>
      )}

      {payload.kind === "recording" && (
        <>
          <p className="popup-message">
            <span
              className={recordingThis(payload.noteId) && status.state === "recording" ? "rec-dot is-live" : "rec-dot"}
              aria-hidden="true"
            />
            自動で録音・文字起こしを始めました
            {recordingThis(payload.noteId) && <strong role="timer">{formatElapsed(elapsed)}</strong>}
            {payload.captureOnly && <span>通話を抜けたら停止を押してください</span>}
          </p>
          <div className="popup-actions">
            <button type="button" className="button" onClick={() => void backend.openNoteFromPopup(payload.noteId, false)}>
              ノートを開く
            </button>
            <button type="button" className="button popup-stop" onClick={() => void stop()} disabled={busy}>
              <StopIcon size={13} />
              停止
            </button>
          </div>
        </>
      )}

      {payload.kind === "finishing" && (
        <p className="popup-message">
          <span className="spinner" aria-hidden="true" />
          {stoppedHere
            ? "録音を停止しました。文字起こしを仕上げています…"
            : "会議が終わりました。文字起こしを仕上げています…"}
        </p>
      )}

      {payload.kind === "stopped" && (
        <>
          <p className="popup-message" title={displayTitle(payload.title)}>
            <span className="popup-text">録音を停止しました。「{displayTitle(payload.title)}」に保存しています。</span>
          </p>
          <div className="popup-actions">
            <button type="button" className="button" onClick={() => void backend.openNoteFromPopup(payload.noteId, false)}>
              ノートを開く
            </button>
            <button
              type="button"
              className="button button-primary"
              onClick={() => void backend.openNoteFromPopup(payload.noteId, true)}
            >
              <SparklesIcon size={14} />
              議事録を作成
            </button>
          </div>
        </>
      )}

      {payload.kind === "confirmEnd" && (
        <>
          <p className="popup-message">
            <strong>会議は終わりましたか？</strong>
            {remaining !== null && (
              <span>
                <span role="timer">{formatElapsed(remaining)}</span> 後に止めて保存します
              </span>
            )}
          </p>
          <div className="popup-actions">
            <button type="button" className="button" onClick={() => void answer(true)} disabled={busy}>
              続ける
            </button>
            <button type="button" className="button popup-stop" onClick={() => void answer(false)} disabled={busy}>
              <StopIcon size={13} />
              止める
            </button>
          </div>
        </>
      )}

      {payload.kind === "stoppedUnanswered" && (
        <>
          <p className="popup-message" title={displayTitle(payload.title)}>
            <span className="popup-text">
              答えがなかったため、録音を停止しました。「{displayTitle(payload.title)}」に保存しています。
            </span>
          </p>
          <div className="popup-actions">
            <button type="button" className="button" onClick={() => void backend.openNoteFromPopup(payload.noteId, false)}>
              ノートを開く
            </button>
            <button
              type="button"
              className="button button-primary"
              onClick={() => void backend.openNoteFromPopup(payload.noteId, true)}
            >
              <SparklesIcon size={14} />
              議事録を作成
            </button>
          </div>
        </>
      )}

      {payload.kind === "error" && (
        <>
          <p className="popup-message error-text">{payload.message}</p>
          <div className="popup-actions">
            <button type="button" className="button button-primary" onClick={() => void backend.openSettingsFromPopup()}>
              設定を開く
            </button>
          </div>
        </>
      )}

      {error && <p className="popup-message error-text">{error}</p>}
    </div>
  );
}
