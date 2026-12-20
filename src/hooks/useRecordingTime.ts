import { useEffectEvent, useLayoutEffect, useState } from "react";
import type { Backend } from "../lib/backend";
import { elapsedMs } from "../lib/elapsed";
import type { RecordingStatus } from "../lib/types";

interface Timer {
  id: string | null;
  since: number | null;
  last: number;
  elapsed: number;
  rolledBack: boolean;
}

/** 時計が戻った録音だけ、画面で計測済みの時間を一時停止や再開の後も保持する。 */
export function useRecordingElapsed(status: RecordingStatus, active = status.state === "recording") {
  const { noteId: id, runningSince: since, elapsedMs: base, state } = status;
  const [timer, setTimer] = useState<Timer | null>(null);
  const update = useEffectEvent((tick: boolean) => {
    const now = Date.now();
    setTimer((previous) => {
      const same = previous !== null && id !== null && id === previous.id && state !== "finishing";
      const rolledBack = same && (previous.rolledBack || now < previous.last);
      // 通常は画面の更新時刻と本体の値だけで計算し、一時停止の通知の遅れを含めない。
      const last = tick || !previous || rolledBack ? now : Math.min(now, previous.last);
      let elapsed = elapsedMs(status, last);
      if (rolledBack) {
        // 本体の起点が変わったときは、同じ区間を二重に数えない。
        const delta = since !== null && since === previous.since ? Math.max(0, now - previous.last) : 0;
        elapsed = Math.max(elapsed, previous.elapsed + delta);
      }
      return { id: state === "finishing" ? null : id, since, last, elapsed, rolledBack };
    });
  });
  useLayoutEffect(() => {
    update(false);
  }, [id, since, base, state]);
  useLayoutEffect(() => {
    if (!active) return;
    update(true);
    const interval = setInterval(() => update(true), 500);
    return () => clearInterval(interval);
  }, [active]);
  return timer?.id === id ? timer.elapsed : base;
}

/** 回答の照合に使う期限は変えず、窓を開いた時点の残り時間から減らす。 */
export function useRemaining(
  backend: Pick<Backend, "getRecordingCheckRemaining">,
  question: { noteId: string; deadline: number } | null,
) {
  const [remaining, setRemaining] = useState<number | null>(null);
  const noteId = question?.noteId;
  const deadline = question?.deadline;
  useLayoutEffect(() => {
    setRemaining(null);
    if (noteId === undefined || deadline === undefined) return;
    let active = true;
    let interval: ReturnType<typeof setInterval> | undefined;
    void backend.getRecordingCheckRemaining(noteId, deadline).then((initial) => {
      if (!active || initial === null) return;
      let last = Date.now();
      let left = initial;
      setRemaining(left);
      interval = setInterval(() => {
        const now = Date.now();
        left = Math.max(0, left - Math.max(0, now - last));
        last = now;
        setRemaining(left);
      }, 500);
    }).catch(() => {
      // 時間を取得できなくても、確認への回答は受け付ける。
    });
    return () => {
      active = false;
      clearInterval(interval);
    };
  }, [backend, noteId, deadline]);
  return remaining;
}
