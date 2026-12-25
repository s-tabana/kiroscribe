import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { App } from "../App";
import { MeetingPopup } from "./MeetingPopup";
import { SettingsDialogWithUpdater } from "../test/SettingsDialogWithUpdater";
import { BackendContext, type Backend } from "../lib/backend";
import { createMemoryBackend, type UpdateDownloadContext } from "../lib/memoryBackend";
import type { UpdateStatus } from "../lib/types";
import {
  createStreamController,
  createUpdateDownloadController,
  immediateUpdateDownload,
} from "../test/memoryBackendControls";

const NOTES = "### 新しい機能\n\n- 話者ごとに名前を付けられます";

interface UpdateBackendOptions {
  confirm?: (message: string) => boolean;
  updateDownload?: (ctx: UpdateDownloadContext) => Promise<void>;
  installGate?: () => Promise<void>;
}

/** 自動更新がオフ（既定。新しいバージョンがあることを知らせるだけ）のバックエンド */
function updateBackend(options: UpdateBackendOptions = {}) {
  return createMemoryBackend({
    seed: true,
    version: "0.2.0",
    confirm: options.confirm ?? (() => true),
    updateDownload: options.updateDownload ?? immediateUpdateDownload,
    installGate: options.installGate,
  });
}

/** 設定で自動更新をオンにしたバックエンド */
function autoUpdateBackend(confirm: (message: string) => boolean = () => true) {
  return createMemoryBackend({
    seed: true,
    version: "0.2.0",
    confirm,
    updateDownload: immediateUpdateDownload,
    settings: { autoUpdate: true },
  });
}

const READY_TEXT = "新しいバージョン 0.3.0 の準備ができました。ウィンドウを閉じると更新します";
/** 設定画面の、更新の知らせの文（自動更新のチェックボックスの説明とは区別する） */
const UPDATE_TEXT = /^新しいバージョン\s/;

function renderWith(backend: Backend, ui: React.ReactElement) {
  render(<BackendContext.Provider value={backend}>{ui}</BackendContext.Provider>);
}

/** 購読の登録が `finish` を呼ぶまで済まない購読にする。登録が済む前のイベントは届かない */
function holdRegistration<A extends unknown[]>(subscribe: (cb: (...args: A) => void) => () => void) {
  let complete = () => undefined as void;
  const held = (cb: (...args: A) => void, onReady?: () => void) => {
    let registered = false;
    const off = subscribe((...args) => registered && cb(...args));
    complete = () => {
      registered = true;
      onReady?.();
    };
    return off;
  };
  return { held, finish: () => act(async () => complete()) };
}

async function about() {
  return (await screen.findByRole("heading", { name: "このアプリについて" })).closest("section") as HTMLElement;
}

async function openAbout(user: ReturnType<typeof userEvent.setup>) {
  await user.click(await screen.findByRole("button", { name: "設定" }));
  return about();
}

