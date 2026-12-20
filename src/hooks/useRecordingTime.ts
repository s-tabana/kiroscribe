import { useLayoutEffect, useState } from "react";
import type { RecordingStatus } from "../lib/types";

interface Timer {
  id: string | null;
  since: number | null;
  last: number;
  elapsed: number;
}

/** 表示の更新間隔ごとに、時計が進んだ分だけを加える。 */
export function useRecordingElapsed({ noteId: id, runningSince: since, elapsedMs: base }: RecordingStatus) {
  const [timer, setTimer] = useState<Timer>({ id: null, since: null, last: 0, elapsed: 0 });
  useLayoutEffect(() => {
    function update() {
      const now = Date.now();
      setTimer((previous) => {
        const same = id !== null && id === previous.id;
        // 本体の前回の計測後に画面で表示した時間も、一時停止と再開をまたいで保持する。
        const recorded = same ? Math.max(base, previous.elapsed) : base;
        if (since === null) return { id, since, last: now, elapsed: recorded };
        const continuing = same && previous.since === since;
        const delta = Math.max(0, now - (continuing ? previous.last : since));
        // 本体が時計の戻りを反映して区間の起点を更新した場合は、同じ区間を二重に数えない。
        const adjusted = same && previous.since !== null && !continuing;
        const elapsed = adjusted ? Math.max(recorded, base + delta) : recorded + delta;
        return { id, since, last: now, elapsed };
      });
    }
    update();
    if (since === null) return;
    const interval = setInterval(update, 500);
    return () => clearInterval(interval);
  }, [id, since, base]);
  return timer.id === id ? timer.elapsed : base;
}

/** 回答の照合に使う期限は変えず、表示する残り時間だけを減らす。 */
export function useRemaining(deadline: number | null) {
  const [remaining, setRemaining] = useState(0);
  useLayoutEffect(() => {
    if (deadline === null) return;
    let last = Date.now();
    let left = Math.max(0, deadline - last);
    setRemaining(left);
    const interval = setInterval(() => {
      const now = Date.now();
      left = Math.max(0, left - Math.max(0, now - last));
      last = now;
      setRemaining(left);
    }, 500);
    return () => clearInterval(interval);
  }, [deadline]);
  return remaining;
}
