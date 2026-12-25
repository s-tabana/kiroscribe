import { StrictMode, useRef, useState } from "react";
import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import { useModalDialog } from "./useModalDialog";

type User = ReturnType<typeof userEvent.setup>;

interface Stage {
  user: User;
  backend: MemoryBackend;
}

interface DialogCase {
  /** ダイアログの名前 */
  name: string;
  /** 下にあるダイアログの名前（メイン画面の上に開くときは null） */
  lower: string | null;
  /** 開くボタン */
  opener(): HTMLElement;
}

const button = (name: string | RegExp) => screen.getByRole("button", { name });
const inSettings = (name: string | RegExp) =>
  within(screen.getByRole("dialog", { name: "設定" })).getByRole("button", { name });
const LOG_TITLE = "デバッグ用のログを開発者に送ります";

const CASES: [string, DialogCase] = [
  ["設定", { name: "設定", lower: null, opener: () => button("設定") }],
  ["ヘルプ", { name: "ヘルプ", lower: null, opener: () => button("ヘルプ") }],
  ["録音の再開", { name: "録音の再開", lower: null, opener: () => button("録音を再開") }],
  ["ログの提出の確認", { name: LOG_TITLE, lower: "設定", opener: () => inSettings("デバッグ用のログを提出…") }],
  ["拡張機能の入れ方", { name: "拡張機能の入れ方", lower: "設定", opener: () => inSettings("拡張機能を入れる") }],
  ["設定の上のヘルプ", { name: "ヘルプ", lower: "設定", opener: () => inSettings("使い方") }],
];

/** 録音の再開を開けるように、文字起こしと議事録のあるノートを用意して、アプリを開く */
async function start({ strict = true } = {}): Promise<Stage> {
  const user = userEvent.setup();
  const backend = createMemoryBackend({ seed: true });
  await backend.setApiKey("openai", "sk-test");
  const [{ id }] = await backend.listNotes();
  await backend.startRecording(id);
  backend.emitSegment(id, "them", "一回目の会議の発話");
  await backend.stopRecording();
  await backend.updateNote(id, { enhancedNotes: "## 決定事項" });
  const app = (
    <BackendContext.Provider value={backend}>
      <App />
    </BackendContext.Provider>
  );
  render(strict ? <StrictMode>{app}</StrictMode> : app);
  await screen.findByRole("button", { name: "録音を再開" });
  return { user, backend };
}

const dialog = (name: string) => screen.getByRole("dialog", { name });
const queryDialog = (name: string) => screen.queryByRole("dialog", { name });
const backdrop = (name: string) => dialog(name).parentElement!;

async function open({ user }: Stage, target: DialogCase) {
  if (target.lower === "設定") {
    await user.click(button("設定"));
    await screen.findByLabelText(/議事録での自分の呼び名/);
  }
  const opener = target.opener();
  await user.click(opener);
  await screen.findByRole("dialog", { name: target.name });
  return opener;
}

/** ダブルクリックの 2 回目の押下 */
function secondPress(element: Element) {
  fireEvent.mouseDown(element, { detail: 2 });
  fireEvent.mouseUp(element, { detail: 2 });
  fireEvent.click(element, { detail: 2 });
  fireEvent.doubleClick(element, { detail: 2 });
}

