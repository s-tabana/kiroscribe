import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext, type Backend } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import type { CompanionResult, CompanionWindowPayload, RecordingStatus } from "../lib/types";
import { CompanionWindow } from "./CompanionWindow";

const R1: CompanionResult = {
  segmentId: 10,
  title: "経費精算マニュアル_2026.docx",
  source: "folder",
  location: "D:\\共有資料\\経理\\経費精算マニュアル_2026.docx",
  part: null,
  excerpt: "申請は月末の 5 営業日前までに行います。経費システムの「新規申請」から申請し、領収書の画像を添付してください。上長の承認後、翌月の給与と一緒に振り込まれます。",
  passage: "経費システムの「新規申請」から申請し、領収書の画像を添付してください。",
  clues: ["経費精算", "手順"],
  utterance: "経費精算の手順を教えてください",
};

const R2: CompanionResult = {
  segmentId: 20,
  title: "経理 定例",
  source: "note",
  location: "ノート「経理 定例」 2026年11月12日（木） 10:00",
  part: null,
  excerpt: "交通費について話し合った。交通費の上限は 1 回 5,000 円とすることで合意した。超える場合は事前に申請する。",
  passage: "交通費の上限は 1 回 5,000 円とすることで合意した。",
  clues: ["交通費", "上限"],
  utterance: "交通費の上限って、前回決めましたよね",
};

const R3: CompanionResult = {
  segmentId: 30,
  title: "交通費申請の手順.pdf",
  source: "folder",
  location: "D:\\共有資料\\経理\\交通費申請の手順.pdf",
  part: null,
  excerpt: "交通費は、乗車日から 1 か月以内に申請します。経路の検索結果の画面を添付してください。",
  passage: "交通費は、乗車日から 1 か月以内に申請します。",
  clues: ["交通費", "申請"],
  utterance: "交通費の申請の手順書はどれですか",
};

function payload(overrides: Partial<CompanionWindowPayload> = {}): CompanionWindowPayload {
  return {
    noteId: "note-1",
    revision: 1,
    mode: "pill",
    hasUnreadNew: false,
    limitReached: false,
    freshSegmentId: null,
    searching: null,
    notFound: [],
    found: [],
    ...overrides,
  };
}

function renderWindow(backend: Backend) {
  return render(
    <BackendContext.Provider value={backend}>
      <CompanionWindow />
    </BackendContext.Provider>,
  );
}