describe("設定画面の「このアプリについて」", () => {
  it.each(["最新のバージョンです", "更新を確認できませんでした"])(
    "[UPD-006][UPD-042] 設定画面を開き直すと「%s」が消える",
    async (result) => {
      const user = userEvent.setup();
      const backend = updateBackend();
      if (result === "更新を確認できませんでした") backend.setUpdateCheckError(result);
      renderWith(backend, <App />);
      const section = await openAbout(user);
      await user.click(within(section).getByRole("button", { name: "更新を確認" }));
      expect(await within(section).findByText(result)).toBeInTheDocument();

      await user.keyboard("{Escape}");
      expect(section).not.toBeInTheDocument();
      expect(within(await openAbout(user)).queryByText(result)).not.toBeInTheDocument();
    },
  );

  it("[UPD-006] 新しい版が見つかると「最新のバージョンです」が消える", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    renderWith(backend, <App />);
    const section = await openAbout(user);
    await user.click(within(section).getByRole("button", { name: "更新を確認" }));
    expect(await within(section).findByText("最新のバージョンです")).toBeInTheDocument();

    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    expect(within(section).getByText(UPDATE_TEXT)).toHaveTextContent("新しいバージョン 0.3.0 があります");
    expect(within(section).queryByText("最新のバージョンです")).not.toBeInTheDocument();
  });

  it("[SET-011] バージョンを表示する", async () => {
    renderWith(updateBackend(), <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();
    expect(await within(section).findByText("Kiroscribe 0.2.0")).toBeInTheDocument();
    expect(within(section).getByRole("button", { name: "更新を確認" })).toBeEnabled();
    expect(within(section).getByRole("button", { name: "使い方" })).toBeInTheDocument();
    expect(within(section).getByRole("button", { name: "リリースノート" })).toBeInTheDocument();
    expect(within(section).queryByText(UPDATE_TEXT)).not.toBeInTheDocument();
  });

  it("[UPD-006] 確認の間は、ボタンが「確認中…」になって押せない", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    const status = await backend.getUpdateStatus();
    let finish!: (status: UpdateStatus) => void;
    const check = vi
      .spyOn(backend, "checkForUpdate")
      .mockReturnValue(new Promise<UpdateStatus>((resolve) => { finish = resolve; }));
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();

    await user.click(within(section).getByRole("button", { name: "更新を確認" }));
    const checking = within(section).getByRole("button", { name: "確認中…" });
    expect(checking).toBeDisabled();
    await user.click(checking);
    expect(check).toHaveBeenCalledOnce();

    await act(async () => finish(status));
    expect(within(section).getByRole("button", { name: "更新を確認" })).toBeEnabled();
  });

  it("[UPD-006] 更新を確認して、最新ならそう伝える", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    const check = vi.spyOn(backend, "checkForUpdate");
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();

    await user.click(within(section).getByRole("button", { name: "更新を確認" }));
    expect(check).toHaveBeenCalledOnce();
    expect(await within(section).findByText("最新のバージョンです")).toBeInTheDocument();
    expect(within(section).queryByRole("button", { name: "更新して再起動" })).not.toBeInTheDocument();
  });

  it("[UPD-004][UPD-007][UPD-009][UPD-012] 新しいバージョンがあれば知らせ、確認のうえダウンロードの進み具合を表示して更新する", async () => {
    const user = userEvent.setup();
    const confirm = vi.fn(() => true);
    const download = createUpdateDownloadController();
    // インストール中の表示を確かめ終えるまで、インストールを終えない
    let finishInstall = () => undefined as void;
    const installGate = () => new Promise<void>((resolve) => (finishInstall = resolve));
    const backend = updateBackend({ confirm, updateDownload: download.handler, installGate });
    backend.simulateUpdate("0.3.0", { notes: NOTES });
    const install = vi.spyOn(backend, "installUpdate");
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();

    await user.click(within(section).getByRole("button", { name: "更新を確認" }));
    expect(await within(section).findByText(UPDATE_TEXT)).toHaveTextContent("新しいバージョン 0.3.0 があります");
    expect(within(section).queryByText("最新のバージョンです")).not.toBeInTheDocument();
    // 変更点（リリースノートの本文）も確かめられる
    expect(within(section).getByText("0.3.0 の変更点")).toBeInTheDocument();
    expect(within(section).getByText("話者ごとに名前を付けられます")).toBeInTheDocument();

    await user.click(within(section).getByRole("button", { name: "更新して再起動" }));
    expect(confirm).toHaveBeenCalledOnce();
    expect(confirm.mock.calls[0]).toEqual([expect.stringContaining("Kiroscribe 0.3.0 に更新します")]);
    expect(confirm.mock.calls[0]).toEqual([expect.stringContaining("ダウンロードが終わると")]);

    const progress = await within(section).findByRole("progressbar", { name: "更新のダウンロード" });
    act(() => download.setPercent(50));
    expect(progress).toHaveAttribute("aria-valuenow", "50");
    expect(within(section).getByText(/更新をダウンロードしています/)).toHaveTextContent("50%");
    expect(within(section).getByRole("button", { name: "更新を確認" })).toBeDisabled();

    act(() => download.finish());
    expect(await within(section).findByText(/更新をインストールしています/)).toBeInTheDocument();
    act(() => finishInstall());

    // 実物ではここでアプリが再起動する。プレビュー実装は新しいバージョンになった状態を再現する
    expect(await within(section).findByText("Kiroscribe 0.3.0")).toBeInTheDocument();
    expect(install).toHaveBeenCalledOnce();
    expect(within(section).queryByText(UPDATE_TEXT)).not.toBeInTheDocument();
  });

  it("[UPD-042] 確認できなかったら理由を表示する", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    backend.setUpdateCheckError("更新を確認できませんでした。インターネット接続を確認して、もう一度お試しください");
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();

    await user.click(within(section).getByRole("button", { name: "更新を確認" }));
    expect(await within(section).findByText(/インターネット接続を確認して/)).toHaveClass("error-text");
    expect(within(section).getByRole("button", { name: "更新を確認" })).toBeEnabled();
  });

  it("[UPD-007] 確認ダイアログで取り消したら更新しない", async () => {
    const user = userEvent.setup();
    const backend = updateBackend({ confirm: () => false });
    backend.simulateUpdate("0.3.0", { announce: true });
    const install = vi.spyOn(backend, "installUpdate");
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();

    await user.click(await within(section).findByRole("button", { name: "更新して再起動" }));
    expect(install).not.toHaveBeenCalled();
    expect(within(section).getByText(UPDATE_TEXT)).toBeInTheDocument();
  });
});