describe.each(CASES)("ダイアログのキーとクリック: %s", (_, target) => {
  const expectClosed = () => {
    expect(queryDialog(target.name)).not.toBeInTheDocument();
    if (target.lower) expect(dialog(target.lower)).toBeInTheDocument();
  };

  it("[SET-035][SET-038] Esc で一番上のダイアログだけを閉じ、開いたボタンに戻る", async () => {
    const stage = await start();
    const opener = await open(stage, target);

    await stage.user.keyboard("{Escape}");

    expectClosed();
    expect(opener).toHaveFocus();
  });

  it("[SET-035] 変換中と、くり返しの入力の Esc では閉じない", async () => {
    const stage = await start();
    await open(stage, target);
    const panel = dialog(target.name);

    fireEvent.keyDown(panel, { key: "Escape", isComposing: true });
    fireEvent.keyDown(panel, { key: "Escape", keyCode: 229 });
    fireEvent.keyDown(panel, { key: "Escape", repeat: true });

    expect(dialog(target.name)).toBeInTheDocument();
    if (target.lower) expect(dialog(target.lower)).toBeInTheDocument();
  });

  it("[SET-035] Esc を押し続けても、閉じるのは 1 つだけ", async () => {
    const stage = await start();
    await open(stage, target);

    await stage.user.keyboard("{Escape>4/}");

    expectClosed();
  });

  it("[SET-036] Tab と Shift+Tab は、ダイアログの中で循環する", async () => {
    const stage = await start();
    await open(stage, target);
    const panel = dialog(target.name);
    const order: Element[] = [];

    for (let i = 0; i < 100; i += 1) {
      await stage.user.tab();
      const active = document.activeElement!;
      expect(panel).toContainElement(active as HTMLElement);
      if (order.includes(active)) break;
      order.push(active);
    }

    expect(order.length).toBeGreaterThan(1);
    expect(document.activeElement).toBe(order[0]);
    await stage.user.tab({ shift: true });
    expect(document.activeElement).toBe(order[order.length - 1]);
  });

  it("[SET-036] 開いた直後の Shift+Tab と、外に出たフォーカスからの Tab は、ダイアログの中に移る", async () => {
    const stage = await start();
    await open(stage, target);
    const panel = dialog(target.name);

    await stage.user.tab({ shift: true });
    expect(panel).toContainElement(document.activeElement as HTMLElement);

    act(() => (document.activeElement as HTMLElement).blur());
    await stage.user.tab();
    expect(panel).toContainElement(document.activeElement as HTMLElement);
  });

  it("[SET-037][SET-038] 外側のクリックは、一番上のダイアログだけを閉じ、開いたボタンに戻る", async () => {
    const stage = await start();
    const opener = await open(stage, target);

    await stage.user.click(backdrop(target.name));

    expectClosed();
    expect(opener).toHaveFocus();
  });

  it("[SET-037] 外側のダブルクリックの 2 回目の押下は、下の画面に効かない", async () => {
    const stage = await start();
    const selected = () => within(screen.getByRole("navigation", { name: "ノート一覧" })).getByRole("button", { current: "page" });
    const before = selected().textContent;
    const create = vi.spyOn(stage.backend, "createNote");
    await open(stage, target);

    fireEvent.mouseDown(backdrop(target.name), { detail: 1 });
    expectClosed();

    if (target.lower) {
      secondPress(backdrop(target.lower));
      secondPress(within(dialog(target.lower)).getAllByRole("button", { name: "閉じる" })[0]);
      expect(dialog(target.lower)).toBeInTheDocument();
    } else {
      const list = screen.getByRole("navigation", { name: "ノート一覧" });
      const other = within(list)
        .getAllByRole("button")
        .find((item) => item.getAttribute("aria-current") !== "page")!;
      secondPress(other);
      secondPress(button("設定"));
      secondPress(button(/新しいノート/));
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      expect(selected().textContent).toBe(before);
      expect(create).not.toHaveBeenCalled();
    }
  });

  it("[SET-037] ダブルクリックで開いたときの 2 回目の押下では閉じない", async () => {
    const stage = await start();
    await open(stage, target);

    secondPress(backdrop(target.name));

    expect(dialog(target.name)).toBeInTheDocument();
  });
});