describe("CompanionWindow", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("登録後の取得だけで窓を表示し、遅れて届いた初回の空の応答を無視する", async () => {
    const backend = createMemoryBackend();
    let finish!: (state: CompanionWindowPayload | null) => void;
    let ready!: () => void;
    vi.spyOn(backend, "getCompanionWindowState")
      .mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }))
      .mockResolvedValueOnce(payload({ mode: "expanded" }));
    vi.spyOn(backend, "onCompanionWindowUpdate").mockImplementation((_, onReady) => {
      ready = onReady!;
      return () => {};
    });
    renderWindow(backend);
    await act(async () => ready());
    expect(screen.getByText("会議の相棒")).toBeInTheDocument();
    await act(async () => finish(null));
    expect(screen.getByText("会議の相棒")).toBeInTheDocument();
  });

  it("[REC-011][REC-016] 折りたたみ中の起点の補正を反映し、広げると録音時間が進む", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    const start = Date.now();
    let notify!: Parameters<Backend["onRecordingStatus"]>[0];
    vi.spyOn(backend, "onRecordingStatus").mockImplementation((cb) => {
      notify = cb;
      return () => {};
    });
    const status: RecordingStatus = {
      noteId: "note-1", state: "recording", elapsedMs: 0, runningSince: start - 1_800_000, sources: ["me"],
    };
    vi.spyOn(backend, "getRecordingStatus").mockResolvedValue(status);
    backend.setCompanionWindow(payload());
    await act(async () => { renderWindow(backend); });
    vi.setSystemTime(start - 600_000);
    act(() => notify({ ...status, runningSince: Date.now() - 1_800_000 }));
    act(() => { vi.advanceTimersByTime(120_000); });
    act(() => backend.setCompanionWindow(payload({ revision: 2, mode: "expanded" })));
    expect(screen.getByRole("timer")).toHaveTextContent("32:00");
    act(() => { vi.advanceTimersByTime(1_000); });
    expect(screen.getByRole("timer")).toHaveTextContent("32:01");
  });

  it.each([null, payload({ noteId: "old" })])("通知の後に届く古い窓の状態を使わない（%#）", async (old) => {
    const backend = createMemoryBackend();
    let finish!: (state: CompanionWindowPayload | null) => void;
    vi.spyOn(backend, "getCompanionWindowState").mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    await act(async () => { renderWindow(backend); });
    act(() => backend.setCompanionWindow(payload({ mode: "expanded" })));
    await act(async () => finish(old));
    expect(screen.getByText("会議の相棒")).toBeInTheDocument();
  });

  it("[CMP-048][CMP-088][CMP-090] 場面1・2: 録音中は帯で聞き取り中と件数を出し、検索中は帯の文を切り替える", async () => {
    const backend = createMemoryBackend();
    backend.setCompanionWindow(payload({ revision: 1, mode: "pill" }));
    renderWindow(backend);

    expect(await screen.findByText("相棒 聞き取り中")).toBeInTheDocument();
    expect(screen.getByText("0 件")).toBeInTheDocument();

    act(() => {
      backend.setCompanionWindow(payload({ revision: 2, mode: "pill", searching: "経費精算の手順" }));
    });
    expect(await screen.findByText(/調べています：/)).toHaveTextContent("調べています：経費精算の手順");
    expect(screen.getByText("0 件")).toBeInTheDocument();

    // 回数上限に達したあとの帯表示は、メインウィンドウと同じ「相棒 停止中（回数の上限）」にする
    act(() => {
      backend.setCompanionWindow(
        payload({ revision: 3, mode: "pill", limitReached: true, found: [R1] }),
      );
    });
    expect(await screen.findByText("相棒 停止中（回数の上限）")).toBeInTheDocument();
    expect(screen.queryByText("相棒 聞き取り中")).not.toBeInTheDocument();
    expect(screen.getByText("1 件")).toBeInTheDocument();
  });

  it("[CMP-049][CMP-091][CMP-092][CMP-045] 場面3・4: 資料が見つかると大きく表示し、2件目では前を1行に畳み押すと切り替えられる", async () => {
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 3,
        mode: "expanded",
        freshSegmentId: R1.segmentId,
        found: [R1],
      }),
    );
    renderWindow(backend);

    expect(await screen.findByText("会議の相棒")).toBeInTheDocument();
    expect(screen.getByText("1 件")).toBeInTheDocument();
    expect(screen.getByText("新着")).toBeInTheDocument();
    expect(screen.getByText(R1.title)).toBeInTheDocument();
    expect(screen.getByText(R1.passage!).tagName).toBe("MARK");
    expect(screen.getByText(`きっかけ：「${R1.utterance}」`)).toBeInTheDocument();

    // 2 件目が見つかると R2 を大きく出し、R1 は 1 行に畳む
    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 4,
          mode: "expanded",
          freshSegmentId: R2.segmentId,
          found: [R2, R1],
        }),
      );
    });
    expect(await screen.findByText("2 件")).toBeInTheDocument();
    expect(screen.getByText("要点をコピー")).toBeInTheDocument();
    expect(screen.getByText("ノートを開く")).toBeInTheDocument();
    const collapsedRow = screen.getByRole("button", { name: new RegExp(R1.title) });
    expect(collapsedRow).toHaveAttribute("aria-expanded", "false");

    // 1 行に畳んだ R1 を押すと大きく表示され、R2 が 1 行に畳まれる
    fireEvent.click(collapsedRow);
    expect(screen.getByText("パスをコピー")).toBeInTheDocument();
    expect(screen.getByText("ファイルを開く")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: new RegExp(R2.title) })).toHaveAttribute("aria-expanded", "false");
  });

  it("[CMP-050][CMP-094][CMP-095] 場面5: コピー・開く・詳細の操作と失敗時の表示を扱う", async () => {
    vi.useFakeTimers();
    const openFile = vi.fn().mockResolvedValue(undefined);
    const openNote = vi.fn().mockResolvedValue(undefined);
    const openDetail = vi.fn().mockResolvedValue(undefined);
    const base = createMemoryBackend();
    const backend: Backend = {
      ...base,
      openCompanionFile: openFile,
      openCompanionNoteInMain: openNote,
      openCompanionDetail: openDetail,
    };
    base.setCompanionWindow(
      payload({
        revision: 5,
        mode: "expanded",
        freshSegmentId: R1.segmentId,
        found: [R1, R2],
      }),
    );
    renderWindow(backend);
    await act(async () => {
      await Promise.resolve();
    });

    // フォルダ資料のコピー: パスをコピーし、きっかけ行を 3 秒だけ差し替える
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "パスをコピー" }));
      await Promise.resolve();
    });
    expect(base.lastCopied).toBe(R1.location);
    expect(screen.getByRole("status")).toHaveTextContent("パスをコピーしました");

    await act(async () => {
      vi.advanceTimersByTime(3_000);
    });
    expect(screen.getByText(`きっかけ：「${R1.utterance}」`)).toBeInTheDocument();

    // ファイルを開く・詳細
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "ファイルを開く" }));
      await Promise.resolve();
    });
    expect(openFile).toHaveBeenCalledWith("note-1", R1.segmentId);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "詳細" }));
      await Promise.resolve();
    });
    expect(openDetail).toHaveBeenCalledWith("note-1", R1.segmentId);

    // ノート資料へ切り替えてコピー・開く（失敗時の理由表示を含む）
    fireEvent.click(screen.getByRole("button", { name: new RegExp(R2.title) }));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "要点をコピー" }));
      await Promise.resolve();
    });
    expect(base.lastCopied).toBe(`${R2.passage}\n（${R2.location}）`);
    expect(screen.getByRole("status")).toHaveTextContent("要点をコピーしました");

    openNote.mockRejectedValueOnce("ノートが見つかりません");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "ノートを開く" }));
      await Promise.resolve();
    });
    expect(openNote).toHaveBeenCalledWith("note-1", R2.segmentId);
    expect(screen.getByRole("status")).toHaveTextContent("ノートが見つかりません");
  });

  it("[CMP-051] 場面6: 見つからなかった通知は先頭に 10 秒表示して消し、見つかった一覧は残す", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 6,
        mode: "expanded",
        freshSegmentId: R2.segmentId,
        notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 10_000 }],
        found: [R2, R1],
      }),
    );
    renderWindow(backend);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();
    expect(screen.getByText("10 秒で消えます")).toBeInTheDocument();
    expect(screen.getByText(R2.title)).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(9_999);
    });
    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();
    expect(screen.getByText(R2.title)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: new RegExp(R1.title) })).toBeInTheDocument();
  });

  it("[CMP-051] 見つからなかった通知は、見つかった資料より前に並べる", async () => {
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        mode: "expanded",
        freshSegmentId: R2.segmentId,
        notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 10_000 }],
        found: [R2, R1],
      }),
    );
    const { container } = renderWindow(backend);

    await screen.findByText("見つかりませんでした：出張の日当の規程");
    const rows = Array.from(container.querySelector(".cw-list-inner")!.children) as HTMLElement[];
    expect(rows).toHaveLength(3);
    expect(rows[0]).toHaveTextContent("見つかりませんでした：出張の日当の規程10 秒で消えます");
    expect(rows[1]).toHaveAccessibleName(R2.title);
    expect(rows[2]).toHaveTextContent(R1.title);
  });

  it("[CMP-052][CMP-098][CMP-099] 場面7: 畳む・閉じる操作と、新着の帯を押して広げる動きを確認する", async () => {
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 7,
        mode: "pill",
        hasUnreadNew: true,
        freshSegmentId: R3.segmentId,
        found: [R3, R2, R1],
      }),
    );
    renderWindow(backend);

    expect(await screen.findByText("新着")).toBeInTheDocument();
    expect(screen.getByText(R3.title)).toBeInTheDocument();
    expect(screen.getByText("3 件")).toBeInTheDocument();

    // 帯を押すと広がる
    fireEvent.click(screen.getByText(R3.title));
    expect(await screen.findByText("会議の相棒")).toBeInTheDocument();
    expect(screen.getByText("パスをコピー")).toBeInTheDocument();

    // 畳むボタンで帯に戻る
    fireEvent.click(screen.getByRole("button", { name: "折りたたむ" }));
    expect(await screen.findByText("相棒 聞き取り中")).toBeInTheDocument();

    // 閉じるボタンで閉じるコマンドを呼ぶ
    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    await waitFor(() => expect(backend.companionWindowClosed).toBe(true));
  });

  it("[CMP-090][CMP-096] 帯の「見つかりませんでした」は 10 秒表示して消し、聞き取り中または回数上限の停止中へ戻す", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 10,
        mode: "pill",
        notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 10_000 }],
      }),
    );
    renderWindow(backend);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();
    expect(screen.queryByText("相棒 聞き取り中")).not.toBeInTheDocument();
    expect(screen.getByText("0 件")).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(9_999);
    });
    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();
    expect(screen.getByText("相棒 聞き取り中")).toBeInTheDocument();

    // 回数上限に達した状態でも 10 秒表示したあと「相棒 停止中（回数の上限）」へ戻る
    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 11,
          mode: "pill",
          limitReached: true,
          notFound: [{ segmentId: 26, target: "年末締めの手順", remainingMs: 10_000 }],
          found: [R1],
        }),
      );
    });
    expect(screen.getByText("見つかりませんでした：年末締めの手順")).toBeInTheDocument();
    expect(screen.getByText("1 件")).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(10_000);
    });
    expect(screen.queryByText("見つかりませんでした：年末締めの手順")).not.toBeInTheDocument();
    expect(screen.getByText("相棒 停止中（回数の上限）")).toBeInTheDocument();
  });

  it("[CMP-087][CMP-088][CMP-098][CMP-099] 帯で新着と調べているが重なるときは新着を優先し、広げるまで残す", async () => {
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 20,
        mode: "pill",
        hasUnreadNew: true,
        freshSegmentId: R3.segmentId,
        searching: "年末締めの手順",
        found: [R3, R2, R1],
      }),
    );
    const { container } = renderWindow(backend);

    expect(await screen.findByText("新着")).toBeInTheDocument();
    expect(screen.getByText(R3.title)).toBeInTheDocument();
    expect(screen.getByText("3 件")).toBeInTheDocument();
    expect(container.querySelector(".cw-pill")).toHaveClass("is-hasnew");
    expect(screen.queryByText(/調べています：/)).not.toBeInTheDocument();

    // 調べている対象や見つからなかった表示が増えても、広げるまで新着を維持する
    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 21,
          mode: "pill",
          hasUnreadNew: true,
          freshSegmentId: R3.segmentId,
          searching: "交通費の上限",
          notFound: [{ segmentId: 31, target: "年末締めの手順", remainingMs: 10_000 }],
          found: [R3, R2, R1],
        }),
      );
    });
    expect(screen.getByText("新着")).toBeInTheDocument();
    expect(screen.getByText(R3.title)).toBeInTheDocument();
    expect(screen.queryByText(/調べています：/)).not.toBeInTheDocument();
    expect(screen.queryByText(/見つかりませんでした：/)).not.toBeInTheDocument();

    // 帯を広げてから再び畳むと、未読の新着が消えて「調べています」が表示される
    fireEvent.click(screen.getByRole("button", { name: "広げる" }));
    expect(await screen.findByText("会議の相棒")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "折りたたむ" }));
    expect(await screen.findByText(/調べています：/)).toHaveTextContent("調べています：交通費の上限");
    expect(container.querySelector(".cw-pill")).not.toHaveClass("is-hasnew");
  });

  it("[CMP-101] 広げた一覧は、調べている間、先頭に回る印付きの「調べています」の行を出し、調べ終えると消す", async () => {
    const backend = createMemoryBackend();
    const expanded = {
      mode: "expanded" as const,
      found: [R1],
      notFound: [{ segmentId: 20, target: "交通費の上限", remainingMs: 10_000 }],
    };
    backend.setCompanionWindow(payload({ ...expanded, revision: 1, searching: "交通費の申請" }));
    const { container } = renderWindow(backend);

    const row = (await screen.findByText("調べています：交通費の申請")).closest(".cw-row");
    const list = container.querySelector(".cw-list-inner");
    expect(list?.firstElementChild).toBe(row);
    expect(row?.querySelector(".spinner")).toBeInTheDocument();
    expect(screen.getByText("見つかりませんでした：交通費の上限")).toBeInTheDocument();

    act(() => backend.setCompanionWindow(payload({ ...expanded, revision: 2 })));
    await waitFor(() => expect(screen.queryByText(/調べています：/)).not.toBeInTheDocument());
  });

  it("[CMP-087][CMP-088][CMP-096] 帯で調べていると見つからなかったが重なるときは調べていますを優先する", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 30,
        mode: "pill",
        searching: "交通費の申請",
        notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 10_000 }],
        found: [R1],
      }),
    );
    renderWindow(backend);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByText(/調べています：/)).toHaveTextContent("調べています：交通費の申請");
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();
    expect(screen.getByText("1 件")).toBeInTheDocument();

    // 残り時間の途中で検索が終わると、残っている「見つかりませんでした」を表示し 10 秒の満了で消す
    await act(async () => {
      vi.advanceTimersByTime(4_000);
    });
    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 31,
          mode: "pill",
          searching: null,
          notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 6_000 }],
          found: [R1],
        }),
      );
    });
    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();
    expect(screen.getByText("相棒 聞き取り中")).toBeInTheDocument();
  });

  it("[CMP-087][CMP-096][CMP-098] 帯に見つからなかったが出ている間に新着が届くと新着へ切り替える", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 40,
        mode: "pill",
        notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 10_000 }],
        found: [R1],
      }),
    );
    const { container } = renderWindow(backend);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();
    expect(container.querySelector(".cw-pill")).not.toHaveClass("is-hasnew");

    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 41,
          mode: "pill",
          hasUnreadNew: true,
          freshSegmentId: R2.segmentId,
          notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 8_000 }],
          found: [R2, R1],
        }),
      );
    });
    expect(screen.getByText("新着")).toBeInTheDocument();
    expect(screen.getByText(R2.title)).toBeInTheDocument();
    expect(screen.getByText("2 件")).toBeInTheDocument();
    expect(container.querySelector(".cw-pill")).toHaveClass("is-hasnew");
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();
  });

  it("[CMP-087][CMP-088][CMP-096] 帯の「見つかりませんでした」の 10 秒がたつ前に次の検索が始まると「調べています」へ切り替える", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 50,
        mode: "pill",
        notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 10_000 }],
        found: [R1],
      }),
    );
    renderWindow(backend);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(4_000);
    });
    expect(screen.getByText("見つかりませんでした：出張の日当の規程")).toBeInTheDocument();

    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 51,
          mode: "pill",
          searching: "交通費の申請",
          notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 6_000 }],
          found: [R1],
        }),
      );
    });
    expect(screen.getByText(/調べています：/)).toHaveTextContent("調べています：交通費の申請");
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();

    // 元の 10 秒が満了したあとに検索が終わっても、期限切れの「見つかりませんでした」は再表示しない
    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    act(() => {
      backend.setCompanionWindow(
        payload({
          revision: 52,
          mode: "pill",
          searching: null,
          notFound: [{ segmentId: 25, target: "出張の日当の規程", remainingMs: 1 }],
          found: [R1],
        }),
      );
    });
    expect(screen.queryByText("見つかりませんでした：出張の日当の規程")).not.toBeInTheDocument();
    expect(screen.getByText("相棒 聞き取り中")).toBeInTheDocument();
  });

  it("[CMP-045][CMP-093][SEC-009] HTML タグを含む資料名や抜粋を文字として表示し、抜粋が空なら抜粋欄を出さない", async () => {
    const dangerous: CompanionResult = {
      segmentId: 40,
      title: '<img src=x onerror="alert(1)">手順書',
      source: "folder",
      location: "D:\\共有資料\\<b>manual</b>.txt",
      part: null,
      excerpt: "",
      passage: null,
      clues: [],
      utterance: "<script>alert(2)</script>はどこですか",
    };
    const backend = createMemoryBackend();
    backend.setCompanionWindow(
      payload({
        revision: 8,
        mode: "expanded",
        freshSegmentId: dangerous.segmentId,
        found: [dangerous],
      }),
    );
    const { container } = renderWindow(backend);

    expect(await screen.findByText(dangerous.title)).toBeInTheDocument();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector(".cw-excerpt")).toBeNull();
  });

  it("[CMP-045][CMP-093] HTML タグを含む場所・抜粋・該当する箇所・発言を、文字として表示する", async () => {
    const tagged: CompanionResult = {
      ...R1,
      location: "D:\\共有資料\\<b>manual</b>.txt",
      excerpt: '手順は <img src=x onerror="alert(1)">次のとおり。<i>申請は月末まで</i>に出す。',
      passage: "<i>申請は月末まで</i>",
      utterance: "<script>alert(2)</script>はどこですか",
    };
    const backend = createMemoryBackend();
    backend.setCompanionWindow(payload({ mode: "expanded", freshSegmentId: tagged.segmentId, found: [tagged] }));
    const { container } = renderWindow(backend);

    const card = await screen.findByRole("article", { name: tagged.title });
    expect(card.querySelector(".cw-card-meta")).toHaveTextContent(tagged.location);
    expect(card.querySelector(".cw-excerpt")).toHaveTextContent(tagged.excerpt!);
    expect(card.querySelector("mark")).toHaveTextContent(tagged.passage!);
    expect(card).toHaveTextContent(`きっかけ：「${tagged.utterance}」`);
    expect(container.querySelector("img, script, b, i")).toBeNull();
  });

  it("[CMP-048][CMP-088][CMP-099] 帯には広げるボタンと閉じるボタンがあり、調べている間は回る印を付ける", async () => {
    const backend = createMemoryBackend();
    backend.setCompanionWindow(payload());
    const { container } = renderWindow(backend);

    expect(await screen.findByText("相棒 聞き取り中")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "広げる" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "閉じる" })).toBeInTheDocument();
    expect(container.querySelector(".spinner")).toBeNull();

    act(() => backend.setCompanionWindow(payload({ revision: 2, searching: "経費精算の手順" })));
    expect(screen.getByText(/調べています：/).previousElementSibling).toHaveClass("spinner");

    fireEvent.click(screen.getByRole("button", { name: "広げる" }));
    expect(await screen.findByText("会議の相棒")).toBeInTheDocument();
  });

  it("[CMP-091][CMP-092] 広げた上部と、新しい順の一覧の内容を表示する", async () => {
    const backend = createMemoryBackend();
    vi.spyOn(backend, "getRecordingStatus").mockResolvedValue({
      noteId: "note-1", state: "recording", elapsedMs: 0, runningSince: Date.now() - 1_800_000, sources: ["me"],
    });
    backend.setCompanionWindow(payload({ mode: "expanded", freshSegmentId: R3.segmentId, found: [R3, R2, R1] }));
    const { container } = renderWindow(backend);

    const head = within((await screen.findByText("会議の相棒")).closest("header") as HTMLElement);
    expect(head.getByText("3 件")).toBeInTheDocument();
    expect(await head.findByRole("timer")).toHaveTextContent(/^30:0\d$/);
    expect(head.getByRole("button", { name: "折りたたむ" })).toBeInTheDocument();
    expect(head.getByRole("button", { name: "閉じる" })).toBeInTheDocument();

    const [first, ...rest] = Array.from(container.querySelector(".cw-list-inner")!.children) as HTMLElement[];
    const card = within(first);
    expect(first).toHaveAccessibleName(R3.title);
    expect(card.getByText("新着")).toBeInTheDocument();
    expect(first.querySelector(".cw-card-meta")).toHaveTextContent(`ローカルのフォルダ · ${R3.location}`);
    expect(first.querySelector(".cw-excerpt")).toHaveTextContent(R3.excerpt!);
    expect(card.getByText(R3.passage!).tagName).toBe("MARK");
    expect(card.getByText(`きっかけ：「${R3.utterance}」`)).toBeInTheDocument();
    expect(card.getAllByRole("button").map((button) => button.textContent)).toEqual(["パスをコピー", "ファイルを開く", "詳細"]);

    // それまでの資料は、資料名と探し先だけの 1 行にする
    expect(rest.map((row) => row.textContent)).toEqual([
      `${R2.title}Kiroscribe の過去のノート`,
      `${R1.title}ローカルのフォルダ`,
    ]);
  });

  it("[CMP-066] 該当する箇所が抜粋の中にないときは、強調せずに抜粋を表示する", async () => {
    for (const passage of [null, "AI が作った文"]) {
      const backend = createMemoryBackend();
      backend.setCompanionWindow(payload({ mode: "expanded", freshSegmentId: R1.segmentId, found: [{ ...R1, passage }] }));
      const { container, unmount } = renderWindow(backend);
      expect(await screen.findByText(R1.excerpt!)).toBeInTheDocument();
      expect(container.querySelector("mark")).toBeNull();
      unmount();
    }
  });

  it("[CMP-050] クリップボードに書き込めないときは、きっかけの行を 3 秒変える", async () => {
    vi.useFakeTimers();
    const backend = createMemoryBackend();
    vi.spyOn(backend, "copyText").mockRejectedValue(new Error("clipboard"));
    backend.setCompanionWindow(payload({ mode: "expanded", freshSegmentId: R1.segmentId, found: [R1] }));
    await act(async () => { renderWindow(backend); });

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "パスをコピー" })); });
    expect(screen.getByRole("status")).toHaveTextContent("コピーできませんでした");
    act(() => { vi.advanceTimersByTime(3_000); });
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(screen.getByText(`きっかけ：「${R1.utterance}」`)).toBeInTheDocument();
  });

  it("[CMP-095] メインウィンドウは open-companion-detail を受けると該当ノートの資料詳細を開く", async () => {
    const base = createMemoryBackend();
    const note = await base.createNote();
    await base.updateNote(note.id, { title: "経理の定例" });
    const backend: Backend = {
      ...base,
      async getCompanionState(noteId) {
        if (noteId === note.id) return { results: [R1], live: null };
        return { results: [], live: null };
      },
    };
    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );

    act(() => {
      base.requestOpenCompanionDetail({ noteId: note.id, segmentId: R1.segmentId });
    });

    expect(await screen.findByRole("article", { name: "相棒が見つけた情報" })).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: R1.title })).toBeInTheDocument();
  });

  const PAGE: CompanionResult = {
    segmentId: 50,
    title: "経費の申請",
    source: "browser",
    location: "http://wiki.example.com/expense?id=1",
    part: null,
    excerpt: "経費の申請\nhttp://wiki.example.com/expense?id=1\nフォルダ: 経理",
    passage: "経費の申請",
    clues: ["経費"],
    utterance: "経費の申請のページ、どこでしたっけ",
  };

  it("[CMP-022][CMP-050][CMP-094][IDX-026][IDX-033] ブラウザの資料は、ホスト名を添えて表示し、URL をコピーしてブラウザで開く", async () => {
    const openPage = vi.fn().mockResolvedValue(undefined);
    const base = createMemoryBackend();
    base.setCompanionWindow(payload({ mode: "expanded", freshSegmentId: PAGE.segmentId, found: [PAGE] }));
    renderWindow({ ...base, openCompanionPage: openPage });

    expect(await screen.findByText("ブラウザ（wiki.example.com）")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "URL をコピー" }));
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent("URL をコピーしました"));
    expect(base.lastCopied).toBe(PAGE.location);

    fireEvent.click(screen.getByRole("button", { name: "ブラウザで開く" }));
    await waitFor(() => expect(openPage).toHaveBeenCalledWith("note-1", PAGE.segmentId));

    openPage.mockRejectedValueOnce("このページは、ブラウザの履歴とブックマークの索引にありません");
    await waitFor(() => expect(screen.getByRole("button", { name: "ブラウザで開く" })).toBeEnabled());
    fireEvent.click(screen.getByRole("button", { name: "ブラウザで開く" }));
    await waitFor(() =>
      expect(screen.getByRole("status")).toHaveTextContent("このページは、ブラウザの履歴とブックマークの索引にありません"),
    );
  });

  it("[CMP-027][CMP-030][IDX-026][IDX-033] ブラウザの資料の詳細からも、URL をコピーしてブラウザで開く", async () => {
    const openPage = vi.fn().mockRejectedValue("このリンクは開けません");
    const base = createMemoryBackend();
    const note = await base.createNote();
    render(
      <BackendContext.Provider
        value={{
          ...base,
          openCompanionPage: openPage,
          async getCompanionState(noteId) {
            return { results: noteId === note.id ? [PAGE] : [], live: null };
          },
        }}
      >
        <App />
      </BackendContext.Provider>,
    );
    act(() => base.requestOpenCompanionDetail({ noteId: note.id, segmentId: PAGE.segmentId }));

    const detail = await screen.findByRole("article", { name: "相棒が見つけた情報" });
    expect(detail).toHaveTextContent("ブラウザ（wiki.example.com）");
    fireEvent.click(screen.getByRole("button", { name: "URL をコピー" }));
    expect(await screen.findByText("コピーしました")).toBeInTheDocument();
    expect(base.lastCopied).toBe(PAGE.location);
    fireEvent.click(screen.getByRole("button", { name: "ブラウザで開く" }));
    expect(await screen.findByText("このリンクは開けません")).toBeInTheDocument();
    expect(openPage).toHaveBeenCalledWith(note.id, PAGE.segmentId);
  });
});
