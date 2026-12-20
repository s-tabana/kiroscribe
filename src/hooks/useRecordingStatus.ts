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
  const active = useRef<(() => void) | null>(null);
  useEffect(() => {
    const load = () => {
      const request = ++latest.current;
      void backend.getRecordingStatus().then((next) => {
        if (request === latest.current) setStatus(next);
      }).catch(() => {
        // 取得に失敗しても、次の通知で表示を更新する。
      });
    };
    active.current = load;
    load();
    const unsubscribe = backend.onRecordingStatus((next) => {
      if (active.current !== load) return;
      notifications.current++;
      latest.current++;
      setStatus(next);
    }, () => {
      if (active.current !== load) return;
      // 登録前の通知を受け取れなかった場合も、操作の応答より再取得を優先する。
      notifications.current++;
      load();
    });
    return () => {
      active.current = null;
      latest.current++;
      unsubscribe();
    };
  }, [backend]);

  const run = useCallback(async (action: () => Promise<RecordingStatus>) => {
    const load = active.current;
    const before = notifications.current;
    const next = await action();
    if (!load || active.current !== load) return;
    // 操作前に送られた通知が遅れて届く場合も、本体の現在の状態を確認する。
    if (before !== notifications.current) {
      load();
    } else {
      latest.current++;
      setStatus(next);
    }
  }, []);

  return { status, run };
}