describe("サイドバーの更新の知らせ（自動更新がオフ＝既定）", () => {
  it("[UPD-004][UPD-007][UPD-020] 自動確認で新しいバージョンが見つかると表示し、［更新］で更新できる", async () => {
    const user = userEvent.setup();
    const download = createUpdateDownloadController();
    const backend = updateBackend({ updateDownload: download.handler });
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument();

    // Rust 側の自動確認が見つけて、イベントで知らせてくる
    act(() => backend.simulateUpdate("0.3.0", { notes: NOTES, announce: true }));
    const banner = await screen.findByRole("region", { name: "アプリの更新" });
    expect(banner).toHaveTextContent("新しいバージョン 0.3.0 があります");
    // 知らせるだけで、ダウンロードはしない
    expect(within(banner).queryByRole("progressbar")).not.toBeInTheDocument();
    expect(await backend.getUpdateStatus()).toMatchObject({ phase: "idle", ready: false });
    // ウィンドウを閉じても、自動では更新しない
    act(() => backend.setWindowVisible(false));
    act(() => backend.setWindowVisible(true));
    expect(await backend.getAppVersion()).toBe("0.2.0");
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();

    await user.click(within(banner).getByRole("button", { name: "更新" }));
    expect(await within(banner).findByRole("progressbar")).toBeInTheDocument();
    expect(within(banner).queryByRole("button", { name: "更新" })).not.toBeInTheDocument();
    act(() => download.finish());
    await waitFor(() => expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument());
    expect(await backend.getAppVersion()).toBe("0.3.0");
  });

  it("[UPD-004] 設定画面にも同じ状態を表示する", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    renderWith(backend, <App />);
    await screen.findByRole("region", { name: "アプリの更新" });

    await user.click(screen.getByRole("button", { name: "設定" }));
    const section = await about();
    expect(await within(section).findByText(UPDATE_TEXT)).toHaveTextContent("新しいバージョン 0.3.0 があります");
    expect(within(section).getByRole("button", { name: "更新して再起動" })).toBeInTheDocument();
  });

  it("[UPD-008] 録音中は更新を始めず、録音を止めるよう伝える", async () => {
    const user = userEvent.setup();
    const confirm = vi.fn(() => true);
    const backend = updateBackend({ confirm });
    await backend.setApiKey("openai", "sk-test");
    backend.simulateUpdate("0.3.0", { announce: true });
    const install = vi.spyOn(backend, "installUpdate");
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");

    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await waitFor(async () => expect((await backend.getRecordingStatus()).state).toBe("recording"));

    const banner = screen.getByRole("region", { name: "アプリの更新" });
    await user.click(within(banner).getByRole("button", { name: "更新" }));
    expect(await within(banner).findByRole("alert")).toHaveTextContent("録音を停止してから更新してください");
    expect(confirm).not.toHaveBeenCalled();
    expect(install).not.toHaveBeenCalled();

    // 設定画面からも同じ
    await user.click(screen.getByRole("button", { name: "設定" }));
    const section = await about();
    await user.click(await within(section).findByRole("button", { name: "更新して再起動" }));
    expect(await within(section).findByText("録音を停止してから更新してください")).toBeInTheDocument();
    expect(install).not.toHaveBeenCalled();

    // バックエンド側でも断る（画面の確認をすり抜けても、録音は止まらない）
    install.mockRestore();
    await expect(backend.installUpdate()).rejects.toBe("録音を停止してから更新してください");
    expect((await backend.getUpdateStatus()).phase).toBe("idle");
    expect((await backend.getRecordingStatus()).state).toBe("recording");
  });

  it("[UPD-016] ウィンドウを閉じている間に見つかった更新も、ウィンドウに戻ると分かる", async () => {
    const backend = updateBackend();
    // 閉じている間のイベントを受け取れなかった場合
    vi.spyOn(backend, "onUpdateStatus").mockReturnValue(() => undefined);
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument();

    fireEvent.focus(window);
    expect(await screen.findByRole("region", { name: "アプリの更新" })).toHaveTextContent(
      "新しいバージョン 0.3.0 があります",
    );
  });

  it("[UPD-004][UPD-031] 購読の登録が済むまでに状態が変わっても、登録が済んだら最新の状態を表示する", async () => {
    const backend = updateBackend();
    const registration = holdRegistration(backend.onUpdateStatus.bind(backend));
    vi.spyOn(backend, "onUpdateStatus").mockImplementation(registration.held);
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument();

    await registration.finish();
    expect(await screen.findByRole("region", { name: "アプリの更新" })).toHaveTextContent(
      "新しいバージョン 0.3.0 があります",
    );
  });

  it("[UPD-031] 登録が済んでからの読み直しの応答より先に届いた通知を、古い状態で上書きしない", async () => {
    const backend = updateBackend();
    const registration = holdRegistration(backend.onUpdateStatus.bind(backend));
    vi.spyOn(backend, "onUpdateStatus").mockImplementation(registration.held);
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    const old = await backend.getUpdateStatus();
    let respond!: (status: UpdateStatus) => void;
    const pending = new Promise<UpdateStatus>((resolve) => (respond = resolve));
    const read = vi.spyOn(backend, "getUpdateStatus").mockReturnValueOnce(pending);

    await registration.finish();
    expect(read).toHaveBeenCalledOnce();
    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    await act(async () => respond(old));
    expect(screen.getByRole("region", { name: "アプリの更新" })).toHaveTextContent("新しいバージョン 0.3.0 があります");
  });

  it("[POP-013] 会議検出のポップアップには出さない", async () => {
    const backend = updateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    backend.setPopup({ kind: "recording", app: "Google Meet", noteId: "n1", title: "Google Meet 11/21 10:00" });
    renderWith(backend, <MeetingPopup />);
    await screen.findByRole("alertdialog", { name: "会議の自動録音" });
    expect(screen.queryByText(/新しいバージョン/)).not.toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument();
  });
});

