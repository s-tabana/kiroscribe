import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import type { CompanionBadge, Segment, Speaker, TranscriptBreak } from "../lib/types";
import { TranscriptList, roundLabel } from "./TranscriptPanel";

const BASE_TIME = new Date(2026, 0, 10, 14, 0).getTime();
const EMPTY_BADGES: ReadonlyMap<number, CompanionBadge> = new Map();

function makeSegment(id: number, offsetMs: number, speaker: Speaker = "me", text = `発話 ${id}`): Segment {
  return {
    id,
    noteId: "note-1",
    speaker,
    startedAt: BASE_TIME + offsetMs,
    endedAt: BASE_TIME + offsetMs + 2_000,
    text,
  };
}

function makeBreak(id: number, round: number, offsetMs: number): TranscriptBreak {
  return {
    id,
    noteId: "note-1",
    round,
    startedAt: BASE_TIME + offsetMs,
  };
}

function setListMetrics(list: HTMLDivElement, clientHeight: number, scrollHeight: number) {
  Object.defineProperties(list, {
    clientHeight: { value: clientHeight, configurable: true, writable: true },
    scrollHeight: { value: scrollHeight, configurable: true, writable: true },
  });
}

function renderList(props: {
  segments: Segment[];
  breaks?: TranscriptBreak[];
  live?: boolean;
  sources?: Speaker[];
  badges?: ReadonlyMap<number, CompanionBadge>;
  selectedResult?: number | null;
}) {
  const element = (next = props) => (
    <TranscriptList
      segments={next.segments}
      breaks={next.breaks ?? []}
      live={next.live ?? true}
      sources={next.sources ?? ["me", "them"]}
      badges={next.badges ?? EMPTY_BADGES}
      selectedResult={next.selectedResult ?? null}
      onSelectResult={vi.fn()}
    />
  );
  const rendered = render(element());
  const list = rendered.container.querySelector(".transcript-list") as HTMLDivElement;
  return {
    list,
    rerenderProps: (next: typeof props) => rendered.rerender(element(next)),
    unmount: rendered.unmount,
  };
}

