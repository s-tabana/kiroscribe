import { useCallback, useEffect, useRef, useState } from "react";
import { errorMessage, useBackend } from "../lib/backend";
import type { ModelListView, Provider } from "../lib/types";

export interface ModelListSource {
  provider: Provider;
  /** 取得元を区別する文字列（「その他」は保存してある接続先 URL）。一覧を使わないときは null */
  source: string | null;
}

/**
 * 設定画面が使うモデルの一覧。取得元ごとに、保存してある一覧を出してから 1 回だけ取り直す。
 * `paused` の間は、新しい取得を始めない（キーや URL の保存が終わってから取るため）。
 */
export function useModelLists(sources: ModelListSource[], paused: boolean) {
  const backend = useBackend();
  const [lists, setLists] = useState<Partial<Record<Provider, { source: string; view: ModelListView; loading: boolean }>>>({});
  const requested = useRef(new Map<Provider, string>());
  /** 接続先ごとの、いちばん新しい取得の番号。古い取得の応答は表示しない */
  const latest = useRef(new Map<Provider, number>());

  const load = useCallback(
    async (provider: Provider, source: string) => {
      const ticket = (latest.current.get(provider) ?? 0) + 1;
      latest.current.set(provider, ticket);
      const show = (view: ModelListView, loading: boolean) => {
        if (latest.current.get(provider) !== ticket) return;
        setLists((current) => ({ ...current, [provider]: { source, view, loading } }));
      };
      let saved: ModelListView = { models: null, error: null };
      try {
        saved = await backend.getModelList(provider);
        show(saved, true);
      } catch {
        // 保存してある一覧を読めなくても、取り直しは行う
      }
      try {
        show(await backend.refreshModelList(provider), false);
      } catch (err) {
        show({ models: saved.models, error: errorMessage(err) }, false);
      }
    },
    [backend],
  );

  useEffect(() => {
    if (paused) return;
    for (const { provider, source } of sources) {
      if (source === null || requested.current.get(provider) === source) continue;
      requested.current.set(provider, source);
      void load(provider, source);
    }
  });

  /** キーや URL が変わったときに、持っている一覧を捨てる */
  const invalidate = useCallback((provider: Provider) => {
    requested.current.delete(provider);
    latest.current.set(provider, (latest.current.get(provider) ?? 0) + 1);
    setLists((current) => {
      const next = { ...current };
      delete next[provider];
      return next;
    });
  }, []);

  const view = (provider: Provider): ModelListView | undefined => {
    const held = lists[provider];
    const source = sources.find((candidate) => candidate.provider === provider)?.source;
    return held && held.source === source ? held.view : undefined;
  };

  /** この接続先の一覧の取得が、まだ終わっていないか。一覧を使わない接続先では false */
  const loading = (provider: Provider): boolean => {
    const held = lists[provider];
    const source = sources.find((candidate) => candidate.provider === provider)?.source;
    return source != null && !(held?.source === source && !held.loading);
  };

  return { view, loading, invalidate };
}