describe("自動更新がオンのとき", () => {
  it.each(["サイドバー", "設定画面"])("[UPD-015][UPD-046][UPD-053] %sの［今すぐ更新］で失敗の応答が進み具合の通知より先に届いても理由を残す", async (source) => {
    const user = userEvent.setup();
    const download = vi.fn(immediateUpdateDownload);
    const backend = updateBackend({ updateDownload: download });
    const events = vi.spyOn(backend, "onUpdateStatus");
    const sidebar = source === "サイドバー";
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    act(() => backend.simulateUpdate("0.4.2", { announce: true }));
    const banner = await screen.findByRole("region", { name: "アプリの更新" });
    for (const autoUpdate of [true, false, true]) {
      await act(async () => {
        await backend.saveSettings({ ...(await backend.getSettings()), autoUpdate });
      });
      expect((await backend.getUpdateStatus()).ready).toBe(autoUpdate);
    }

    expect(download).toHaveBeenCalledTimes(2);
    if (!sidebar) await user.click(screen.getByRole("button", { name: "設定" }));
    const area = sidebar ? banner : await about();
    const ready = await backend.getUpdateStatus();
    const notify = (phase: typeof ready.phase, readyToInstall: boolean) => {
      act(() => {
        for (const [listener] of events.mock.calls) listener({ ...ready, phase, ready: readyToInstall });
      });
    };
    const reason = "更新をインストールできませんでした: ファイルを開けません";
    vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(reason);
    await user.click(await within(area).findByRole("button", { name: "今すぐ更新" }));
    expect(await within(area).findByText(reason)).toBeInTheDocument();
    notify("installing", true);
    notify("idle", false);
    expect(within(area).getByText(reason)).toBeInTheDocument();
    expect(within(banner).getByRole("alert")).toHaveTextContent(reason);
    expect(within(area).getByRole("button", { name: sidebar ? "更新" : "更新して再起動" })).toBeEnabled();
    expect(download).toHaveBeenCalledTimes(2);

    // 同じ版の確認後に自動ダウンロードが始まっても、手動での失敗理由は残す。
    if (!sidebar) await user.click(within(area).getByRole("button", { name: "更新を確認" }));
    notify("downloading", false);
    expect(within(area).getByText(reason)).toBeInTheDocument();
    notify("idle", true);
    expect(within(area).getByText(reason)).toBeInTheDocument();
    await act(async () => backend.simulateUpdate("0.4.3", { announce: true }));
    expect(within(area).queryByText(reason)).not.toBeInTheDocument();
  });

  it("[UPD-021][UPD-023][UPD-053] 見つけた更新をダウンロードしておき、ウィンドウを閉じると更新すると知らせる", async () => {
    const user = userEvent.setup();
    const confirm = vi.fn(() => true);
    const backend = autoUpdateBackend(confirm);
    const install = vi.spyOn(backend, "installUpdate");
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");

    act(() => backend.simulateUpdate("0.3.0", { notes: NOTES, announce: true }));
    const banner = await screen.findByRole("region", { name: "アプリの更新" });
    await waitFor(() => expect(banner).toHaveTextContent(READY_TEXT));
    expect(within(banner).queryByRole("progressbar")).not.toBeInTheDocument();
    // ウィンドウを開いている間は、勝手に更新しない
    expect(await backend.getAppVersion()).toBe("0.2.0");
    expect(install).not.toHaveBeenCalled();

    // ［今すぐ更新］で、ダウンロード済みのファイルを使って更新できる
    await user.click(within(banner).getByRole("button", { name: "今すぐ更新" }));
    expect(confirm).toHaveBeenCalledOnce();
    expect(confirm.mock.calls[0]).toEqual([expect.stringContaining("Kiroscribe 0.3.0 に更新します")]);
    expect(confirm.mock.calls[0]).toEqual([expect.not.stringContaining("ダウンロード")]);
    await waitFor(() => expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument());
    expect(install).toHaveBeenCalledOnce();
    expect(await backend.getAppVersion()).toBe("0.3.0");
    // 自分で更新したときは、「更新しました」の知らせは出さない
    expect(await backend.takeUpdateNotice()).toBeNull();
  });

  it("[UPD-021][UPD-023] 設定画面にも同じ状態を表示し、手動の確認で見つけた更新もダウンロードしておく", async () => {
    const user = userEvent.setup();
    const backend = autoUpdateBackend();
    backend.simulateUpdate("0.3.0", { notes: NOTES });
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => undefined} />);
    const section = await about();

    await user.click(within(section).getByRole("button", { name: "更新を確認" }));
    await waitFor(() => expect(within(section).getByText(UPDATE_TEXT)).toHaveTextContent(READY_TEXT));
    expect(within(section).getByRole("button", { name: "今すぐ更新" })).toBeInTheDocument();
    expect(within(section).queryByRole("button", { name: "更新して再起動" })).not.toBeInTheDocument();
    expect(within(section).getByText("0.3.0 の変更点")).toBeInTheDocument();
  });

  it("[UPD-022][UPD-025] ウィンドウを閉じると自動で更新し、次に開いたときに 1 回だけ知らせる", async () => {
    const user = userEvent.setup();
    const confirm = vi.fn(() => true);
    const backend = autoUpdateBackend(confirm);
    const install = vi.spyOn(backend, "installUpdate");
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();

    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    await waitFor(() => expect(screen.getByRole("region", { name: "アプリの更新" })).toHaveTextContent(READY_TEXT));

    // ウィンドウを閉じる（トレイに隠れる）と、確認なしで更新される
    act(() => backend.setWindowVisible(false));
    expect(await backend.getAppVersion()).toBe("0.3.0");
    expect(confirm).not.toHaveBeenCalled();
    expect(install).not.toHaveBeenCalled();
    await waitFor(() => expect(screen.queryByRole("region", { name: "アプリの更新" })).not.toBeInTheDocument());
    // 閉じている間は知らせを受け取らない（開いたときのために取っておく）
    expect(await backend.takeUpdateNotice()).toBeNull();
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();

    // 次にウィンドウを開いたときに知らせる
    act(() => backend.setWindowVisible(true));
    const notice = await screen.findByRole("status", { name: "更新の完了" });
    expect(notice).toHaveTextContent("バージョン 0.3.0 に更新しました");
    expect(within(notice).getByRole("button", { name: "リリースノート" })).toBeInTheDocument();

    // 閉じたら、ウィンドウを開き直しても出さない
    await user.click(within(notice).getByRole("button", { name: "更新の知らせを閉じる" }));
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();
    act(() => backend.setWindowVisible(false));
    act(() => backend.setWindowVisible(true));
    await waitFor(async () => expect(await backend.takeUpdateNotice()).toBeNull());
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();
  });

  it("[UPD-025] 更新の知らせからリリースノートを開ける。知らせは 1 回だけで、画面を作り直しても出ない", async () => {
    const user = userEvent.setup();
    const backend = autoUpdateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    await waitFor(async () => expect((await backend.getUpdateStatus()).ready).toBe(true));
    backend.setWindowVisible(false);
    backend.setWindowVisible(true);

    const first = render(
      <BackendContext.Provider value={backend}>
        <App />
      </BackendContext.Provider>,
    );
    const notice = await screen.findByRole("status", { name: "更新の完了" });
    expect(notice).toHaveTextContent("バージョン 0.3.0 に更新しました");

    await user.click(within(notice).getByRole("button", { name: "リリースノート" }));
    const dialog = await screen.findByRole("dialog", { name: "ヘルプ" });
    expect(within(dialog).getByRole("tab", { name: "リリースノート" })).toHaveAttribute("aria-selected", "true");
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();

    first.unmount();
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();
  });

  it("[UPD-025] 購読の登録が済む前にウィンドウを表示しても、更新の知らせを 1 回だけ出す", async () => {
    const user = userEvent.setup();
    const backend = autoUpdateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    await waitFor(async () => expect((await backend.getUpdateStatus()).ready).toBe(true));
    backend.setWindowVisible(false);
    const registration = holdRegistration(backend.onMainShown.bind(backend));
    vi.spyOn(backend, "onMainShown").mockImplementation(registration.held);
    const take = vi.spyOn(backend, "takeUpdateNotice");
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    expect(take).toHaveBeenCalledOnce();

    act(() => backend.setWindowVisible(true));
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();
    await registration.finish();
    const notice = await screen.findByRole("status", { name: "更新の完了" });
    expect(notice).toHaveTextContent("バージョン 0.3.0 に更新しました");

    await user.click(within(notice).getByRole("button", { name: "更新の知らせを閉じる" }));
    act(() => backend.setWindowVisible(false));
    await act(async () => backend.setWindowVisible(true));
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();
  });

  it("[UPD-025] 出ている更新の知らせは、登録が済んでから読み直しても残り、閉じた後は出ない", async () => {
    const user = userEvent.setup();
    const backend = autoUpdateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    await waitFor(async () => expect((await backend.getUpdateStatus()).ready).toBe(true));
    backend.setWindowVisible(false);
    backend.setWindowVisible(true);
    const registration = holdRegistration(backend.onMainShown.bind(backend));
    vi.spyOn(backend, "onMainShown").mockImplementation(registration.held);
    const take = vi.spyOn(backend, "takeUpdateNotice");
    renderWith(backend, <App />);
    const notice = await screen.findByRole("status", { name: "更新の完了" });

    await registration.finish();
    expect(take).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("status", { name: "更新の完了" })).toBe(notice);

    await user.click(within(notice).getByRole("button", { name: "更新の知らせを閉じる" }));
    expect(screen.queryByRole("status", { name: "更新の完了" })).not.toBeInTheDocument();
  });

  it("[UPD-022] 録音中はウィンドウを閉じても更新せず、録音を止めると更新する", async () => {
    const user = userEvent.setup();
    const backend = autoUpdateBackend();
    await backend.setApiKey("openai", "sk-test");
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    await waitFor(() => expect(screen.getByRole("region", { name: "アプリの更新" })).toHaveTextContent(READY_TEXT));

    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await waitFor(async () => expect((await backend.getRecordingStatus()).state).toBe("recording"));
    act(() => backend.setWindowVisible(false));
    expect(await backend.getAppVersion()).toBe("0.2.0");
    expect((await backend.getRecordingStatus()).state).toBe("recording");

    await act(async () => void (await backend.stopRecording()));
    expect(await backend.getAppVersion()).toBe("0.3.0");
  });

  it("[UPD-053] 準備ができた更新の［今すぐ更新］も、録音中と AI の作成中は断る", async () => {
    const user = userEvent.setup();
    const confirm = vi.fn(() => true);
    const backend = autoUpdateBackend(confirm);
    await backend.setApiKey("openai", "sk-test");
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    const banner = screen.getByRole("region", { name: "アプリの更新" });
    await waitFor(() => expect(banner).toHaveTextContent(READY_TEXT));

    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await waitFor(async () => expect((await backend.getRecordingStatus()).state).toBe("recording"));
    await user.click(within(banner).getByRole("button", { name: "今すぐ更新" }));
    expect(await within(banner).findByRole("alert")).toHaveTextContent("録音を停止してから更新してください");
    expect(confirm).not.toHaveBeenCalled();
    expect((await backend.getRecordingStatus()).state).toBe("recording");
    await act(async () => void (await backend.stopRecording()));

    const busy = "AI が議事録や回答を作成しています。終わってから更新してください";
    vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(busy);
    await user.click(within(banner).getByRole("button", { name: "今すぐ更新" }));
    await waitFor(() => expect(within(banner).getByRole("alert")).toHaveTextContent(busy));
    expect(await backend.getAppVersion()).toBe("0.2.0");
    expect(banner).toHaveTextContent(READY_TEXT);
  });

  it("[UPD-026][UPD-055] 設定でオフにすると、待っている自動の更新をやめて、知らせるだけに戻る", async () => {
    const user = userEvent.setup();
    const backend = autoUpdateBackend();
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    act(() => backend.simulateUpdate("0.3.0", { announce: true }));
    const banner = await screen.findByRole("region", { name: "アプリの更新" });
    await waitFor(() => expect(banner).toHaveTextContent(READY_TEXT));

    await user.click(screen.getByRole("button", { name: "設定" }));
    const section = await about();
    await user.click(within(section).getByLabelText(/新しいバージョンを自動でインストールする/));
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(() => expect(banner).toHaveTextContent("新しいバージョン 0.3.0 があります"));
    expect(within(banner).getByRole("button", { name: "更新" })).toBeInTheDocument();
    expect(within(section).getByRole("button", { name: "更新して再起動" })).toBeInTheDocument();

    // ウィンドウを閉じても更新しない
    act(() => backend.setWindowVisible(false));
    act(() => backend.setWindowVisible(true));
    expect(await backend.getAppVersion()).toBe("0.2.0");

    // オンに戻すと、またダウンロードして待つ
    await user.click(within(section).getByLabelText(/新しいバージョンを自動でインストールする/));
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(() => expect(banner).toHaveTextContent(READY_TEXT));
  });
});

