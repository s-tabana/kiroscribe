import { useEffect, useState } from "react";
import type { Backend } from "../lib/backend";
import { IDLE_STATUS, type RecordingStatus } from "../lib/types";

/** 録音状態をバックエンドのイベントと同期して保持する */
export function useRecordingStatus(backend: Backend) {
  const [status, setStatus] = useState<RecordingStatus>(IDLE_STATUS);
  useEffect(() => {
    let active = true;
    let latest = 0;
    // 登録中の変更を取り直し、取得中に通知が届いたらその応答を破棄する。
    const load = () => {
      if (!active) return;
      const request = ++latest;
      void backend.getRecordingStatus().then((next) => {
        if (active && request === latest) setStatus(next);
      }).catch(() => {
        // 取得に失敗しても、次の通知で表示を更新する。
      });
    };
    load();
    const unsubscribe = backend.onRecordingStatus((next) => {
      latest++;
      if (active) setStatus(next);
    }, load);
    return () => {
      active = false;
      unsubscribe();
    };
  }, [backend]);
  return status;
}
