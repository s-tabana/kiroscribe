import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { App } from "../App";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import type { LogSubmission } from "../lib/types";
import { SettingsDialogWithUpdater } from "../test/SettingsDialogWithUpdater";
import { DEBUG_LOG_SUBMIT_OFFLINE } from "./SettingsDialog";

const TITLE = "デバッグ用のログを開発者に送ります";
const SUBMIT = "デバッグ用のログを提出…";
const RESULT: LogSubmission = { id: "KS-20261127-7F3A", receivedAt: "2026-11-27T12:50:30.217Z" };

function setup(submitLogs: () => Promise<LogSubmission> = async () => RESULT) {
  const user = userEvent.setup();
  const backend = createMemoryBackend({ submitLogs });
  const submit = vi.spyOn(backend, "submitDebugLogs");
  const onClose = vi.fn();
  const view = (open: boolean) => (
    <BackendContext.Provider value={backend}>
      {open && <SettingsDialogWithUpdater onClose={onClose} />}
    </BackendContext.Provider>
  );
  const { rerender } = render(view(true));
  return { user, backend, submit, onClose, setOpen: (open: boolean) => rerender(view(open)) };
}

const submitButton = () => screen.findByRole("button", { name: SUBMIT });
const confirmDialog = () => screen.getByRole("dialog", { name: TITLE });
const queryConfirmDialog = () => screen.queryByRole("dialog", { name: TITLE });
const inConfirm = () => within(confirmDialog());
const cancelButton = () => inConfirm().getByRole("button", { name: "やめる" });
const sendButton = () => inConfirm().getByRole("button", { name: "送る" });
const detailsButton = () => inConfirm().getByRole("button", { name: "詳しい内容" });

async function openConfirm(user: ReturnType<typeof userEvent.setup>) {
  const button = await submitButton();
  await user.click(button);
  return button;
}