describe("ダイアログのキーとクリック: 重なりと順番", () => {
  it.each([
    ["Esc", async ({ user }: Stage) => user.keyboard("{Escape}")],
    [
      "外側のダブルクリック",
      async () => {
        const settings = backdrop("設定");
        fireEvent.mouseDown(backdrop("拡張機能の入れ方"), { detail: 1 });
        secondPress(settings);
      },
    ],
  ])("[SET-035][SET-037] 「拡張機能の入れ方」を %s で閉じても、設定画面と保存していない入力が残る", async (_, close) => {
    const stage = await start();
    await stage.user.click(button("設定"));
    const myName = await screen.findByLabelText(/議事録での自分の呼び名/);
    await stage.user.type(myName, "保存していない名前");
    await stage.user.click(inSettings("拡張機能を入れる"));

    await close(stage);

    expect(queryDialog("拡張機能の入れ方")).not.toBeInTheDocument();
    expect(dialog("設定")).toBeInTheDocument();
    expect(myName).toHaveValue("保存していない名前");
  });

  it("[SET-035][SET-038] Esc を 2 回押すと、上から順に閉じる", async () => {
    const stage = await start();
    await open(stage, CASES[4][1]);

    await stage.user.keyboard("{Escape}");
    expect(dialog("設定")).toBeInTheDocument();
    await stage.user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(button("設定")).toHaveFocus();
  });

  it("[SET-035] 2 つが同時に閉じた後も、次に開くダイアログに Esc が効く", async () => {
    const stage = await start();
    await open(stage, CASES[4][1]);
    const [note] = await stage.backend.listNotes();

    await act(() => stage.backend.openNoteFromPopup(note.id, false));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    await stage.user.click(button("ヘルプ"));
    await stage.user.keyboard("{Escape}");

    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("[SET-023][SET-035][SET-036][SET-039] ヘルプを開いた後に設定画面が開いたときは、画面で上に出るヘルプから閉じる", async () => {
    const stage = await start();
    await stage.user.click(button("ヘルプ"));
    await act(() => stage.backend.openSettingsFromPopup());
    const help = dialog("ヘルプ");
    expect(dialog("設定").compareDocumentPosition(help) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(help).toContainElement(document.activeElement as HTMLElement);

    await stage.user.tab();
    expect(help).toContainElement(document.activeElement as HTMLElement);
    await stage.user.keyboard("{Escape}");
    expect(queryDialog("ヘルプ")).not.toBeInTheDocument();
    expect(dialog("設定")).toContainElement(document.activeElement as HTMLElement);

    await stage.user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("[SET-038] 2 つが同時に閉じたときは、開いたボタンに戻る", async () => {
    const stage = await start();
    await open(stage, CASES[4][1]);
    const [note] = await stage.backend.listNotes();

    await act(() => stage.backend.openNoteFromPopup(note.id, false));

    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(button("設定")).toHaveFocus();
  });

  it("[SET-038] 通知で開いた設定を閉じてメモに戻るときは、表示位置を動かさない", async () => {
    const stage = await start();
    await stage.user.click(screen.getByRole("tab", { name: "自分のメモ" }));
    const memo = screen.getByLabelText("自分のメモ");
    await stage.user.click(memo);
    const focus = vi.spyOn(memo, "focus");
    await act(() => stage.backend.openSettingsFromPopup());

    await stage.user.keyboard("{Escape}");

    expect(memo).toHaveFocus();
    expect(focus).toHaveBeenLastCalledWith({ preventScroll: true });
  });

  it.each([
    ["1 回押す", "{Escape}"],
    ["押し続ける", "{Escape>4/}"],
  ])("[SET-035][SHR-003] 設定の Esc を%sとき、後ろの共有のメニューは残る", async (_, keys) => {
    const stage = await start();
    await stage.user.click(button("共有"));
    await act(() => stage.backend.openSettingsFromPopup());

    await stage.user.keyboard(keys);

    expect(queryDialog("設定")).not.toBeInTheDocument();
    expect(dialog("共有")).toBeInTheDocument();
    await stage.user.keyboard("{Escape}");
    expect(queryDialog("共有")).not.toBeInTheDocument();
  });

  it("[SET-035][SHR-003] ログの提出の確認の Esc では、後ろの共有のメニューは残る", async () => {
    const stage = await start();
    await stage.user.click(button("共有"));
    await act(() => stage.backend.openSettingsFromPopup());
    // 押下で共有のメニューが閉じないように、キーだけで開く
    (await screen.findByRole("button", { name: "デバッグ用のログを提出…" })).focus();
    await stage.user.keyboard("{Enter}");
    expect(dialog(LOG_TITLE)).toBeInTheDocument();

    await stage.user.keyboard("{Escape}");

    expect(queryDialog(LOG_TITLE)).not.toBeInTheDocument();
    expect(dialog("設定")).toBeInTheDocument();
    expect(dialog("共有")).toBeInTheDocument();
  });

  it("[SET-036] ヘルプの本文には、Tab で移れる", async () => {
    const stage = await start();
    await stage.user.click(button("ヘルプ"));
    const body = within(dialog("ヘルプ")).getByRole("tabpanel");

    for (let i = 0; i < 10 && document.activeElement !== body; i += 1) await stage.user.tab();

    expect(body).toHaveFocus();
  });

  it("[SET-023] Enter で閉じて離した後は、入力欄の Enter のくり返しを止めない", async () => {
    const stage = await start({ strict: false });
    await stage.user.click(button("ヘルプ"));
    within(dialog("ヘルプ")).getByRole("button", { name: "閉じる" }).focus();

    await stage.user.keyboard("{Enter}");

    expect(queryDialog("ヘルプ")).not.toBeInTheDocument();
    const search = screen.getByRole("searchbox", { name: "ノートを検索" });
    expect(fireEvent.keyDown(search, { key: "Enter", repeat: true })).toBe(true);
  });

  it("[SET-038] 開いたボタンが使えないときは、下のダイアログにフォーカスを置く", async () => {
    const stage = await start();
    vi.spyOn(stage.backend, "openMeetingExtension").mockReturnValue(new Promise(() => undefined));
    await open(stage, CASES[4][1]);

    await stage.user.keyboard("{Escape}");

    expect(dialog("設定")).toHaveFocus();
  });

  it("[SET-023][REC-027] 「録音を再開」の Enter を押し続けても、選ばずに確認が残る", async () => {
    // StrictMode の 2 回の実行で登録される監視が、くり返しの Enter を止めないようにする
    const stage = await start({ strict: false });
    button("録音を再開").focus();

    await stage.user.keyboard("{Enter>4/}");

    expect(dialog("録音の再開")).toBeInTheDocument();
    expect(button("続きとして録音")).toHaveFocus();
    expect((await stage.backend.getRecordingStatus()).state).toBe("idle");
  });

  it.each([
    ["録音の再開", "録音を再開", "取り消す"],
    ["拡張機能の入れ方", "拡張機能を入れる", "入れ方を閉じる"],
    ["ヘルプ", "ヘルプ", "閉じる"],
  ])("[SET-023] %s を閉じる Enter を押し続けても、開き直さない", async (name, opener, close) => {
    const stage = await start();
    if (name === "拡張機能の入れ方") await stage.user.click(button("設定"));
    await stage.user.click(await screen.findByRole("button", { name: opener }));
    within(dialog(name)).getByRole("button", { name: close }).focus();

    await stage.user.keyboard("{Enter>4/}");

    expect(queryDialog(name)).not.toBeInTheDocument();
    expect(button(opener)).toHaveFocus();
  });
});

describe("useModalDialog", () => {
  function Dialog({ label, onClose }: { label: string; onClose(): void }) {
    const { dialogRef, onBackdropMouseDown } = useModalDialog(onClose);
    return (
      <div onMouseDown={onBackdropMouseDown}>
        <div role="dialog" aria-label={label} ref={dialogRef} tabIndex={-1}>
          <input aria-label={`${label}の入力`} />
          <details>
            <summary>見出し</summary>
            <button type="button">閉じた中</button>
          </details>
          <button type="button" disabled>
            使えない
          </button>
          <div hidden>
            <button type="button">隠れている</button>
          </div>
        </div>
      </div>
    );
  }

  function Harness() {
    const [first, setFirst] = useState(false);
    const [second, setSecond] = useState(false);
    const [next, setNext] = useState(false);
    const third = useRef(false);
    return (
      <>
        <button type="button" onClick={() => setFirst(true)}>
          開く
        </button>
        <button type="button" onClick={() => setSecond(true)}>
          重ねる
        </button>
        {first && <Dialog label="1 枚目" onClose={() => setFirst(false)} />}
        {second && (
          <Dialog
            label="2 枚目"
            onClose={() => {
              third.current = true;
              setSecond(false);
              setNext(true);
            }}
          />
        )}
        {next && <input aria-label="次の入力" autoFocus />}
      </>
    );
  }

  function renderHarness() {
    render(
      <StrictMode>
        <Harness />
      </StrictMode>,
    );
    return userEvent.setup();
  }

  it("[SET-036] 循環の対象は、使えるもの、表示しているものだけ", async () => {
    const user = renderHarness();
    await user.click(button("開く"));
    const input = screen.getByLabelText("1 枚目の入力");

    await user.tab();
    expect(input).toHaveFocus();
    await user.tab();
    expect(screen.getByText("見出し")).toHaveFocus();
    await user.tab();
    expect(input).toHaveFocus();
  });

  it("[SET-023] 文字の入力欄では、Space のくり返しの入力を止めない", async () => {
    const user = renderHarness();
    await user.click(button("開く"));

    expect(fireEvent.keyDown(screen.getByLabelText("1 枚目の入力"), { key: " ", repeat: true })).toBe(true);
  });

  it("[SET-035] 下のダイアログを先に閉じても、残ったダイアログに Esc が効き、後に残らない", async () => {
    const user = renderHarness();
    await user.click(button("開く"));
    // 外側のダイアログに覆われたボタンは、画面では押せない。順番の入れ替わりを作るために押す
    fireEvent.click(button("重ねる"));
    fireEvent.mouseDown(screen.getByRole("dialog", { name: "1 枚目" }).parentElement!);
    expect(queryDialog("1 枚目")).not.toBeInTheDocument();

    await user.keyboard("{Escape}");

    expect(queryDialog("2 枚目")).not.toBeInTheDocument();
    // 残っていなければ、Tab はダイアログの外へ移る
    act(() => (document.activeElement as HTMLElement).blur());
    await user.tab();
    expect(button("開く")).toHaveFocus();
  });

  it("[SET-037] 外側の押下で閉じた後、次のクリックからは 2 回目の押下も届く", async () => {
    const user = renderHarness();
    await user.click(button("開く"));
    fireEvent.mouseDown(screen.getByRole("dialog", { name: "1 枚目" }).parentElement!, { detail: 1 });
    const target = button("重ねる");
    const onMouseDown = vi.fn();
    target.addEventListener("mousedown", onMouseDown);

    fireEvent.mouseDown(target, { detail: 1 });
    fireEvent.mouseDown(target, { detail: 2 });

    expect(onMouseDown).toHaveBeenCalledTimes(2);
  });

  it("[SET-038] 閉じたときに、ほかの欄へ移ったフォーカスは動かさない", async () => {
    const user = renderHarness();
    await user.click(button("重ねる"));

    await user.keyboard("{Escape}");

    expect(screen.getByLabelText("次の入力")).toHaveFocus();
  });
});