describe("更新を始められないとき・失敗したとき", () => {
  it("[UPD-008][UPD-048] 更新の失敗後に録音中に再試行するとサイドバーに録音停止の案内を優先して表示する", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    await backend.setApiKey("openai", "sk-test");
    backend.simulateUpdate("0.3.0", { announce: true });
    const reason = "更新をインストールできませんでした: ファイルを開けません";
    const install = vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(reason);
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    const banner = within(await screen.findByRole("region", { name: "アプリの更新" }));
    await user.click(banner.getByRole("button", { name: "更新" }));
    expect(await banner.findByRole("alert")).toHaveTextContent(reason);

    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    await waitFor(async () => expect((await backend.getRecordingStatus()).state).toBe("recording"));
    await user.click(banner.getByRole("button", { name: "更新" }));
    expect(banner.getByRole("alert")).toHaveTextContent("録音を停止してから更新してください");
    expect(banner.queryByText(reason)).not.toBeInTheDocument();
    expect(install).toHaveBeenCalledOnce();
  });

  it("[UPD-008][UPD-048] 設定画面から更新を始めるとサイドバーの録音停止の案内が消える", async () => {
    const user = userEvent.setup();
    const download = createUpdateDownloadController();
    const backend = updateBackend({ updateDownload: download.handler });
    await backend.setApiKey("openai", "sk-test");
    backend.simulateUpdate("0.3.0", { announce: true });
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    const banner = within(await screen.findByRole("region", { name: "アプリの更新" }));
    await user.click(banner.getByRole("button", { name: "更新" }));
    const reason = "録音を停止してから更新してください";
    expect(await banner.findByRole("alert")).toHaveTextContent(reason);
    await act(async () => void (await backend.stopRecording()));

    const section = await openAbout(user);
    expect(banner.getByText(reason)).toBeInTheDocument();
    await user.click(within(section).getByRole("button", { name: "更新して再起動" }));
    expect(await banner.findByRole("progressbar")).toBeInTheDocument();
    expect(banner.queryByText(reason)).not.toBeInTheDocument();
    await act(async () => download.finish());
  });

  it("[UPD-048] サイドバーから更新を始めると、サイドバーの録音停止の案内が消える", async () => {
    const user = userEvent.setup();
    const download = createUpdateDownloadController();
    const backend = updateBackend({ updateDownload: download.handler });
    await backend.setApiKey("openai", "sk-test");
    backend.simulateUpdate("0.3.0", { announce: true });
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    await user.click(screen.getByRole("button", { name: "録音を開始" }));
    const banner = within(await screen.findByRole("region", { name: "アプリの更新" }));
    await user.click(banner.getByRole("button", { name: "更新" }));
    const reason = "録音を停止してから更新してください";
    expect(await banner.findByRole("alert")).toHaveTextContent(reason);
    await act(async () => void (await backend.stopRecording()));
    expect(banner.getByText(reason)).toBeInTheDocument();

    await user.click(banner.getByRole("button", { name: "更新" }));
    expect(await banner.findByRole("progressbar")).toBeInTheDocument();
    expect(banner.queryByText(reason)).not.toBeInTheDocument();
    await act(async () => download.finish());
  });

  it("[UPD-015][UPD-046] 確認ダイアログの表示中に版が変わっても失敗理由を両画面に残す", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    let accept!: () => void;
    const answer = new Promise<boolean>((resolve) => {
      accept = () => resolve(true);
    });
    const confirm = vi.spyOn(backend, "confirm").mockReturnValueOnce(answer);
    const reason = "更新をインストールできませんでした: ファイルを開けません";
    const install = vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(reason);
    renderWith(backend, <App />);
    const banner = await screen.findByRole("region", { name: "アプリの更新" });
    await user.click(within(banner).getByRole("button", { name: "更新" }));
    expect(confirm).toHaveBeenCalledOnce();
    expect(install).not.toHaveBeenCalled();
    act(() => backend.simulateUpdate("0.3.1", { announce: true }));
    expect(banner).toHaveTextContent("0.3.1");
    await act(async () => accept());
    expect(install).toHaveBeenCalledOnce();
    expect(within(banner).getByRole("alert")).toHaveTextContent(reason);
    expect(within(await openAbout(user)).getByText(reason)).toBeInTheDocument();
    act(() => backend.simulateUpdate("0.3.2", { announce: true }));
    expect(screen.queryByText(reason)).not.toBeInTheDocument();
  });

  it.each(["録音中", "AI の作成中"])(
    "[UPD-008] %sの断りは設定画面だけに表示し、閉じると消す",
    async (busy) => {
      const user = userEvent.setup();
      const backend = updateBackend();
      const recording = busy === "録音中";
      const reason = recording
        ? "録音を停止してから更新してください"
        : "AI が議事録や回答を作成しています。終わってから更新してください";
      backend.simulateUpdate("0.3.0", { announce: true });
      if (recording) await backend.setApiKey("openai", "sk-test");
      else vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(reason);
      renderWith(backend, <App />);
      await screen.findByDisplayValue("プロダクト定例");
      if (recording) await user.click(screen.getByRole("button", { name: "録音を開始" }));
      const banner = screen.getByRole("region", { name: "アプリの更新" });
      const section = await openAbout(user);
      await user.click(within(section).getByRole("button", { name: "更新して再起動" }));
      expect(await within(section).findByText(reason)).toBeInTheDocument();
      expect(within(banner).queryByText(reason)).not.toBeInTheDocument();
      await user.keyboard("{Escape}");
      expect(section).not.toBeInTheDocument();
      if (recording) await act(async () => void (await backend.stopRecording()));
      expect(within(await openAbout(user)).queryByText(reason)).not.toBeInTheDocument();
    },
  );

  it("[UPD-008] AI が議事録や回答を作成している間は更新を始めない", async () => {
    const user = userEvent.setup();
    const stream = createStreamController();
    const backend = createMemoryBackend({
      seed: true,
      version: "0.2.0",
      confirm: () => true,
      stream: stream.handler,
      updateDownload: immediateUpdateDownload,
    });
    await backend.setApiKey("anthropic", "sk-ant-test");
    backend.simulateUpdate("0.3.0", { announce: true });
    renderWith(backend, <App />);
    await screen.findByDisplayValue("プロダクト定例");
    const noteId = (await backend.listNotes())[0].id;

    await user.click(screen.getByRole("button", { name: "議事録を作成" }));
    await screen.findByRole("region", { name: "議事録" });
    const banner = screen.getByRole("region", { name: "アプリの更新" });
    await user.click(within(banner).getByRole("button", { name: "更新" }));

    expect(await within(banner).findByRole("alert")).toHaveTextContent(
      "AI が議事録や回答を作成しています。終わってから更新してください",
    );
    expect((await backend.getUpdateStatus()).phase).toBe("idle");
    expect(await backend.getAppVersion()).toBe("0.2.0");
    // 知らせは残り、あとで更新できる
    expect(within(banner).getByRole("button", { name: "更新" })).toBeInTheDocument();
    await act(async () => {
      await backend.cancelAi(noteId, "enhance");
    });
    await waitFor(() => expect(screen.queryByRole("region", { name: "議事録" })).not.toBeInTheDocument());

    const section = await openAbout(user);
    expect(within(section).queryByText(/AI が議事録や回答を作成しています/)).not.toBeInTheDocument();
    const reason = "更新をインストールできませんでした: ファイルを開けません";
    vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(reason);
    await user.click(within(section).getByRole("button", { name: "更新して再起動" }));
    expect(await within(section).findByText(reason)).toBeInTheDocument();
    expect(within(banner).getByRole("alert")).toHaveTextContent(reason);
  });

  it("[UPD-015] 更新に失敗したら理由を知らせ、新しいバージョンの知らせは残して、もう一度試せる", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    const install = vi
      .spyOn(backend, "installUpdate")
      .mockRejectedValueOnce("更新をダウンロードできませんでした。インターネット接続を確認して、もう一度お試しください");
    renderWith(backend, <App />);
    const banner = await screen.findByRole("region", { name: "アプリの更新" });

    await user.click(await within(banner).findByRole("button", { name: "更新" }));
    expect(await within(banner).findByRole("alert")).toHaveTextContent(
      "更新をダウンロードできませんでした。インターネット接続を確認して、もう一度お試しください",
    );
    expect(within(banner).getByText(/新しいバージョン 0\.3\.0/)).toBeInTheDocument();

    await user.click(within(banner).getByRole("button", { name: "更新" }));
    expect(install).toHaveBeenCalledTimes(2);
    await waitFor(async () => expect(await backend.getAppVersion()).toBe("0.3.0"), { timeout: 3000 });
  });

  it("[UPD-046] 失敗の知らせは、次に更新を始めたとき（設定画面から始めたときも）に消える", async () => {
    const user = userEvent.setup();
    const download = createUpdateDownloadController();
    const backend = updateBackend({ updateDownload: download.handler });
    backend.simulateUpdate("0.3.0", { announce: true });
    vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(
      "更新をダウンロードできませんでした。インターネット接続を確認して、もう一度お試しください",
    );
    renderWith(backend, <App />);
    const banner = await screen.findByRole("region", { name: "アプリの更新" });
    await user.click(await within(banner).findByRole("button", { name: "更新" }));
    expect(await within(banner).findByRole("alert")).toHaveTextContent("更新をダウンロードできませんでした");

    // 設定画面の［更新して再起動］から、もう一度始める
    await user.click(screen.getByRole("button", { name: "設定" }));
    const section = await about();
    await user.click(await within(section).findByRole("button", { name: "更新して再起動" }));

    // サイドバーの知らせは、ダウンロードの表示に変わり、前の失敗の文は残らない
    expect(await within(banner).findByRole("progressbar", { name: "更新のダウンロード" })).toBeInTheDocument();
    expect(within(banner).queryByRole("alert")).not.toBeInTheDocument();
    expect(within(banner).queryByText(/更新をダウンロードできませんでした/)).not.toBeInTheDocument();
    act(() => download.finish());
    await waitFor(async () => expect(await backend.getAppVersion()).toBe("0.3.0"), { timeout: 3000 });
  });

  it("[UPD-015] 設定画面でも、失敗の理由（署名を確認できなかった、など）を表示する", async () => {
    const user = userEvent.setup();
    const backend = updateBackend();
    backend.simulateUpdate("0.3.0", { announce: true });
    vi.spyOn(backend, "installUpdate").mockRejectedValueOnce(
      "ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました",
    );
    renderWith(backend, <SettingsDialogWithUpdater onClose={() => {}} />);
    const section = await about();

    await user.click(await within(section).findByRole("button", { name: "更新して再起動" }));

    expect(
      await within(section).findByText("ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました"),
    ).toBeInTheDocument();
    expect(within(section).getByRole("button", { name: "更新して再起動" })).toBeInTheDocument();
    expect(await backend.getAppVersion()).toBe("0.2.0");
  });
});
