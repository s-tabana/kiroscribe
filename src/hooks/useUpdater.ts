import { useCallback, useEffect, useState } from "react";
import { classifyCommandError, errorMessage, type Backend } from "../lib/backend";
import { NO_UPDATE, type UpdateStatus } from "../lib/types";

interface UpdaterMessage {
  kind: "ok" | "error";
  text: string;
}

export interface Updater {
  status: UpdateStatus;
  /** ダウンロードの進み具合（0〜100）。大きさが分からなければ null */
  percent: number | null;
  /** 手動で始めた更新の失敗理由 */
  installError: string | null;
  check(): Promise<UpdateStatus>;
  /** 更新を始められない場合は、操作した画面にだけ理由を返す。 */
  install(): Promise<string | null>;
}

export function downloadPercent(status: UpdateStatus): number | null {
  if (!status.totalBytes) return null;
  return Math.min(100, Math.floor((status.downloadedBytes * 100) / status.totalBytes));
}

/**
 * アプリ内更新の状態と操作。状態は Rust 側が持ち、ここはイベントで追いかける。
 * ウィンドウを閉じてトレイにいる間に見つかった更新も分かるよう、ウィンドウが前面に戻ったら読み直す。
 */
export function useUpdater(backend: Backend): Updater {
  const [{ status, installError }, setUpdate] = useState<{
    status: UpdateStatus;
    installError: string | null;
  }>({ status: NO_UPDATE, installError: null });

  // 同じ版の進行通知は、失敗の応答より遅れて届いても理由を消さない。
  const setStatus = useCallback((next: UpdateStatus) => {
    setUpdate((current) => {
      if (current.status.revision > next.revision) return current;
      return {
        status: next,
        installError: current.status.available?.version === next.available?.version ? current.installError : null,
      };
    });
  }, []);

  useEffect(() => {
    let active = true;
    const refresh = () =>
      void backend
        .getUpdateStatus()
        .then((next) => active && setStatus(next))
        .catch(() => undefined);
    // 購読の登録が済むまでの変化は通知を受け取れないので、登録が済んだら読み直す（新しい方を revision で選ぶ）
    const unsubscribe = backend.onUpdateStatus((next) => active && setStatus(next), refresh);
    refresh();
    window.addEventListener("focus", refresh);
    return () => {
      active = false;
      unsubscribe();
      window.removeEventListener("focus", refresh);
    };
  }, [backend, setStatus]);

  const check = useCallback(async () => {
    const next = await backend.checkForUpdate();
    setStatus(next);
    return next;
  }, [backend, setStatus]);

  const { available, ready } = status;
  const install = useCallback(async () => {
    if (!available) return null;
    try {
      // 更新するとアプリが終了するので、録音中は始めない（Rust 側でも確かめている）
      const recording = await backend.getRecordingStatus();
      if (recording.state !== "idle") {
        return "録音を停止してから更新してください";
      }
      const ok = await backend.confirm(
        ready
          ? `Kiroscribe ${available.version} に更新します。\nアプリを終了し、新しいバージョンで起動し直します。`
          : `Kiroscribe ${available.version} に更新します。\nダウンロードが終わるとアプリを終了し、新しいバージョンで起動し直します。`,
        "アプリの更新",
        "info",
      );
      if (!ok) return null;
    } catch (err) {
      return errorMessage(err);
    }
    setUpdate((current) => ({ ...current, installError: null }));
    try {
      await backend.installUpdate();
    } catch (err) {
      const reason = errorMessage(err);
      if (classifyCommandError(reason) === "busy") return reason;
      // 確認中に版が変わる場合があるので、失敗時の状態に理由を付ける。
      setUpdate((current) => ({ ...current, installError: reason }));
    }
    return null;
  }, [backend, available, ready]);

  return { status, percent: downloadPercent(status), installError, check, install };
}

/** 確認結果と更新を始められない理由は、操作した画面でのみ表示する。 */
export function useUpdateActions(updater: Updater) {
  const [checking, setChecking] = useState(false);
  const [message, setMessage] = useState<UpdaterMessage | null>(null);
  const { status, installError } = updater;
  const busy = status.phase !== "idle";
  const version = status.available?.version;

  // 別の画面での更新がすぐに失敗し、進行中の表示を経なかった場合も古い案内を消す。
  useEffect(() => {
    if (busy || installError) setMessage(null);
  }, [busy, installError]);
  useEffect(() => {
    setMessage((current) => (!version && current?.kind === "ok" ? current : null));
  }, [version]);

  async function check() {
    setChecking(true);
    setMessage(null);
    try {
      const next = await updater.check();
      if (!next.available) setMessage({ kind: "ok", text: "最新のバージョンです" });
    } catch (err) {
      setMessage({ kind: "error", text: errorMessage(err) });
    } finally {
      setChecking(false);
    }
  }

  async function install() {
    setMessage(null);
    const reason = await updater.install();
    if (reason) setMessage({ kind: "error", text: reason });
  }

  const stale = message?.kind === "ok" && status.available !== null;
  return { checking, message: stale ? null : message, check, install };
}

/**
 * 自動で更新したあとの知らせ（更新後のバージョン）と、それを消す関数。
 * 自動の更新ではウィンドウを出さずに起動し直すので、次にウィンドウを開いたときに 1 回だけ受け取る。
 */
export function useUpdateNotice(backend: Backend): [string | null, () => void] {
  const [version, setVersion] = useState<string | null>(null);

  useEffect(() => {
    // 受け取れるのは 1 回だけなので、受け取ったものは必ず表示に回す
    const take = () =>
      void backend
        .takeUpdateNotice()
        .then((next) => next && setVersion(next))
        .catch(() => undefined);
    take();
    // 購読の登録が済む前にウィンドウを表示した場合は通知を受け取れないので、登録が済んだら読み直す
    return backend.onMainShown(take, take);
  }, [backend]);

  const dismiss = useCallback(() => setVersion(null), []);
  return [version, dismiss];
}
