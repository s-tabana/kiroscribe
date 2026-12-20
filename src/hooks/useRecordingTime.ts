import { useContext, useEffectEvent, useLayoutEffect, useState } from "react";
import { BackendContext, type Backend } from "../lib/backend";
import { elapsedMs } from "../lib/elapsed";
import type { RecordingStatus } from "../lib/types";

interface Timer {
  id: string | null;
  since: number | null;
  last: number;
  elapsed: number;
}

/** 応答を待つ間は次の要求を送らず、表示を切り替えた後の応答は破棄する。 */
function poll(sync: (current: () => boolean) => Promise<void>, immediate = true) {
  let active = true;
  let pending = false;
  const run = async () => {
    if (pending) return;
    pending = true;
    try {
      await sync(() => active);
    } catch {
      // 取得できない場合は次の同期で再試行する。
    } finally {
      pending = false;
    }
  };
  const interval = setInterval(run, 5_000);
  const first = immediate ? undefined : setTimeout(run, 500);
  if (immediate) void run();
  return () => {
    active = false;
    clearTimeout(first);
    clearInterval(interval);
  };
}

/** 本体の録音時間を基準に、画面では単調時計で次の同期までの時間を加える。 */
export function useRecordingElapsed(status: RecordingStatus, active = status.state === "recording") {
  const backend = useContext(BackendContext);
  const { noteId: id, runningSince: since, elapsedMs: base, state } = status;
  const [timer, setTimer] = useState<Timer | null>(null);
  const update = useEffectEvent((tick: boolean, snapshot?: RecordingStatus) => {
    const now = performance.now();
    const origin = tick && !snapshot ? null : now - elapsedMs(snapshot ?? status, Date.now());
    setTimer((previous) => {
      const same = previous && id !== null && id === previous.id && state !== "finishing";
      if (same && tick && !snapshot && since === previous.since) {
        const delta = since === null ? 0 : now - previous.last;
        return { ...previous, last: now, elapsed: previous.elapsed + delta };
      }
      // 表示中に録音開始を受け取った場合、通知の遅れは次の更新で反映する。
      if (origin === null) return previous;
      const last = !tick && previous && !same ? Math.max(origin + base, previous.last) : now;
      let elapsed = Math.max(base, last - origin);
      if (same && !snapshot && since !== null) {
        elapsed = Math.max(elapsed, previous.elapsed);
      }
      return { id: state === "finishing" ? null : id, since, last, elapsed };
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
  useLayoutEffect(() => {
    if (!backend || !active || since === null) return;
    // 開始直後は操作の応答を表示し、最初の表示更新で同期する。
    const age = Date.now() - since;
    return poll(async (current) => {
      for (let attempt = 0; attempt < 2; attempt++) {
        const offset = Date.now() - performance.now();
        const value = await backend.getRecordingStatus();
        if (!current() || value.noteId !== id || value.state !== "recording") return;
        if (Math.abs(Date.now() - performance.now() - offset) > 1_000) continue;
        update(true, value);
        return;
      }
    }, age < 0 || age >= 500);
  }, [backend, active, id, since, base]);
  return timer?.id === id ? timer.elapsed : base;
}

/** 回答の照合に使う期限は変えず、本体から取得した残り時間を単調時計で減らす。 */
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
    let interval: ReturnType<typeof setInterval> | undefined;
    let end = Infinity;
    const display = (now = performance.now()) => setRemaining(Math.max(0, end - now));
    const stop = poll(async (current) => {
      const started = performance.now();
      let left = await backend.getRecordingCheckRemaining(noteId, deadline);
      if (!current()) return;
      if (left !== null && end === Infinity && performance.now() - started >= 1_000) {
        left = await backend.getRecordingCheckRemaining(noteId, deadline);
        if (!current()) return;
      }
      if (left === null) {
        stop();
        clearInterval(interval);
        setRemaining(null);
        return;
      }
      const now = performance.now();
      end = Math.min(end, now + left);
      display(now);
      interval ??= setInterval(display, 500);
    });
    return () => {
      stop();
      clearInterval(interval);
    };
  }, [backend, noteId, deadline]);
  return remaining;
}
