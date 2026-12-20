import { useCallback, useEffect, useRef, useState } from "react";
import type { Backend } from "../lib/backend";
import { IDLE_STATUS, type RecordingStatus } from "../lib/types";

/** 録音状態をバックエンドのイベントと同期して保持する */
export function useRecordingStatus(backend: Backend) {
  return useRecordingController(backend).status;
}

export function useRecordingController(backend: Backend) {
  const latest = useRef(0);
  const notifications = useRef(0);
  const [status, setStatus] = useState<RecordingStatus>(IDLE_STATUS);
  useEffect(() => {
    let active = true;
    // 登録中の変更を取り直し、取得中に通知が届いたらその応答を破棄する。
    const load = () => {
      if (!active) return;
      const request = ++latest.current;
      void backend.getRecordingStatus().then((next) => {
        if (active && request === latest.current) setStatus(next);
      }).catch(() => {
        // 取得に失敗しても、次の通知で表示を更新する。
      });
    };
    load();
    const unsubscribe = backend.onRecordingStatus((next) => {
      if (!active) return;
      notifications.current++;
      latest.current++;
      setStatus(next);
    }, load);
    return () => {
      active = false;
      notifications.current++;
      unsubscribe();
    };
  }, [backend]);
  // 操作中に通知が届いたら、遅れた操作の応答で上書きしない。
  const run = useCallback(async (action: () => Promise<RecordingStatus | undefined>) => {
    const before = notifications.current;
    const next = await action();
    if (next && before === notifications.current) {
      latest.current++;
      setStatus(next);
    }
  }, []);

  return { status, run };
}