describe("ログの提出の確認", () => {
  it("[SET-014] まとめと 2 つのボタンだけを見せ、「詳しい内容」は閉じて開く", async () => {
    const { user } = setup();
    await openConfirm(user);

    expect(confirmDialog()).toHaveAttribute("aria-modal", "true");
    expect(confirmDialog()).toHaveAccessibleDescription(/送るもの.*送らないもの.*30 日で消します/);
    expect(inConfirm().getAllByRole("button").map((b) => b.textContent)).toEqual(["詳しい内容", "やめる", "送る"]);
    expect(detailsButton()).toHaveAttribute("aria-expanded", "false");
    expect(inConfirm().queryByRole("heading", { name: "保管と削除" })).not.toBeInTheDocument();

    await user.click(detailsButton());
    expect(detailsButton()).toHaveAttribute("aria-expanded", "true");
    expect(inConfirm().getByRole("heading", { name: "保管と削除" })).toBeVisible();

    await user.click(cancelButton());
    await openConfirm(user);
    expect(detailsButton()).toHaveAttribute("aria-expanded", "false");
  });

  it("[SET-040][SET-041] 開いたときは「やめる」を選び、Enter で送らない", async () => {
    const { user, submit } = setup();
    const button = await openConfirm(user);
    expect(cancelButton()).toHaveFocus();

    await user.keyboard("{Enter}");

    expect(queryConfirmDialog()).not.toBeInTheDocument();
    expect(button).toHaveFocus();
    expect(submit).not.toHaveBeenCalled();
  });

  it.each([
    ["「やめる」", (user: ReturnType<typeof userEvent.setup>) => user.click(cancelButton())],
    ["Esc", (user: ReturnType<typeof userEvent.setup>) => user.keyboard("{Escape}")],
    ["背景のクリック", (user: ReturnType<typeof userEvent.setup>) => user.click(confirmDialog().parentElement!)],
  ])("[SET-041] %s で取りやめると送らず、設定画面は残り、提出のボタンに戻る", async (_, cancel) => {
    const { user, submit, onClose } = setup();
    const button = await openConfirm(user);

    await cancel(user);

    expect(queryConfirmDialog()).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "設定" })).toBeInTheDocument();
    expect(button).toBeEnabled();
    expect(button).toHaveFocus();
    expect(submit).not.toHaveBeenCalled();

    await user.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("[SET-034][SET-035] 変換中の Esc では、確認も設定画面も閉じない", async () => {
    const { user, onClose } = setup();
    await openConfirm(user);

    fireEvent.keyDown(cancelButton(), { key: "Escape", isComposing: true });
    fireEvent.keyDown(cancelButton(), { key: "Escape", keyCode: 229 });

    expect(confirmDialog()).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("[SET-042] 提出のボタンの Enter を押し続けても、確認は開いたまま残る", async () => {
    const { user, submit } = setup();
    const button = await submitButton();
    button.focus();

    await user.keyboard("{Enter>4/}");

    expect(confirmDialog()).toBeInTheDocument();
    expect(cancelButton()).toHaveFocus();
    expect(submit).not.toHaveBeenCalled();
  });

  it("[SET-042] 「やめる」の Enter を押し続けても、確認を開き直さない", async () => {
    const { user, submit } = setup();
    const button = await openConfirm(user);

    await user.keyboard("{Enter>2/}");

    expect(queryConfirmDialog()).not.toBeInTheDocument();
    expect(button).toHaveFocus();
    expect(submit).not.toHaveBeenCalled();
  });

  it("[SET-010][SET-041][SET-042] Esc を押し続けても、閉じるのは確認だけ", async () => {
    const { user, onClose } = setup();
    await openConfirm(user);

    await user.keyboard("{Escape>4/}");

    expect(queryConfirmDialog()).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it.each(["Enter", " ", "Escape"])(
    "[SET-042] 確認を開いている間は、「%s」のくり返しの入力を止める",
    async (key) => {
      const { user, onClose } = setup();
      await openConfirm(user);

      // false は、ボタンを押す既定の動きが取り消されたことを示す
      expect(fireEvent.keyDown(cancelButton(), { key, repeat: true })).toBe(false);

      expect(confirmDialog()).toBeInTheDocument();
      expect(onClose).not.toHaveBeenCalled();
    },
  );

  it("[SET-041] 取りやめると、前の提出の番号に戻る", async () => {
    const { user, submit } = setup();
    await openConfirm(user);
    await user.click(sendButton());
    expect(await screen.findByText(RESULT.id)).toBeInTheDocument();

    await openConfirm(user);
    await user.keyboard("{Escape}");

    expect(screen.getByText(RESULT.id)).toBeInTheDocument();
    expect(submit).toHaveBeenCalledOnce();
  });

  it("[SET-037][SET-049] 確認は 1 つだけ開き、ダブルクリックの 2 回目の背景クリックでは閉じない", async () => {
    const { user } = setup();
    const button = await openConfirm(user);
    expect(button).toBeDisabled();
    await user.click(button);
    fireEvent.mouseDown(confirmDialog().parentElement!, { detail: 2 });

    expect(screen.getAllByRole("dialog", { name: TITLE })).toHaveLength(1);
  });

  it("[SET-049] 「送る」を続けて押しても 1 回だけ送る", async () => {
    const { user, submit } = setup(() => new Promise(() => undefined));
    await openConfirm(user);
    const send = sendButton();

    act(() => {
      send.click();
      send.click();
    });

    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(queryConfirmDialog()).not.toBeInTheDocument();
  });

  it("[SET-038] 「送る」の後は、フォーカスを設定画面に残す", async () => {
    const { user } = setup(() => new Promise(() => undefined));
    const button = await openConfirm(user);

    await user.click(sendButton());

    expect(button).toBeDisabled();
    expect(screen.getByRole("dialog", { name: "設定" })).toHaveFocus();
  });

  it("[SET-041] 確認中に設定画面を閉じると送らず、開き直すと押せる", async () => {
    const { user, submit, setOpen } = setup();
    await openConfirm(user);

    setOpen(false);
    setOpen(true);

    expect(queryConfirmDialog()).not.toBeInTheDocument();
    expect(await submitButton()).toBeEnabled();
    expect(submit).not.toHaveBeenCalled();
  });

  it("[SET-016] 確認の後にオフラインになっていたら、送らない", async () => {
    const { user, submit } = setup();
    const button = await openConfirm(user);
    const online = vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
    try {
      expect(confirmDialog()).toBeInTheDocument();
      await user.click(sendButton());

      expect(screen.getByText(DEBUG_LOG_SUBMIT_OFFLINE)).toBeInTheDocument();
      expect(queryConfirmDialog()).not.toBeInTheDocument();
      expect(button).toHaveFocus();
      expect(submit).not.toHaveBeenCalled();
    } finally {
      online.mockRestore();
    }
  });

  it("[SET-014][SET-036] キーボードだけで詳しい内容を開き、送る・やめるができる", async () => {
    const { user, submit } = setup();
    const button = await submitButton();
    button.focus();
    await user.keyboard("{Enter}");
    const region = () => inConfirm().getByRole("region", { name: "送る内容の説明" });

    // Tab はダイアログの中だけを回る
    await user.tab();
    expect(sendButton()).toHaveFocus();
    await user.tab();
    expect(region()).toHaveFocus();
    await user.tab();
    expect(detailsButton()).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(detailsButton()).toHaveAttribute("aria-expanded", "true");
    await user.tab({ shift: true });
    await user.tab({ shift: true });
    expect(sendButton()).toHaveFocus();
    await user.tab({ shift: true });
    expect(cancelButton()).toHaveFocus();
    await user.keyboard(" ");
    expect(queryConfirmDialog()).not.toBeInTheDocument();
    expect(submit).not.toHaveBeenCalled();

    expect(button).toHaveFocus();
    await user.keyboard("{Enter}");
    await user.tab();
    await user.keyboard("{Enter}");
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
  });
});

describe("ログの提出の確認（アプリ全体）", () => {
  async function openFromApp(backend: MemoryBackend) {
    const user = userEvent.setup();
    render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    await user.click(await screen.findByRole("button", { name: "設定" }));
    await openConfirm(user);
    return user;
  }

  type User = ReturnType<typeof userEvent.setup>;
  const clickInSettings = (user: User, name: string) =>
    user.click(within(screen.getByRole("dialog", { name: "設定" })).getByRole("button", { name }));

  it.each([
    [TITLE, async (user: User) => void (await openConfirm(user))],
    ["ヘルプ", (user: User) => clickInSettings(user, "使い方")],
    ["拡張機能の入れ方", (user: User) => clickInSettings(user, "拡張機能を入れる")],
  ])(
    "[SET-010][SET-041] 「%s」の外側をダブルクリックしても、設定画面と保存していない入力が残る",
    async (name, open) => {
      const user = userEvent.setup();
      render(
        <BackendContext.Provider value={createMemoryBackend({ seed: true })}>
          <App />
        </BackendContext.Provider>,
      );
      await user.click(await screen.findByRole("button", { name: "設定" }));
      const myName = await screen.findByLabelText(/議事録での自分の呼び名/);
      await user.type(myName, "保存していない名前");
      await open(user);
      const settings = screen.getByRole("dialog", { name: "設定" });

      // 1 回目の押下は上の画面を閉じ、2 回目の押下は下にある設定画面の背景に届く
      fireEvent.mouseDown(screen.getByRole("dialog", { name }).parentElement!, { detail: 1 });
      expect(screen.queryByRole("dialog", { name })).not.toBeInTheDocument();
      fireEvent.mouseDown(settings.parentElement!, { detail: 2 });

      expect(screen.getByRole("dialog", { name: "設定" })).toBeInTheDocument();
      expect(myName).toHaveValue("保存していない名前");

      // 設定画面だけを開いているときの 1 回のクリックでは閉じる
      await user.click(settings.parentElement!);
      expect(screen.queryByRole("dialog", { name: "設定" })).not.toBeInTheDocument();
    },
  );

  it("[SET-014] 確認を開いたまま会議を検出して録音のノートが作られても、確認は残り、送らない", async () => {
    const backend = createMemoryBackend({ seed: true });
    await backend.setApiKey("openai", "sk-test");
    const submit = vi.spyOn(backend, "submitDebugLogs");
    const before = (await backend.listNotes()).length;
    await openFromApp(backend);

    await act(async () => {
      backend.setPopup({ kind: "confirmStart", app: "Google Meet", requestId: 1 });
      await backend.answerMeetingConfirm(1, true);
    });

    expect(await backend.listNotes()).toHaveLength(before + 1);
    expect((await backend.getRecordingStatus()).state).toBe("recording");
    expect(confirmDialog()).toBeInTheDocument();
    expect(cancelButton()).toHaveFocus();
    expect(submit).not.toHaveBeenCalled();
  });

  it("[SET-041] ノートを開く通知で設定画面が閉じると送らず、開き直すと押せる", async () => {
    const backend = createMemoryBackend({ seed: true });
    const submit = vi.spyOn(backend, "submitDebugLogs");
    const [note] = await backend.listNotes();
    const user = await openFromApp(backend);
    expect(confirmDialog()).toBeInTheDocument();

    await act(() => backend.openNoteFromPopup(note.id, false));

    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "設定" }));
    expect(await submitButton()).toBeEnabled();
    expect(submit).not.toHaveBeenCalled();
  });

  it("[SET-014] 確認を開いたまま録音が始まって終わっても、確認は残る", async () => {
    const backend = createMemoryBackend({ seed: true });
    await backend.setApiKey("openai", "sk-test");
    const [note] = await backend.listNotes();
    await openFromApp(backend);

    await act(async () => {
      await backend.startRecording(note.id);
    });
    expect((await backend.getRecordingStatus()).state).toBe("recording");
    expect(confirmDialog()).toBeInTheDocument();

    await act(async () => {
      await backend.stopRecording();
    });
    expect((await backend.getRecordingStatus()).state).toBe("idle");
    expect(confirmDialog()).toBeInTheDocument();
    expect(cancelButton()).toHaveFocus();
  });
});