describe("TranscriptList の自動スクロール", () => {
  it("[TRN-019][TRN-024] 末尾を見ているときに録音再開の見出しだけが追加されても、末尾までスクロールする", () => {
    const segments = [makeSegment(1, 0, "them", "最初の発言"), makeSegment(2, 10_000, "me", "次の発言")];
    const secondBreak = makeBreak(10, 2, 120_000);
    const thirdBreak = makeBreak(11, 3, 240_000);
    const { list, rerenderProps } = renderList({ segments, breaks: [], live: true });

    // 表示領域 400px・内容 1,000px の末尾（距離 0px）から始める
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 600;
    fireEvent.scroll(list);

    // 発言は増えず、録音再開の見出しだけが追加されて内容が 1,100px になる
    setListMetrics(list, 400, 1_100);
    rerenderProps({ segments, breaks: [secondBreak], live: true });

    expect(screen.getByRole("heading", { name: roundLabel(2, secondBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_100);

    // 末尾からちょうど 48px の位置にいる場合も、見出しの追加で末尾へ追従する
    list.scrollTop = 652;
    fireEvent.scroll(list);
    setListMetrics(list, 400, 1_200);
    rerenderProps({ segments, breaks: [secondBreak, thirdBreak], live: true });

    expect(screen.getByRole("heading", { name: roundLabel(3, thirdBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_200);
  });

  it("[TRN-019][TRN-024] 上の発言を読んでいるときは、録音再開の見出しが追加されてもスクロール位置を変えない", () => {
    const segments = [makeSegment(1, 0, "them", "最初の発言"), makeSegment(2, 10_000, "me", "次の発言")];
    const secondBreak = makeBreak(10, 2, 120_000);
    const thirdBreak = makeBreak(11, 3, 240_000);
    const { list, rerenderProps } = renderList({ segments, breaks: [], live: true });

    // 上の発言を読んでいる位置（末尾まで 480px）
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 120;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_100);
    rerenderProps({ segments, breaks: [secondBreak], live: true });

    expect(screen.getByRole("heading", { name: roundLabel(2, secondBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(120);

    // 末尾から 49px（しきい値 48px 超）の位置でも動かさない
    list.scrollTop = 651;
    fireEvent.scroll(list);
    setListMetrics(list, 400, 1_200);
    rerenderProps({ segments, breaks: [secondBreak, thirdBreak], live: true });

    expect(screen.getByRole("heading", { name: roundLabel(3, thirdBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(651);
  });

  it("[TRN-019][TRN-024] 先に区切りが届いたあとで録音中になった場合も見出しの出現に合わせて末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
    const trailingBreak = makeBreak(20, 3, 300_000);

    const { list, rerenderProps } = renderList({ segments, breaks: [trailingBreak], live: false });
    expect(screen.queryByRole("heading", { name: roundLabel(3, trailingBreak.startedAt) })).not.toBeInTheDocument();
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 600;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_100);
    rerenderProps({ segments, breaks: [trailingBreak], live: true });
    expect(screen.getByRole("heading", { name: roundLabel(3, trailingBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_100);
  });

  it("[TRN-019][TRN-024] 保存済みの発話の後に区切りが遅れて読み込まれた場合も末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
    const middleBreak = makeBreak(15, 2, 120_000);

    const { list, rerenderProps } = renderList({ segments, breaks: [], live: false });
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 600;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_080);
    rerenderProps({ segments, breaks: [middleBreak], live: false });
    expect(screen.getByRole("heading", { name: roundLabel(2, middleBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_080);
  });

  it("[TRN-019][REC-018][REC-041] 相手の声を取り込んでいない注記が下部に追加されたときも、末尾を見ている場合だけ末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "me", "最初の発言"), makeSegment(2, 10_000, "me", "次の発言")];
    const { list, rerenderProps } = renderList({ segments, live: true, sources: ["me", "them"] });

    setListMetrics(list, 400, 1_000);
    list.scrollTop = 600;
    fireEvent.scroll(list);

    // 下部に注記が出て一覧の表示領域が縮んだ場合、末尾へ追従する
    setListMetrics(list, 360, 1_000);
    rerenderProps({ segments, live: true, sources: ["me"] });
    expect(screen.getByText("相手の声は取り込んでいません（マイクのみ）")).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_000);

    // 上の発言を読んでいるときは、注記の出現でも位置を動かさない
    rerenderProps({ segments, live: true, sources: ["me", "them"] });
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 120;
    fireEvent.scroll(list);

    setListMetrics(list, 360, 1_000);
    rerenderProps({ segments, live: true, sources: ["me"] });
    expect(list.scrollTop).toBe(120);
  });

  it("[TRN-019][CMP-024] 表示する行が変わらない再描画では、末尾の近くを見ていてもスクロール位置を動かさない", () => {
    const segments = [makeSegment(1, 0, "them", "手順はどこですか？"), makeSegment(2, 10_000, "me", "確認します")];
    const foundBadge: CompanionBadge = {
      segmentId: 1,
      state: "found",
      result: {
        segmentId: 1,
        source: "folder",
        title: "運用手順書",
        location: "共有\\運用手順書.txt",
        part: null,
        excerpt: "手順の概要",
        passage: "手順の概要",
        clues: ["手順"],
        utterance: "手順はどこですか？",
      },
    };
    const { list, rerenderProps } = renderList({
      segments,
      badges: new Map([[1, foundBadge]]),
      selectedResult: null,
    });

    // 末尾から 30px（自動追従のしきい値内）で止まっている
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 570;
    fireEvent.scroll(list);

    // 選択状態や参照だけの更新（表示する行の変化なし）ではスクロール位置を維持する
    rerenderProps({
      segments,
      badges: new Map([[1, foundBadge]]),
      selectedResult: 1,
    });
    expect(list.scrollTop).toBe(570);
  });

  it("[TRN-019][TRN-024] 画面上で録音を再開して見出しだけが追加されたときも、末尾を見ている場合だけ追従する", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({ seed: true, confirm: () => true });
    await backend.setApiKey("openai", "sk-test");
    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await screen.findByDisplayValue("プロダクト定例");
    const noteId = (await backend.listNotes())[0].id;

    // 1 回目の録音で発言を 1 件追加してから停止する
    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await screen.findByRole("timer");
    act(() => {
      backend.emitSegment(noteId, "them", "1回目の録音の発言");
    });
    await user.click(screen.getByRole("button", { name: "停止" }));
    await screen.findByRole("button", { name: "録音を再開" });

    const panel = screen.getByRole("complementary", { name: "文字起こし" });
    const list = panel.querySelector(".transcript-list") as HTMLDivElement;

    // 末尾を見ている状態で録音を再開すると、見出しの追加に合わせて末尾へスクロールする
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 600;
    fireEvent.scroll(list);
    setListMetrics(list, 400, 1_100);
    await user.click(screen.getByRole("button", { name: "録音を再開" }));
    expect(await within(panel).findByRole("heading", { name: /^2回目の録音（/ })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_100);

    // 何も話さずに停止し、上の発言を読んでいる状態で再開してもスクロール位置は動かない
    await user.click(screen.getByRole("button", { name: "停止" }));
    await screen.findByRole("button", { name: "録音を再開" });
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 120;
    fireEvent.scroll(list);
    setListMetrics(list, 400, 1_100);
    await user.click(screen.getByRole("button", { name: "録音を再開" }));
    expect(await within(panel).findByRole("heading", { name: /^2回目の録音（/ })).toBeInTheDocument();
    expect(list.scrollTop).toBe(120);
  });

  it("[TRN-019][TRN-024] 表示領域が縮んで末尾から48pxを超えた後に保存済みの見出しが届いても、スクロール位置を変えない", () => {
    const callbacks: ResizeObserverCallback[] = [];
    const observe = vi.fn();
    const disconnect = vi.fn();
    class StubResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        callbacks.push(cb);
      }
      observe = observe;
      unobserve = vi.fn();
      disconnect = disconnect;
    }
    vi.stubGlobal("ResizeObserver", StubResizeObserver);
    try {
      const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
      const savedBreak = makeBreak(15, 2, 120_000);
      const thirdBreak = makeBreak(16, 3, 300_000);
      const { list, rerenderProps, unmount } = renderList({ segments, breaks: [], live: false });

      expect(observe).toHaveBeenCalledWith(list);

      // 末尾（距離 0px）にいる状態から、表示領域を縮めて末尾まで 200px にする
      setListMetrics(list, 400, 1_000);
      list.scrollTop = 600;
      fireEvent.scroll(list);

      setListMetrics(list, 200, 1_000);
      act(() => {
        for (const cb of callbacks) cb([], {} as ResizeObserver);
      });
      expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(200);

      // 縮小後に保存済みの区切りが届いても、現在の表示位置を維持する
      setListMetrics(list, 200, 1_080);
      rerenderProps({ segments, breaks: [savedBreak], live: false });
      expect(screen.getByRole("heading", { name: roundLabel(2, savedBreak.startedAt) })).toBeInTheDocument();
      expect(list.scrollTop).toBe(600);

      // 表示領域が広がって再び末尾（距離 0px）に入れば、次の見出し追加で末尾へ追従する
      setListMetrics(list, 480, 1_080);
      act(() => {
        for (const cb of callbacks) cb([], {} as ResizeObserver);
      });
      setListMetrics(list, 480, 1_160);
      rerenderProps({ segments, breaks: [savedBreak, thirdBreak], live: true });
      expect(screen.getByRole("heading", { name: roundLabel(3, thirdBreak.startedAt) })).toBeInTheDocument();
      expect(list.scrollTop).toBe(1_160);

      unmount();
      expect(disconnect).toHaveBeenCalledTimes(1);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("[TRN-019][TRN-024] 画面上で発言30件を表示後にウィンドウを縮め、遅れて保存済みの区切りが届いても位置を保つ", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({ seed: true, confirm: () => true });
    const noteId = (await backend.listNotes())[0].id;
    const savedSegments = Array.from({ length: 30 }, (_, index) => ({
      ...makeSegment(index + 1, index * 10_000, index % 2 === 0 ? "me" : "them", `会議の発言 ${index}`),
      noteId,
    }));
    const savedBreak = { ...makeBreak(1, 2, 145_000), noteId };
    vi.spyOn(backend, "listSegments").mockResolvedValue(savedSegments);
    let resolveBreaks!: (breaks: TranscriptBreak[]) => void;
    vi.spyOn(backend, "listTranscriptBreaks").mockImplementation(
      () => new Promise<TranscriptBreak[]>((resolve) => {
        resolveBreaks = resolve;
      }),
    );

    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await screen.findByDisplayValue("プロダクト定例");
    await user.click(screen.getByTitle("文字起こしを表示"));
    await screen.findByText("会議の発言 29");

    const panel = screen.getByRole("complementary", { name: "文字起こし" });
    const list = panel.querySelector(".transcript-list") as HTMLDivElement;

    // 末尾（距離 0px）からウィンドウの高さを縮め、末尾まで 200px にする
    setListMetrics(list, 773, 2_266);
    list.scrollTop = 1_493;
    fireEvent.scroll(list);

    setListMetrics(list, 573, 2_266);
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(200);

    // 遅れて保存済みの区切り 1 件が届いても、上の発言を読む位置を維持する
    setListMetrics(list, 573, 2_302);
    await act(async () => {
      resolveBreaks([savedBreak]);
    });
    expect(await within(panel).findByRole("heading", { name: roundLabel(2, savedBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_493);
  });

  it("[TRN-019][TRN-024] 発言せずに録音停止して見出しが消えた後に末尾付近へ戻った場合は、次の録音再開で末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
    const secondBreak = makeBreak(10, 2, 300_000);
    const thirdBreak = makeBreak(11, 2, 400_000);
    const { list, rerenderProps } = renderList({ segments, breaks: [secondBreak], live: true });

    // 末尾から 60px（48px 超）の位置で停止し、見出しが消えて距離が 24px になる
    setListMetrics(list, 400, 1_036);
    list.scrollTop = 576;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_000);
    rerenderProps({ segments, breaks: [], live: false });
    expect(list.querySelector("h3")).toBeNull();
    expect(list.scrollTop).toBe(576);
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(24);

    // スクロールせずに録音を再開すると、見出し追加に合わせて末尾へ追従する
    setListMetrics(list, 400, 1_036);
    rerenderProps({ segments, breaks: [thirdBreak], live: true });
    expect(screen.getByRole("heading", { name: roundLabel(2, thirdBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_036);

    // 停止後も末尾から 49px（48px 超）離れている場合は、再開時に動かさない
    setListMetrics(list, 400, 1_036);
    list.scrollTop = 551;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_000);
    rerenderProps({ segments, breaks: [], live: false });
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(49);

    setListMetrics(list, 400, 1_036);
    rerenderProps({ segments, breaks: [makeBreak(12, 2, 500_000)], live: true });
    expect(list.scrollTop).toBe(551);
  });

  it("[TRN-019][TRN-024] 画面上で発言せずに録音停止して見出しが消えた後、スクロールせずに再開すると末尾へ追従する", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({ seed: true, confirm: () => true });
    await backend.setApiKey("openai", "sk-test");
    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await screen.findByDisplayValue("プロダクト定例");
    const noteId = (await backend.listNotes())[0].id;

    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await screen.findByRole("timer");
    act(() => {
      backend.emitSegment(noteId, "them", "1回目の録音の発言");
    });
    await user.click(screen.getByRole("button", { name: "停止" }));
    await screen.findByRole("button", { name: "録音を再開" });
    await user.click(screen.getByRole("button", { name: "録音を再開" }));

    const panel = screen.getByRole("complementary", { name: "文字起こし" });
    expect(await within(panel).findByRole("heading", { name: /^2回目の録音（/ })).toBeInTheDocument();
    const list = panel.querySelector(".transcript-list") as HTMLDivElement;

    // 2 回目の見出し表示中に末尾から 60px の位置で停止すると、見出しが消えて距離が 24px になる
    setListMetrics(list, 773, 2_302);
    list.scrollTop = 1_469;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_266);
    await user.click(screen.getByRole("button", { name: "停止" }));
    await screen.findByRole("button", { name: "録音を再開" });
    expect(within(panel).queryByRole("heading", { name: /^2回目の録音（/ })).not.toBeInTheDocument();
    expect(list.scrollTop).toBe(1_469);

    // そのまま再開すると、新しい見出しの追加に合わせて末尾へ追従する
    setListMetrics(list, 773, 2_302);
    await user.click(screen.getByRole("button", { name: "録音を再開" }));
    expect(await within(panel).findByRole("heading", { name: /^2回目の録音（/ })).toBeInTheDocument();
    expect(list.scrollTop).toBe(2_302);
  });

  it("[TRN-019][REC-018] マイクのみの録音停止で下部注記が消えて末尾付近に戻った場合は、次の録音再開で末尾へ追従する", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({
      seed: true,
      confirm: () => true,
      settings: { captureSystemAudio: false },
    });
    await backend.setApiKey("openai", "sk-test");
    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await screen.findByDisplayValue("プロダクト定例");
    const noteId = (await backend.listNotes())[0].id;

    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await screen.findByRole("timer");
    act(() => {
      backend.emitSegment(noteId, "me", "マイクのみの発言");
    });

    const panel = screen.getByRole("complementary", { name: "文字起こし" });
    expect(within(panel).getByText("相手の声は取り込んでいません（マイクのみ）")).toBeInTheDocument();
    const list = panel.querySelector(".transcript-list") as HTMLDivElement;

    // マイクのみ注記の表示中に末尾から 60px の位置で停止すると、注記が消えて距離が 21px になる
    setListMetrics(list, 734, 1_662);
    list.scrollTop = 868;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 1_662);
    await user.click(screen.getByRole("button", { name: "停止" }));
    await screen.findByRole("button", { name: "録音を再開" });
    expect(within(panel).queryByText("相手の声は取り込んでいません（マイクのみ）")).not.toBeInTheDocument();
    expect(list.scrollTop).toBe(868);

    // そのまま再開すると、注記と見出しの追加前の判定で末尾へ追従する
    setListMetrics(list, 734, 1_698);
    await user.click(screen.getByRole("button", { name: "録音を再開" }));
    expect(await within(panel).findByRole("heading", { name: /^2回目の録音（/ })).toBeInTheDocument();
    expect(within(panel).getByText("相手の声は取り込んでいません（マイクのみ）")).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_698);
  });

  it("[TRN-019][TRN-024] 録音開始前に表示されない区切りだけが先に届いた時点では、末尾から30pxの位置を保つ", () => {
    const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
    const trailingBreak = makeBreak(20, 3, 300_000);
    const { list, rerenderProps } = renderList({ segments, breaks: [], live: false });

    setListMetrics(list, 400, 1_000);
    list.scrollTop = 570;
    fireEvent.scroll(list);

    // 録音開始前に区切りだけが届いても、見出しは表示されずスクロール位置を保つ
    rerenderProps({ segments, breaks: [trailingBreak], live: false });
    expect(list.querySelector("h3")).toBeNull();
    expect(list.scrollTop).toBe(570);

    // 録音中になって見出しが表示された時点で末尾へ追従する
    setListMetrics(list, 400, 1_100);
    rerenderProps({ segments, breaks: [trailingBreak], live: true });
    expect(screen.getByRole("heading", { name: roundLabel(3, trailingBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_100);
  });

  it("[TRN-019][CMP-024] 末尾付近で同じ発言のバッジが検索中から検索結果や該当なしに変わると、末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "them", "前の発言"), makeSegment(2, 10_000, "me", "資料を探します")];
    const searchingBadge: CompanionBadge = {
      segmentId: 2,
      state: "searching",
      target: "会議の資料",
    };
    const foundBadge: CompanionBadge = {
      segmentId: 2,
      state: "found",
      result: {
        segmentId: 2,
        source: "folder",
        title: "会議資料.pdf",
        location: "共有\\会議資料.pdf",
        part: null,
        excerpt: "資料の抜粋",
        passage: "資料の抜粋",
        clues: ["資料"],
        utterance: "資料を探します",
      },
    };
    const notFoundBadge: CompanionBadge = {
      segmentId: 2,
      state: "notFound",
      target: "会議の資料",
    };
    const { list, rerenderProps } = renderList({
      segments,
      badges: new Map([[2, searchingBadge]]),
    });

    // 検索中から検索結果へ変わったときに末尾へ追従する
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 570;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_040);
    rerenderProps({ segments, badges: new Map([[2, foundBadge]]) });
    expect(screen.getByRole("button", { name: /会議資料\.pdf/ })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_040);

    // 検索中から見つからない表示へ変わったときも末尾へ追従する
    rerenderProps({ segments, badges: new Map([[2, searchingBadge]]) });
    setListMetrics(list, 400, 1_000);
    list.scrollTop = 570;
    fireEvent.scroll(list);

    rerenderProps({ segments, badges: new Map([[2, notFoundBadge]]) });
    expect(screen.getByText("見つかりませんでした：会議の資料")).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_000);
  });

  it("[TRN-019][TRN-018] 末尾付近で同じ話者の発言が続き、まとまりの数が変わらなくても末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "them", "最初の質問"), makeSegment(2, 10_000, "me", "回答の前半")];
    const { list, rerenderProps } = renderList({ segments });

    setListMetrics(list, 400, 1_000);
    list.scrollTop = 570;
    fireEvent.scroll(list);

    setListMetrics(list, 400, 1_030);
    rerenderProps({ segments: [...segments, makeSegment(3, 20_000, "me", "回答の後半")] });
    expect(list.querySelectorAll(".utterance")).toHaveLength(2);
    expect(list.scrollTop).toBe(1_030);
  });

  it("[TRN-019][TRN-024][CMP-024] 資料を開いて末尾から48pxを超えた後に保存済みの見出しが届いても、スクロール位置を変えない", () => {
    const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
    const title = "チーム会議の議題と詳細資料.pdf";
    const badges = new Map<number, CompanionBadge>([[1, {
      segmentId: 1,
      state: "found",
      result: {
        segmentId: 1,
        source: "folder",
        title,
        location: title,
        part: null,
        excerpt: null,
        passage: null,
        clues: [],
        utterance: "1回目の発言",
      },
    }]]);
    const props = { segments, badges, live: false };
    const { list, rerenderProps } = renderList(props);

    // 末尾から 40px の位置で資料を開き、折り返しで内容が高くなって距離が 62px になる
    setListMetrics(list, 773, 2_316);
    list.scrollTop = 1_503;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_338);
    rerenderProps({ ...props, selectedResult: 1 });
    expect(list.scrollTop).toBe(1_503);
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(62);

    // その後に保存済みの見出しが届いても、上の発言を読む位置を維持する
    setListMetrics(list, 773, 2_374);
    rerenderProps({ ...props, selectedResult: 1, breaks: [makeBreak(1, 2, 120_000)] });
    expect(screen.getByRole("heading", { name: roundLabel(2, BASE_TIME + 120_000) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_503);
  });

  it("[TRN-019][TRN-024][CMP-024] 資料を閉じて末尾から48px以内に戻った後、スクロールせずに録音を再開すると末尾へ追従する", () => {
    const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
    const title = "チーム会議の議題と詳細資料.pdf";
    const badges = new Map<number, CompanionBadge>([[1, {
      segmentId: 1,
      state: "found",
      result: {
        segmentId: 1,
        source: "folder",
        title,
        location: title,
        part: null,
        excerpt: null,
        passage: null,
        clues: [],
        utterance: "1回目の発言",
      },
    }]]);
    const props = { segments, badges, live: false };
    const { list, rerenderProps } = renderList({ ...props, selectedResult: 1 });

    // 資料を開いた状態で末尾から 60px の位置に合わせ、閉じて距離が 38px になる
    setListMetrics(list, 773, 2_338);
    list.scrollTop = 1_505;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_316);
    rerenderProps({ ...props, selectedResult: null });
    expect(list.scrollTop).toBe(1_505);
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(38);

    // スクロールせずに録音を再開すると、見出しの追加に合わせて末尾へ追従する
    const resumedBreak = makeBreak(1, 2, 300_000);
    setListMetrics(list, 773, 2_352);
    rerenderProps({ ...props, selectedResult: null, live: true, breaks: [resumedBreak] });
    expect(screen.getByRole("heading", { name: roundLabel(2, resumedBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(2_352);

    // 資料を閉じても末尾から 49px（48px 超）離れている場合は、再開時に動かさない
    rerenderProps({ ...props, selectedResult: 1, live: false, breaks: [] });
    setListMetrics(list, 773, 2_338);
    list.scrollTop = 1_494;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_316);
    rerenderProps({ ...props, selectedResult: null, live: false, breaks: [] });
    expect(list.scrollTop).toBe(1_494);
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(49);

    setListMetrics(list, 773, 2_352);
    rerenderProps({ ...props, selectedResult: null, live: true, breaks: [makeBreak(2, 2, 360_000)] });
    expect(list.scrollTop).toBe(1_494);
  });

  it("[TRN-019][TRN-024] 再描画を伴わず内容要素の高さが変わった場合も、ResizeObserver で追従可否を測り直す", () => {
    const observers: Array<{ cb: ResizeObserverCallback; targets: Set<Element> }> = [];
    const observe = vi.fn();
    const disconnect = vi.fn();
    class StubResizeObserver {
      private entry: { cb: ResizeObserverCallback; targets: Set<Element> };
      constructor(cb: ResizeObserverCallback) {
        this.entry = { cb, targets: new Set<Element>() };
        observers.push(this.entry);
      }
      observe = (target: Element) => {
        this.entry.targets.add(target);
        observe(target);
      };
      unobserve = vi.fn((target: Element) => {
        this.entry.targets.delete(target);
      });
      disconnect = () => {
        this.entry.targets.clear();
        disconnect();
      };
    }
    const notifyResize = (target: Element) => {
      act(() => {
        for (const item of observers) {
          if (item.targets.has(target)) item.cb([], {} as ResizeObserver);
        }
      });
    };
    vi.stubGlobal("ResizeObserver", StubResizeObserver);
    try {
      const segments = [makeSegment(1, 0, "them", "1回目の発言"), makeSegment(2, 180_000, "me", "2回目の発言")];
      const savedBreak = makeBreak(15, 2, 120_000);
      const resumedBreak = makeBreak(16, 3, 300_000);
      const { list, rerenderProps, unmount } = renderList({ segments, breaks: [], live: false });
      const content = list.firstElementChild;

      expect(content).not.toBeNull();
      expect(observe).toHaveBeenCalledWith(list);
      expect(observe).toHaveBeenCalledWith(content);

      // 末尾から 40px の位置から内容だけが高くなって距離 62px になると、見出し到着時に移動しない
      setListMetrics(list, 400, 1_000);
      list.scrollTop = 560;
      fireEvent.scroll(list);

      setListMetrics(list, 400, 1_022);
      notifyResize(content!);
      expect(list.scrollTop).toBe(560);

      setListMetrics(list, 400, 1_060);
      rerenderProps({ segments, breaks: [savedBreak], live: false });
      expect(screen.getByRole("heading", { name: roundLabel(2, savedBreak.startedAt) })).toBeInTheDocument();
      expect(list.scrollTop).toBe(560);

      // 内容だけが短くなって距離 38px に戻ると、次の再開見出しで末尾へ追従する
      setListMetrics(list, 400, 998);
      notifyResize(content!);
      expect(list.scrollTop).toBe(560);

      setListMetrics(list, 400, 1_040);
      rerenderProps({ segments, breaks: [savedBreak, resumedBreak], live: true });
      expect(screen.getByRole("heading", { name: roundLabel(3, resumedBreak.startedAt) })).toBeInTheDocument();
      expect(list.scrollTop).toBe(1_040);

      unmount();
      expect(disconnect).toHaveBeenCalledTimes(1);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("[TRN-019][TRN-024][CMP-024] 画面上で資料を開いて末尾から離れた後、遅れて保存済みの区切りが届いても位置を保つ", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({ seed: true, confirm: () => true });
    const noteId = (await backend.listNotes())[0].id;
    const savedSegments = Array.from({ length: 30 }, (_, index) => ({
      ...makeSegment(index + 1, index * 10_000, index % 2 === 0 ? "me" : "them", `会議の発言 ${index}`),
      noteId,
    }));
    const savedBreak = { ...makeBreak(1, 2, 145_000), noteId };
    const title = "チーム会議の議題と詳細資料.pdf";
    const target = savedSegments[27];
    vi.spyOn(backend, "listSegments").mockResolvedValue(savedSegments);
    vi.spyOn(backend, "getCompanionState").mockResolvedValue({
      live: null,
      results: [{
        segmentId: target.id,
        source: "folder",
        title,
        location: title,
        part: null,
        excerpt: null,
        passage: null,
        clues: [],
        utterance: target.text,
      }],
    });
    let resolveBreaks!: (breaks: TranscriptBreak[]) => void;
    vi.spyOn(backend, "listTranscriptBreaks").mockImplementation(
      () => new Promise<TranscriptBreak[]>((resolve) => {
        resolveBreaks = resolve;
      }),
    );

    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await screen.findByDisplayValue("プロダクト定例");
    await user.click(screen.getByTitle("文字起こしを表示"));
    await screen.findByText("会議の発言 29");

    const panel = screen.getByRole("complementary", { name: "文字起こし" });
    const list = panel.querySelector(".transcript-list") as HTMLDivElement;
    const badge = await within(panel).findByRole("button", { name: new RegExp(title) });

    // 末尾から 40px の位置で資料を開き、バッジの折り返しで距離が 62px になる
    setListMetrics(list, 773, 2_316);
    list.scrollTop = 1_503;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_338);
    await user.click(badge);
    expect(await screen.findByRole("button", { name: "ノートに戻る" })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_503);

    // 遅れて保存済みの区切りが届いても、上の発言を読む位置を維持する
    setListMetrics(list, 773, 2_374);
    await act(async () => {
      resolveBreaks([savedBreak]);
    });
    expect(await within(panel).findByRole("heading", { name: roundLabel(2, savedBreak.startedAt) })).toBeInTheDocument();
    expect(list.scrollTop).toBe(1_503);
  });

  it("[TRN-019][TRN-024][CMP-024] 画面上で資料を閉じて末尾付近に戻った後、スクロールせずに録音を再開すると末尾へ追従する", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({ seed: true, confirm: () => true });
    await backend.setApiKey("openai", "sk-test");
    const noteId = (await backend.listNotes())[0].id;
    const savedSegments = Array.from({ length: 30 }, (_, index) => ({
      ...backend.emitSegment(noteId, index % 2 === 0 ? "me" : "them", `会議の発言 ${index}`),
      startedAt: BASE_TIME + index * 10_000,
      endedAt: BASE_TIME + index * 10_000 + 2_000,
    }));
    const title = "チーム会議の議題と詳細資料.pdf";
    const target = savedSegments[27];
    vi.spyOn(backend, "listSegments").mockResolvedValue(savedSegments);
    vi.spyOn(backend, "getCompanionState").mockResolvedValue({
      live: null,
      results: [{
        segmentId: target.id,
        source: "folder",
        title,
        location: title,
        part: null,
        excerpt: null,
        passage: null,
        clues: [],
        utterance: target.text,
      }],
    });

    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await screen.findByDisplayValue("プロダクト定例");
    await user.click(screen.getByTitle("文字起こしを表示"));
    await screen.findByText("会議の発言 29");

    const panel = screen.getByRole("complementary", { name: "文字起こし" });
    const list = panel.querySelector(".transcript-list") as HTMLDivElement;
    const badge = await within(panel).findByRole("button", { name: new RegExp(title) });

    // 資料の詳細を開いた状態で末尾から 60px に合わせ、「ノートに戻る」で距離が 38px になる
    await user.click(badge);
    const backButton = await screen.findByRole("button", { name: "ノートに戻る" });
    setListMetrics(list, 773, 2_338);
    list.scrollTop = 1_505;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_316);
    await user.click(backButton);
    expect(screen.queryByRole("button", { name: "ノートに戻る" })).not.toBeInTheDocument();
    expect(list.scrollTop).toBe(1_505);

    // スクロールせずに録音を再開すると、見出しの追加に合わせて末尾へ追従する
    setListMetrics(list, 773, 2_352);
    await user.click(screen.getByRole("button", { name: "録音を再開" }));
    expect(await within(panel).findByRole("heading", { name: /^2回目の録音（/ })).toBeInTheDocument();
    expect(list.scrollTop).toBe(2_352);
  });
});

describe("録音停止で表示が減るときのスクロール位置", () => {
  const segments = [makeSegment(1, 0), makeSegment(2, 10_000, "me", "会議の資料はどこですか？")];
  const heading = makeBreak(3, 2, 120_000);

  it("[TRN-019][CMP-024][REC-018] バッジと注記が順に消えても位置を保ち、次の録音再開で末尾へ追従する", () => {
    const badges = new Map<number, CompanionBadge>([[2, { segmentId: 2, state: "notFound", target: "会議の資料" }]]);
    const { list, rerenderProps } = renderList({ segments, badges, live: true, sources: ["me"] });
    setListMetrics(list, 734, 1_712);
    list.scrollTop = 880;
    fireEvent.scroll(list);

    setListMetrics(list, 734, 1_662);
    rerenderProps({ segments, live: true, sources: ["me"] });
    expect(list.scrollTop).toBe(880);
    expect(list.scrollHeight - list.scrollTop - list.clientHeight).toBe(48);

    setListMetrics(list, 773, 1_662);
    rerenderProps({ segments, live: false, sources: [] });
    expect(list.scrollTop).toBe(880);

    setListMetrics(list, 734, 1_698);
    rerenderProps({ segments, live: true, sources: ["me"], breaks: [heading] });
    expect(list.scrollTop).toBe(1_698);
  });

  it("[TRN-019][TRN-024] 末尾から48pxで発言のない回の見出しだけが消えても位置を保つ", () => {
    const { list, rerenderProps } = renderList({ segments, live: true, breaks: [heading] });
    setListMetrics(list, 773, 2_302);
    list.scrollTop = 1_481;
    fireEvent.scroll(list);

    setListMetrics(list, 773, 2_266);
    rerenderProps({ segments, live: false, breaks: [heading] });
    expect(list.querySelector("h3")).toBeNull();
    expect(list.scrollTop).toBe(1_481);
  });
});
