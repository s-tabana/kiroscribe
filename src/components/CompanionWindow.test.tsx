import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext, type Backend } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import type { CompanionResult, CompanionWindowPayload } from "../lib/types";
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

  it("[CMP-048] 場面1・2: 録音中は帯で聞き取り中と件数を出し、検索中は帯の文を切り替える", async () => {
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

  it("[CMP-049][CMP-045] 場面3・4: 資料が見つかると大きく表示し、2件目では前を1行に畳み押すと切り替えられる", async () => {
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

  it("[CMP-050] 場面5: コピー・開く・詳細の操作と失敗時の表示を扱う", async () => {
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

  it("[CMP-052] 場面7: 畳む・閉じる操作と、新着の帯を押して広げる動きを確認する", async () => {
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

  it("[CMP-045][CMP-049][SEC-009] HTML タグを含む資料名や抜粋を文字として表示し、抜粋が空なら抜粋欄を出さない", async () => {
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

  it("[CMP-050] メインウィンドウは open-companion-detail を受けると該当ノートの資料詳細を開く", async () => {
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
});
