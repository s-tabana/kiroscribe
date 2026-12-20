import { useContext, useEffectEvent, useLayoutEffect, useState } from "react";
import { BackendContext, type Backend } from "../lib/backend";
import { elapsedMs } from "../lib/elapsed";
import type { RecordingStatus } from "../lib/types";

interface Timer {
  id: string | null;
  since: number | null;
  last: number;
  elapsed: number;
  origin: number;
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
      if (same && !snapshot) {
        // 起点の再通知が計測済みの時間より古い場合は、同じ録音の表示を維持する。
        if (since !== null || previous.elapsed > previous.last - previous.origin) {
          elapsed = Math.max(elapsed, previous.elapsed);
        }
      }
      return { id: state === "finishing" ? null : id, since, last, elapsed, origin };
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
    let request = 0;
    const interval = setInterval(() => {
      const current = ++request;
      void backend.getRecordingStatus().then((value) => {
        if (request === current && value.noteId === id && value.state === "recording") update(true, value);
      }).catch(() => { /* 次の同期まで画面の計測を続ける。 */ });
    }, 5_000);
    return () => { request++; clearInterval(interval); };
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
    let request = 0;
    let interval: ReturnType<typeof setInterval> | undefined;
    let end = 0;
    const sync = () => {
      const current = ++request;
      void backend.getRecordingCheckRemaining(noteId, deadline).then((left) => {
        if (current !== request) return;
        if (left === null) {
          clearInterval(interval);
          setRemaining(null);
          return;
        }
        end = performance.now() + left;
        setRemaining(left);
        let ticks = 0;
        interval ??= setInterval(() => {
          setRemaining(Math.max(0, end - performance.now()));
          if (++ticks % 10 === 0) sync();
        }, 500);
      }).catch(() => {
        // 時間を取得できなくても、確認への回答は受け付ける。
      });
    };
    sync();
    return () => {
      request++;
      clearInterval(interval);
    };
  }, [backend, noteId, deadline]);
  return remaining;
}
