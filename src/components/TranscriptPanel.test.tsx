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

  it("[TRN-019][REC-018] 相手の声を取り込んでいない注記が下部に追加されたときも、末尾を見ている場合だけ末尾へ追従する", () => {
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
});
