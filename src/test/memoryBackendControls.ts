import type { StreamContext, UpdateDownloadContext } from "../lib/memoryBackend";

interface ActiveStream {
  text: string;
  offset: number;
  emit: (delta: string) => void;
  resolve: () => void;
}

/** 応答の全文を setTimeout を挟まず一度に配信して完了する */
export async function immediateStream({ text, emit }: StreamContext): Promise<void> {
  emit(text);
}

/** AI 応答の進み具合を、時刻に依存せずテストから段階ごとに進める */
export function createStreamController() {
  let active: ActiveStream | null = null;

  const current = (): ActiveStream => {
    if (!active) throw new Error("進行中の AI ストリームがありません");
    return active;
  };

  const handler = (ctx: StreamContext) =>
    new Promise<void>((resolve) => {
      const entry: ActiveStream = {
        text: ctx.text,
        offset: 0,
        emit: ctx.emit,
        resolve,
      };
      active = entry;
      ctx.signal.addEventListener(
        "abort",
        () => {
          if (active === entry) active = null;
          resolve();
        },
        { once: true },
      );
    });

  return {
    handler,
    /** まだ届けていない部分の先頭から、marker の直後まで届ける */
    emitThrough(marker: string) {
      const entry = current();
      const index = entry.text.indexOf(marker, entry.offset);
      if (index === -1) throw new Error(`ストリームの残りに "${marker}" が見つかりません`);
      const end = index + marker.length;
      const chunk = entry.text.slice(entry.offset, end);
      entry.offset = end;
      entry.emit(chunk);
    },
    /** 残りの文章をすべて届けて、ストリームを終える */
    finish() {
      const entry = current();
      if (entry.offset < entry.text.length) {
        const rest = entry.text.slice(entry.offset);
        entry.offset = entry.text.length;
        entry.emit(rest);
      }
      if (active === entry) active = null;
      entry.resolve();
    },
  };
}

interface ActiveDownload {
  totalBytes: number;
  progress: (downloadedBytes: number) => void;
  resolve: () => void;
}

/** 更新のダウンロードを setTimeout を挟まず一度で完了する */
export async function immediateUpdateDownload({ totalBytes, progress }: UpdateDownloadContext): Promise<void> {
  progress(totalBytes);
}

/** 更新のダウンロードの進み具合を、時刻に依存せずテストから段階ごとに進める */
export function createUpdateDownloadController() {
  let active: ActiveDownload | null = null;

  const current = (): ActiveDownload => {
    if (!active) throw new Error("進行中の更新のダウンロードがありません");
    return active;
  };

  const handler = (ctx: UpdateDownloadContext) =>
    new Promise<void>((resolve) => {
      active = {
        totalBytes: ctx.totalBytes,
        progress: ctx.progress,
        resolve,
      };
    });

  return {
    handler,
    /** 指定した割合（0〜100）までダウンロードが進んだことにする */
    setPercent(percent: number) {
      const entry = current();
      const clamped = Math.max(0, Math.min(100, percent));
      entry.progress(Math.min(entry.totalBytes, Math.ceil((entry.totalBytes * clamped) / 100)));
    },
    /** ダウンロードを 100% にして完了する */
    finish() {
      const entry = current();
      entry.progress(entry.totalBytes);
      if (active === entry) active = null;
      entry.resolve();
    },
  };
}
