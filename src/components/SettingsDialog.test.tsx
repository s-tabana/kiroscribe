import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  DEBUG_LOG_SUBMIT_CONFIRM,
  DEBUG_LOG_SUBMIT_OFFLINE,
  debugBundleFileName,
} from "./SettingsDialog";
import { SettingsDialogWithUpdater } from "../test/SettingsDialogWithUpdater";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import { DEFAULT_SETTINGS } from "../lib/types";
import type { DebugLogStatus, LogSubmission, Settings } from "../lib/types";

function setup(settings: Partial<Settings> = {}) {
  const backend = createMemoryBackend({ settings });
  const setApiKey = vi.spyOn(backend, "setApiKey");
  const saveSettings = vi.spyOn(backend, "saveSettings");
  const onClose = vi.fn();
  openSettingsDialog(backend, onClose);
  return { backend, setApiKey, saveSettings, onClose };
}

function openSettingsDialog(backend: MemoryBackend, onClose: () => void = () => {}) {
  return render(
    <BackendContext.Provider value={backend}>
      <SettingsDialogWithUpdater onClose={onClose} />
    </BackendContext.Provider>,
  );
}

describe("SettingsDialog", () => {
  it("[KEY-001][KEY-002][SEC-001][SEC-003] API キーを保存すると入力欄を空にし、状態だけを表示する", async () => {
    const user = userEvent.setup();
    const { setApiKey } = setup();

    const input = await screen.findByLabelText("Anthropic（Claude） の API キー");
    const field = input.closest(".api-key") as HTMLElement;
    expect(within(field).getByText("未設定")).toBeInTheDocument();

    await user.type(input, "sk-ant-secret");
    await user.click(within(field).getByRole("button", { name: "保存" }));

    expect(setApiKey).toHaveBeenCalledWith("anthropic", "sk-ant-secret");
    expect(await within(field).findByText("設定済み")).toBeInTheDocument();
    expect(input).toHaveValue("");
    expect(screen.queryByDisplayValue("sk-ant-secret")).not.toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Anthropic（Claude） のキーを保存しました");

    await user.click(within(field).getByRole("button", { name: "削除" }));
    expect(setApiKey).toHaveBeenLastCalledWith("anthropic", "");
    expect(await within(field).findByText("未設定")).toBeInTheDocument();
  });

  it("[SET-002][SET-012] 設定を変更して保存できる", async () => {
    const user = userEvent.setup();
    const { saveSettings, backend } = setup();

    const name = await screen.findByLabelText("議事録での自分の呼び名");
    await user.type(name, "田花");
    await user.click(screen.getByLabelText(/相手の声/));
    await user.click(screen.getByRole("button", { name: "設定を保存" }));

    expect(saveSettings).toHaveBeenCalledOnce();
    const saved = await backend.getSettings();
    expect(saved.myName).toBe("田花");
    expect(saved.captureSystemAudio).toBe(false);
    expect(await screen.findByText("設定を保存しました")).toBeInTheDocument();
  });

  it("[SET-009] AI のモデルを 4 つの中から選んで保存できる", async () => {
    const user = userEvent.setup();
    const { backend } = setup();

    const select = await screen.findByLabelText("Claude のモデル");
    expect(select).toHaveValue("claude-opus-5-5");
    const options = within(select).getAllByRole("option") as HTMLOptionElement[];
    expect(options.map((option) => [option.value, option.textContent])).toEqual([
      ["claude-opus-5-5", "Claude Opus 5.5（標準）"],
      ["claude-sonnet-5-5", "Claude Sonnet 5.5（速くて安い）"],
      ["claude-haiku-5-5", "Claude Haiku 5.5（最も速くて安い）"],
      ["claude-fable-5-2", "Claude Fable 5.2（最も高性能・高価）"],
    ]);

    // 値が入っていても、ほかのモデルを選べる
    for (const model of ["claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2"]) {
      await user.selectOptions(select, model);
      await user.click(screen.getByRole("button", { name: "設定を保存" }));
      await waitFor(async () => expect((await backend.getSettings()).claudeModel).toBe(model));
    }
    expect(select).toHaveValue("claude-fable-5-2");
  });

  it("[SET-008] 文字起こしのモデルは gpt-transcribe だけを選べる", async () => {
    const user = userEvent.setup();
    const { backend } = setup();

    const select = await screen.findByLabelText("モデル");
    expect(select).toHaveValue("gpt-transcribe");
    const options = within(select).getAllByRole("option") as HTMLOptionElement[];
    expect(options.map((option) => [option.value, option.textContent])).toEqual([
      ["gpt-transcribe", "gpt-transcribe（標準）"],
    ]);

    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).transcriptionModel).toBe("gpt-transcribe"));
  });

  it("[SET-008][SET-009] 一覧にない Claude のモデルは残し、文字起こしの知らない名前は gpt-transcribe にする", async () => {
    const user = userEvent.setup();
    const { backend, saveSettings } = setup({ claudeModel: "claude-opus-4-8", transcriptionModel: "my-transcriber" });

    const claude = await screen.findByLabelText("Claude のモデル");
    expect(claude).toHaveValue("claude-opus-4-8");
    const options = within(claude).getAllByRole("option") as HTMLOptionElement[];
    expect(options).toHaveLength(5);
    expect(options[4]).toHaveValue("claude-opus-4-8");
    expect(options[4]).toHaveTextContent("claude-opus-4-8");
    const transcription = screen.getByLabelText("モデル");
    expect(transcription).toHaveValue("gpt-transcribe");
    expect(within(transcription).getAllByRole("option")).toHaveLength(1);

    // ほかの設定を変えて保存しても、Claude の知らないモデルは残る。文字起こしは gpt-transcribe のまま
    await user.type(screen.getByLabelText("議事録での自分の呼び名"), "田花");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(() => expect(saveSettings).toHaveBeenCalledOnce());
    const saved = await backend.getSettings();
    expect(saved.claudeModel).toBe("claude-opus-4-8");
    expect(saved.transcriptionModel).toBe("gpt-transcribe");
    expect(saved.myName).toBe("田花");

    // 一覧のモデルに選び直すと、一覧にない値は選択肢から消える
    await user.selectOptions(claude, "claude-sonnet-5-5");
    expect(within(claude).getAllByRole("option")).toHaveLength(4);
  });

  it("[KEY-009] ［キーを発行する］で、それぞれの発行ページを外部ブラウザで開く", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const openExternal = vi.spyOn(backend, "openExternal");

    await user.click(await screen.findByRole("button", { name: "OpenAI のキーを発行する" }));
    expect(openExternal).toHaveBeenLastCalledWith("https://platform.openai.com/api-keys");
    await user.click(screen.getByRole("button", { name: "Anthropic（Claude） のキーを発行する" }));
    expect(openExternal).toHaveBeenLastCalledWith("https://platform.claude.com/settings/keys");
    expect(openExternal).toHaveBeenCalledTimes(2);
    expect(backend.openedUrls).toEqual([
      "https://platform.openai.com/api-keys",
      "https://platform.claude.com/settings/keys",
    ]);
    expect(screen.getAllByRole("button", { name: /のキーを発行する$/ })).toHaveLength(2);
  });

  it("[UPD-019] 自動更新は既定でオフで、オンにして保存できる", async () => {
    const user = userEvent.setup();
    const { saveSettings, backend } = setup();

    const auto = await screen.findByLabelText(/新しいバージョンを自動でインストールする/);
    expect(auto).not.toBeChecked();
    expect(auto.closest("section")).toHaveAccessibleName("このアプリについて");
    expect(screen.getByText(/オフのときは、新しいバージョンがあることだけを知らせます/)).toBeInTheDocument();

    await user.click(auto);
    expect(auto).toBeChecked();
    // ［設定を保存］を押すまでは保存しない
    expect((await backend.getSettings()).autoUpdate).toBe(false);
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(saveSettings).toHaveBeenCalledWith(expect.objectContaining({ autoUpdate: true }), false);
    expect(await screen.findByText("設定を保存しました")).toBeInTheDocument();
    expect((await backend.getSettings()).autoUpdate).toBe(true);

    // オフに戻して保存できる
    await user.click(auto);
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).autoUpdate).toBe(false));
  });

  it("[UPD-019] 保存済みの設定がオンなら、チェックが入った状態で開く", async () => {
    setup({ autoUpdate: true });
    expect(await screen.findByLabelText(/新しいバージョンを自動でインストールする/)).toBeChecked();
  });

  it("[SET-010] Esc で閉じる", async () => {
    const user = userEvent.setup();
    const { onClose } = setup();
    await screen.findByText("API キー");
    await user.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalled();
  });
});

describe("SettingsDialog: 初期読み込み中のトレイ操作", () => {
  function delaySubscription(backend: MemoryBackend) {
    const subscribe = backend.onSettingsChanged;
    let register!: () => void;
    const ready = new Promise<void>((resolve) => { register = resolve; });
    const unsubscribe = vi.fn();
    vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
      await ready;
      unsubscribe.mockImplementation(await subscribe(cb));
      return unsubscribe;
    });
    return { register, unsubscribe };
  }

  it("[TRY-004] 通知の登録前に切り替えた値を読み込んで保存する", async () => {
    const backend = createMemoryBackend();
    const { register, unsubscribe } = delaySubscription(backend);
    const read = vi.spyOn(backend, "getSettings");
    const { unmount } = openSettingsDialog(backend);
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect(read).not.toHaveBeenCalled();
    await act(async () => register());
    expect(screen.getByLabelText(/会議を検出したら自動で録音/)).not.toBeChecked();
    await userEvent.click(screen.getByRole("button", { name: "設定を保存" }));
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    unmount();
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it("[TRY-004] 読み込み開始前の古い通知より、読み込んだ値を優先する", async () => {
    const backend = createMemoryBackend();
    vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
      cb({ ...DEFAULT_SETTINGS, autoRecordMeetings: false });
      return () => {};
    });
    await act(async () => { openSettingsDialog(backend); });
    expect(screen.getByLabelText(/会議を検出したら自動で録音/)).toBeChecked();
  });

  it("[TRY-004] 登録中に閉じたときは登録後に通知を解除し、読み込みを開始しない", async () => {
    const backend = createMemoryBackend();
    const { register, unsubscribe } = delaySubscription(backend);
    const read = vi.spyOn(backend, "getSettings");
    openSettingsDialog(backend).unmount();
    await act(async () => register());
    expect(unsubscribe).toHaveBeenCalledOnce();
    expect(read).not.toHaveBeenCalled();
  });

  it("[TRY-004][SET-013] 読み込みに失敗したら通知を解除し、設定を保存できない状態を保つ", async () => {
    const backend = createMemoryBackend();
    const { register, unsubscribe } = delaySubscription(backend);
    vi.spyOn(backend, "getApiKeyStatus").mockRejectedValue("キーの状態を取得できませんでした");
    const { unmount } = openSettingsDialog(backend);
    await act(async () => register());
    expect(screen.getByRole("status")).toHaveTextContent("キーの状態を取得できませんでした");
    expect(unsubscribe).toHaveBeenCalledOnce();
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeDisabled();
    unmount();
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it.each([
    { count: 1, expected: false },
    { count: 2, expected: true },
  ])("[TRY-004] 応答前に $count 回切り替えると、最後の値を表示して保存する", async ({ count, expected }) => {
    const backend = createMemoryBackend();
    const save = vi.spyOn(backend, "saveSettings");
    let respond!: (settings: Settings) => void;
    const response = new Promise<Settings>((resolve) => { respond = resolve; });
    const read = vi.spyOn(backend, "getSettings").mockReturnValueOnce(response);
    await act(async () => { openSettingsDialog(backend); });
    expect(read).toHaveBeenCalledOnce();

    await act(async () => {
      for (let i = 0; i < count; i++) await backend.toggleAutoRecordFromTray();
    });
    expect.soft(screen.getByRole("button", { name: "設定を保存" })).toBeDisabled();
    // 通知と異なる接続先とモデルを読み込みの応答で返す。
    await act(async () => respond({
      ...DEFAULT_SETTINGS,
      transcriptionProvider: "custom",
      transcriptionBaseUrl: "https://speech.example.com/v1",
      transcriptionModel: "test-model",
    }));

    const auto = screen.getByLabelText<HTMLInputElement>(/会議を検出したら自動で録音/);
    expect.soft(auto.checked).toBe(expected);
    expect(screen.getByLabelText("接続先")).toHaveValue("custom");
    expect(screen.getByLabelText("OpenAI 互換 API の API キー")).toBeEnabled();
    fireEvent.change(screen.getByLabelText("接続先"), { target: { value: "openai" } });
    fireEvent.change(screen.getByLabelText("接続先"), { target: { value: "custom" } });
    expect(screen.getByLabelText("モデル")).toHaveValue("test-model");
    await userEvent.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(save).toHaveBeenCalledWith(expect.objectContaining({
      autoRecordMeetings: expected,
      transcriptionProvider: "custom",
      transcriptionModel: "test-model",
    }), false);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(expected);
  });
});

describe("SettingsDialog: 保存中の操作", () => {
  const auto = () => screen.getByLabelText(/会議を検出したら自動で録音/);
  const name = () => screen.getByLabelText("議事録での自分の呼び名");
  const save = () => fireEvent.click(screen.getByRole("button", { name: "設定を保存" }));

  async function startSave(
    edit?: () => void,
    backend = createMemoryBackend({ settings: { transcriptionProvider: "openrouter", transcriptionModel: "first" } }),
  ) {
    const write = backend.saveSettings;
    let finish!: () => void;
    const waiting = new Promise<void>((resolve) => { finish = resolve; });
    const request = vi.spyOn(backend, "saveSettings").mockImplementationOnce(async (...args) => {
      await waiting;
      return write(...args);
    });
    const { unmount } = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    edit?.();
    save();
    expect(request).toHaveBeenCalledOnce();
    return { backend, finish, unmount, request };
  }

  function captureNotice(backend: MemoryBackend) {
    const listen = backend.onSettingsChanged;
    let notify!: (settings: Settings) => void;
    vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
      notify = cb;
      return listen(cb);
    });
    return (autoRecordMeetings: boolean) => notify({ ...DEFAULT_SETTINGS, autoRecordMeetings });
  }

  function pauseRead(backend: MemoryBackend) {
    const read = backend.getSettings;
    let resume!: () => void;
    const wait = new Promise<void>((resolve) => { resume = resolve; });
    const requests = vi.spyOn(backend, "getSettings").mockImplementationOnce(async () => {
      const snapshot = await read();
      await wait;
      return snapshot;
    });
    return { requests, resume };
  }

  it.each(["読み込み", "キー保存"])("[KEY-001][TRY-004] 初回読み込みとキー保存の両方を待つ（%sが先）", async (first) => {
    const backend = createMemoryBackend();
    const { requests, resume } = pauseRead(backend);
    const saveSettings = vi.spyOn(backend, "saveSettings");
    const write = backend.setApiKey;
    let finish!: () => void;
    vi.spyOn(backend, "setApiKey").mockImplementationOnce(async (...args) => {
      await new Promise<void>((resolve) => { finish = resolve; });
      return write(...args);
    });
    await act(async () => { openSettingsDialog(backend); });
    const key = screen.getByLabelText("Anthropic（Claude） の API キー");
    const field = within(key.closest(".api-key") as HTMLElement);
    change("Anthropic（Claude） の API キー", "test-key");
    fireEvent.click(field.getByRole("button", { name: "保存" }));
    if (first === "読み込み") {
      await act(async () => resume());
      expect.soft(screen.getByRole("button", { name: "設定を保存" })).toBeDisabled();
      expect.soft(field.getByRole("button", { name: "保存" })).toBeDisabled();
      save();
      expect.soft(saveSettings).not.toHaveBeenCalled();
    } else {
      await act(async () => finish());
    }
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect.soft(requests).toHaveBeenCalledOnce();
    await act(async () => first === "読み込み" ? finish() : resume());
    expect(auto()).not.toBeChecked();
    expect(requests).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
  });

  it("[TRY-004] 開き直した後に前の書き込みより先にトレイでオフにすると再保存でもオフを保つ", async () => {
    const { backend, finish, unmount, request } = await startSave();
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    fireEvent.click(auto());
    fireEvent.click(auto());
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    await act(async () => finish());
    expect.soft(auto()).not.toBeChecked();
    change("議事録での自分の呼び名", "試験用");
    await act(async () => { save(); });
    expect.soft(request).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: false }), false);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it.each(["保存", "開き直した後の読み直し", "保存失敗後の読み直し"])(
    "[TRY-004] %sの応答よりトレイの通知が遅れても再保存で自動録音を戻さない",
    async (step) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: true } });
      const listen = backend.onSettingsChanged;
      let deliver!: () => void;
      vi.spyOn(backend, "onSettingsChanged").mockImplementation((cb) =>
        listen((settings) => { deliver = () => cb(settings); }),
      );
      const write = backend.saveSettings;
      const fails = step === "保存失敗後の読み直し";
      let finish!: () => void;
      const request = vi.spyOn(backend, "saveSettings").mockImplementationOnce(async (...args) => {
        await new Promise<void>((resolve) => { finish = resolve; });
        if (fails) throw "入力エラー";
        return write(...args);
      });
      const { unmount } = openSettingsDialog(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      change("議事録での自分の呼び名", "保存前");
      if (fails) fireEvent.click(auto());
      save();
      expect(request).toHaveBeenCalledWith(expect.anything(), fails);
      if (step === "開き直した後の読み直し") {
        unmount();
        await act(async () => { openSettingsDialog(backend); });
      }
      if (!fails) fireEvent.click(auto());
      fireEvent.click(auto());
      expect(auto()).toBeChecked();
      await backend.toggleAutoRecordFromTray();
      await act(async () => finish());
      expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
      if (fails) expect(screen.getByRole("status")).toHaveTextContent("入力エラー");
      await act(async () => deliver());
      expect.soft(auto()).not.toBeChecked();
      expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
      change("議事録での自分の呼び名", "再保存");
      await act(async () => { save(); });
      expect.soft(request).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: false }), false);
      expect(await backend.getSettings()).toMatchObject({ myName: "再保存", autoRecordMeetings: false });
    },
  );

  it("[TRY-004] 開き直す前のトレイの変更を読み直し失敗後も画面と次の保存に反映する", async () => {
    const { backend, finish, unmount, request } = await startSave();
    expect(request).toHaveBeenCalledWith(expect.objectContaining({ autoRecordMeetings: true }), false);
    unmount();
    await backend.toggleAutoRecordFromTray();
    await act(async () => { openSettingsDialog(backend); });
    expect(auto()).not.toBeChecked();
    vi.spyOn(backend, "getApiKeyStatus").mockRejectedValueOnce("キーの取得に失敗しました");
    await act(async () => finish());
    expect(screen.getByRole("status")).toHaveTextContent("キーの取得に失敗しました");
    expect.soft(auto()).not.toBeChecked();
    change("議事録での自分の呼び名", "再保存");
    await act(async () => { save(); });
    expect(request).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: false }), false);
    expect(await backend.getSettings()).toMatchObject({ myName: "再保存", autoRecordMeetings: false });
  });

  it.each(["設定", "API キー"])(
    "[SET-002][KEY-001] 画面を閉じた後に%sの保存が失敗しても設定とキーの状態を読み直さない",
    async (target) => {
      const backend = createMemoryBackend();
      const { unmount } = openSettingsDialog(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      let fail!: () => void;
      const pending = new Promise<never>((_, reject) => { fail = () => reject("保存エラー"); });
      if (target === "設定") {
        const request = vi.spyOn(backend, "saveSettings").mockReturnValueOnce(pending);
        save();
        expect(request).toHaveBeenCalledOnce();
      } else {
        const request = vi.spyOn(backend, "setApiKey").mockReturnValueOnce(pending);
        const key = screen.getByLabelText("Anthropic（Claude） の API キー");
        fireEvent.change(key, { target: { value: "test-key" } });
        fireEvent.click(within(key.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" }));
        expect(request).toHaveBeenCalledOnce();
      }
      unmount();
      const read = vi.spyOn(backend, "getSettings");
      const status = vi.spyOn(backend, "getApiKeyStatus");
      await act(async () => fail());
      expect.soft(read).not.toHaveBeenCalled();
      expect(status).not.toHaveBeenCalled();
    },
  );

  it.each(["キー削除", "開き直した後のキー削除", "開き直した後の読み直し"])(
    "[TRY-004] 書き込み後に%sが失敗しても古い通知で保存開始後の編集を失わない",
    async (failure) => {
      const backend = createMemoryBackend({
        settings: {
          transcriptionProvider: "custom",
          transcriptionBaseUrl: "https://first.example.com/v1",
          transcriptionModel: "test-model",
        },
        failCustomKeyDelete: () => failure !== "開き直した後の読み直し",
      });
      await backend.setApiKey("custom", "test-key");
      const notify = captureNotice(backend);
      const { finish, unmount, request } = await startSave(() => {
        change("接続先 URL", "https://second.example.com/v1");
        fireEvent.click(auto());
      }, backend);
      if (failure !== "キー削除") {
        unmount();
        await act(async () => { openSettingsDialog(backend); });
        fireEvent.click(auto());
      }
      fireEvent.click(auto());
      expect(auto()).toBeChecked();
      act(() => notify(true));
      if (failure === "開き直した後の読み直し") {
        vi.spyOn(backend, "getApiKeyStatus").mockRejectedValueOnce("キー状態の取得失敗");
      }
      await act(async () => finish());
      expect(screen.getByRole("status")).toHaveTextContent(/削除できませんでした|キー状態の取得失敗/);
      expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
      expect(auto()).toBeChecked();
      await act(async () => { save(); });
      expect(request).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: true }), true);
      expect((await backend.getSettings()).autoRecordMeetings).toBe(true);
    },
  );

  it("[TRY-004] 確認済みの通知を次の保存で読み直さない", async () => {
    const backend = createMemoryBackend();
    await act(async () => { openSettingsDialog(backend); });
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect(auto()).not.toBeChecked();
    const read = vi.spyOn(backend, "getSettings");
    await act(async () => { save(); });
    expect(read).not.toHaveBeenCalled();
  });

  it.each(["トレイの切り替え", "設定の保存"])("[TRY-004] %sで編集が確定した後の保存失敗では読み直した値を表示する", async (action) => {
    const backend = createMemoryBackend();
    backend.onSettingsChanged = async () => () => {};
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    fireEvent.click(auto());
    if (action === "トレイの切り替え") {
      await backend.toggleAutoRecordFromTray();
      await act(async () => notify(false));
    } else {
      await act(async () => { save(); });
    }
    expect(auto()).not.toBeChecked();
    await backend.toggleAutoRecordFromTray();
    vi.spyOn(backend, "saveSettings").mockRejectedValueOnce("入力エラー");
    await act(async () => { save(); });
    expect(auto()).toBeChecked();
  });

  it("[SET-002] 同じ接続先でモデル名だけを保存中に開き直すと未編集の欄に保存値を表示する", async () => {
    const { backend, finish, unmount } = await startSave(() => change("モデル", "saved"));
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    expect(screen.getByLabelText("モデル")).toHaveValue("first");
    await act(async () => finish());
    expect(screen.getByLabelText("モデル")).toHaveValue("saved");
    await act(async () => { save(); });
    expect((await backend.getSettings()).transcriptionModel).toBe("saved");
  });

  it.each(["確認", "保存"])("[TRY-004] トレイの通知後に%sの応答を待つ間に編集した値は次の保存まで残す", async (during) => {
    const backend = createMemoryBackend();
    let finish: () => void;
    if (during === "保存") {
      ({ finish } = await startSave(undefined, backend));
    } else {
      await act(async () => { openSettingsDialog(backend); });
      finish = pauseRead(backend).resume;
    }
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    fireEvent.click(auto());
    fireEvent.click(auto());
    await act(async () => finish());
    expect(auto()).toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    await act(async () => { save(); });
    expect((await backend.getSettings()).autoRecordMeetings).toBe(true);
  });

  it("[TRY-004] 保存後の通知の確認が終わるまで次の保存を待つ", async () => {
    const { backend, finish } = await startSave();
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    const { resume } = pauseRead(backend);
    await act(async () => finish());
    expect(screen.getByRole("button", { name: "保存中…" })).toBeDisabled();
    await act(async () => resume());
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
  });

  it("[SET-002] 保存で補った既定のモデル名は接続先を往復しても表示する", async () => {
    const { finish } = await startSave(() => change("モデル", ""));
    await act(async () => finish());
    change("接続先", "openai");
    change("接続先", "openrouter");
    expect(screen.getByLabelText("モデル")).toHaveValue("openai/gpt-transcribe");
  });

  it("[TRY-004] 保存前に始めた確認の応答では保存後の確認待ちを解除しない", async () => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    const { requests, resume } = pauseRead(backend);
    act(() => notify(true));
    let finish!: (settings: Settings) => void;
    requests.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    await act(async () => { save(); });
    await act(async () => resume());
    expect(screen.getByRole("button", { name: "保存中…" })).toBeDisabled();
    await act(async () => finish(DEFAULT_SETTINGS));
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
  });

  it("[TRY-004] 開き直した後の読み直しに失敗しても未編集なら前の画面で保存した値を表示する", async () => {
    const { backend, finish, unmount, request } = await startSave(() => fireEvent.click(auto()));
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    vi.spyOn(backend, "getApiKeyStatus").mockRejectedValueOnce("キー状態の取得失敗");
    await act(async () => finish());
    expect(auto()).not.toBeChecked();
    await act(async () => { save(); });
    expect(request).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: false }), false);
  });

  it("[TRY-004] 保存中に自動録音を戻した後の古い通知では送信値と比較する", async () => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    const { finish, request } = await startSave(() => fireEvent.click(auto()), backend);
    fireEvent.click(auto());
    act(() => notify(true));
    await act(async () => finish());
    expect(auto()).toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    await act(async () => { save(); });
    expect(request).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: true }), true);
  });

  it("[SET-002] 保存が終わってから開き直すと読み込みは1回で済む", async () => {
    const { backend, finish, unmount } = await startSave();
    await act(async () => finish());
    unmount();
    const read = vi.spyOn(backend, "getSettings");
    await act(async () => { openSettingsDialog(backend); });
    expect(read).toHaveBeenCalledOnce();
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
  });

  it.each([true, false])("[TRY-004] 初回の読み込み中の古い通知をまとめて確認する（初期値 %s）", async (initial) => {
    const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
    let checked = initial;
    const stop = await backend.onSettingsChanged((value) => { checked = value.autoRecordMeetings; });
    await backend.toggleAutoRecordFromTray();
    await backend.toggleAutoRecordFromTray();
    stop();
    const notify = captureNotice(backend);
    const { requests, resume } = pauseRead(backend);
    await act(async () => { openSettingsDialog(backend); });
    act(() => {
      notify(initial);
      notify(!initial);
    });
    expect(requests).toHaveBeenCalledOnce();
    await act(async () => resume());
    expect(checked).toBe(initial);
    expect(auto()).toHaveProperty("checked", checked);
    expect(requests).toHaveBeenCalledTimes(2);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(checked);
  });

  it.each(["保存中", "失敗後の読み直し中", "通知の確認中"])(
    "[TRY-004] 保存失敗と古い通知が重なっても再保存で自動録音を変更しない（%s）",
    async (timing) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: false } });
      const notify = captureNotice(backend);
      await act(async () => { openSettingsDialog(backend); });
      let fail!: () => void;
      const write = vi.spyOn(backend, "saveSettings").mockImplementationOnce(() =>
        new Promise((_, reject) => { fail = () => reject("入力エラー"); }),
      );
      const { requests, resume } = pauseRead(backend);
      if (timing === "通知の確認中") await act(async () => notify(true));
      save();
      if (timing === "保存中") act(() => notify(true));
      await act(async () => fail());
      if (timing === "失敗後の読み直し中") act(() => notify(true));
      expect(screen.getByRole("status")).toHaveTextContent("入力エラー");
      await act(async () => resume());
      expect.soft(auto()).not.toBeChecked();
      expect(requests).toHaveBeenCalledTimes(timing === "保存中" ? 1 : 2);
      expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
      await act(async () => { save(); });
      expect(write).toHaveBeenLastCalledWith(expect.anything(), false);
      expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    },
  );

  it("[TRY-004] 保存失敗後も古い通知で編集を失わず再保存できる", async () => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    const write = vi.spyOn(backend, "saveSettings").mockRejectedValueOnce("入力エラー");
    fireEvent.click(auto());
    await act(async () => {
      save();
      notify(true);
    });
    expect(auto()).not.toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(true);
    await act(async () => { save(); });
    expect(write).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: false }), true);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it("[TRY-004] 開き直して保存結果を読み直した後の通知も確認する", async () => {
    const { backend, finish, unmount } = await startSave(() => fireEvent.click(auto()));
    unmount();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    await act(async () => finish());
    const read = vi.spyOn(backend, "getSettings");
    await act(async () => notify(true));
    expect(read).toHaveBeenCalledOnce();
    expect(auto()).not.toBeChecked();
  });

  it("[TRY-004] 通知の確認中に再び切り替えたら最後の読み込みだけを反映する", async () => {
    const { backend } = setup();
    await screen.findByLabelText("議事録での自分の呼び名");
    const { resume } = pauseRead(backend);
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect(auto()).toBeChecked();
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    await act(async () => resume());
    expect(auto()).toBeChecked();
  });

  it.each(["編集前", "編集後"])("[TRY-004] 古い通知では編集を保ち、新しい切り替えを反映する（通知は%s）", async (when) => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    const { resume } = pauseRead(backend);
    if (when === "編集前") act(() => notify(false));
    fireEvent.click(auto());
    if (when === "編集後") act(() => notify(true));
    await act(async () => resume());
    expect(auto()).not.toBeChecked();
    fireEvent.click(auto());
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect(auto()).not.toBeChecked();
  });

  it.each([false, true])("[TRY-004] 通知の確認に失敗したときは最後の通知の値を表示する（通知 %s）", async (value) => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    if (value) fireEvent.click(auto());
    vi.spyOn(backend, "getSettings").mockRejectedValueOnce("読み込みエラー");
    await act(async () => notify(value));
    expect(auto()).toHaveProperty("checked", value);
  });

  it("[TRY-004] 保存失敗後は未編集の自動録音を保存値に合わせる", async () => {
    const backend = createMemoryBackend();
    vi.spyOn(backend, "onSettingsChanged").mockResolvedValue(() => {});
    await act(async () => { openSettingsDialog(backend); });
    await backend.toggleAutoRecordFromTray();
    const write = vi.spyOn(backend, "saveSettings").mockRejectedValueOnce("入力エラー");
    await act(async () => { save(); });
    expect(auto()).not.toBeChecked();
    await act(async () => { save(); });
    expect(write).toHaveBeenLastCalledWith(expect.anything(), false);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it.each([true, false])("[TRY-004] キー保存中の通知も完了後にまとめて確認する（成功 %s）", async (success) => {
    const backend = createMemoryBackend();
    await act(async () => { openSettingsDialog(backend); });
    const read = vi.spyOn(backend, "getSettings");
    const write = backend.setApiKey;
    let finish!: () => void;
    vi.spyOn(backend, "setApiKey").mockImplementationOnce(async (...args) => {
      await new Promise<void>((resolve) => { finish = resolve; });
      if (!success) throw new Error("キーの保存失敗");
      return write(...args);
    });
    const key = screen.getByLabelText("Anthropic（Claude） の API キー");
    fireEvent.change(key, { target: { value: "test-key" } });
    fireEvent.click(within(key.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" }));
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect(read).not.toHaveBeenCalled();
    await act(async () => finish());
    expect(read).toHaveBeenCalledOnce();
    expect(auto()).not.toBeChecked();
  });

  it("[TRY-004] 保存前に開始した通知の確認結果で保存後の表示を戻さない", async () => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    const { requests, resume } = pauseRead(backend);
    act(() => notify(true));
    fireEvent.click(auto());
    let finish!: (settings: Settings) => void;
    requests.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    await act(async () => { save(); });
    expect(requests).toHaveBeenCalledTimes(2);
    await act(async () => resume());
    expect(auto()).not.toBeChecked();
    await act(async () => finish({ ...DEFAULT_SETTINGS, autoRecordMeetings: false }));
    expect(auto()).not.toBeChecked();
  });

  it("[TRY-004] 初回の読み込みに失敗しても通知を確認し、設定の保存は無効に保つ", async () => {
    const backend = createMemoryBackend();
    const notify = captureNotice(backend);
    const { requests, resume } = pauseRead(backend);
    vi.spyOn(backend, "getApiKeyStatus").mockImplementationOnce(async () => {
      notify(false);
      resume();
      throw new Error("キーの読み込み失敗");
    });
    await act(async () => { openSettingsDialog(backend); });
    expect(requests).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeDisabled();
    expect(screen.getByRole("status")).toHaveTextContent("キーの読み込み失敗");
  });

  it.each([false, true])("[TRY-004] 開き直して編集した後は前の保存とトレイの変更を区別する（トレイ操作 %s）", async (tray) => {
    const backend = createMemoryBackend();
    const write = backend.saveSettings;
    let finish!: () => void;
    const wait = new Promise<void>((resolve) => { finish = resolve; });
    vi.spyOn(backend, "saveSettings").mockImplementationOnce(async (...args) => {
      if (!tray) await wait;
      const saved = await write(...args);
      await wait;
      return saved;
    });
    const first = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    if (!tray) fireEvent.click(auto());
    await act(async () => { save(); });
    first.unmount();
    const notify = captureNotice(backend);
    await act(async () => { openSettingsDialog(backend); });
    fireEvent.click(auto());
    fireEvent.click(auto());
    expect(auto()).toBeChecked();
    if (tray) await act(async () => { await backend.toggleAutoRecordFromTray(); });
    else act(() => notify(true));
    await act(async () => finish());
    expect(auto()).toHaveProperty("checked", !tray);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it("[TRY-004] 通知の直後に再描画を待たず保存しても、トレイのオフを保つ", async () => {
    const { backend, saveSettings } = setup();
    await screen.findByLabelText("議事録での自分の呼び名");
    await act(async () => {
      await backend.toggleAutoRecordFromTray();
      save();
    });
    expect(saveSettings).toHaveBeenCalledWith(expect.anything(), false);
    expect(auto()).not.toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it.each([false, true])("[TRY-004] 保存中の古い通知の後は読み直した値か、その後の編集を表示する（編集 %s）", async (edit) => {
    const backend = createMemoryBackend();
    let notify!: (settings: Settings) => void;
    vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
      notify = cb;
      return () => {};
    });
    const write = backend.saveSettings;
    let finish!: () => void;
    vi.spyOn(backend, "saveSettings").mockImplementationOnce(async (...args) => {
      const result = await write(...args);
      await new Promise<void>((resolve) => { finish = resolve; });
      return result;
    });
    openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    fireEvent.click(auto());
    await act(async () => { save(); });
    act(() => notify(DEFAULT_SETTINGS));
    if (edit) {
      expect(auto()).not.toBeChecked();
      fireEvent.click(auto());
    }
    await act(async () => finish());
    expect(auto()).toHaveProperty("checked", edit);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    await act(async () => { save(); });
    expect((await backend.getSettings()).autoRecordMeetings).toBe(edit);
  });

  it("[TRY-004] 保存完了の応答より後に古い通知が届いても保存値を表示する", async () => {
    const backend = createMemoryBackend();
    let notify!: (settings: Settings) => void;
    vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
      notify = cb;
      return () => {};
    });
    openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    fireEvent.click(auto());
    await act(async () => { save(); });
    await act(async () => notify(DEFAULT_SETTINGS));
    expect(auto()).not.toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it("[TRY-004] 書き込みの前にトレイでオフにすると、保存後もオフになる", async () => {
    const { backend, finish } = await startSave();
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    await act(async () => finish());
    expect(auto()).not.toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it("[TRY-004] 画面でオフにした場合は変更を指定し、保存中にオンに戻した編集も残す", async () => {
    const { backend, finish, request } = await startSave(() => fireEvent.click(auto()));
    fireEvent.click(auto());
    await act(async () => finish());
    expect(request).toHaveBeenCalledWith(expect.objectContaining({ autoRecordMeetings: false }), true);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    expect(auto()).toBeChecked();
    await act(async () => { save(); });
    expect((await backend.getSettings()).autoRecordMeetings).toBe(true);
  });

  it("[SET-002] 保存中に変えた呼び名と接続先ごとのモデル名を次の保存まで残す", async () => {
    const { backend, finish } = await startSave();
    fireEvent.change(name(), { target: { value: "試験用" } });
    fireEvent.change(screen.getByLabelText("モデル"), { target: { value: "second" } });
    fireEvent.change(screen.getByLabelText("接続先"), { target: { value: "openai" } });
    await act(async () => finish());
    expect.soft(name()).toHaveValue("試験用");
    expect.soft(screen.getByLabelText("接続先")).toHaveValue("openai");
    fireEvent.change(screen.getByLabelText("接続先"), { target: { value: "openrouter" } });
    expect(screen.getByLabelText("モデル")).toHaveValue("second");
    await act(async () => { save(); });
    expect(await backend.getSettings()).toMatchObject({ myName: "試験用", transcriptionModel: "second" });
  });

  it.each([{ toggle: false }, { toggle: true }])("[SET-002][TRY-004] 保存中に開き直してから設定とキーの状態を読む（トレイ操作 $toggle）", async ({ toggle }) => {
    const { backend, finish, unmount } = await startSave(() =>
      fireEvent.change(name(), { target: { value: "試験用" } }),
    );
    unmount();
    const read = vi.spyOn(backend, "getSettings");
    const status = vi.spyOn(backend, "getApiKeyStatus");
    await act(async () => { openSettingsDialog(backend); });
    if (toggle) await act(async () => { await backend.toggleAutoRecordFromTray(); });
    expect.soft(read).toHaveBeenCalledOnce();
    expect.soft(status).toHaveBeenCalledOnce();
    expect(screen.getByRole("button", { name: "保存中…" })).toBeDisabled();
    expect(name()).toHaveValue("");
    fireEvent.change(screen.getByLabelText("モデル"), { target: { value: "draft" } });
    const providerKey = screen.getByLabelText("OpenRouter の API キー");
    fireEvent.change(providerKey, { target: { value: "test-key" } });
    const saveProvider = within(providerKey.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" });
    expect(saveProvider).toBeDisabled();
    const key = screen.getByLabelText("Anthropic（Claude） の API キー");
    fireEvent.change(key, { target: { value: "test-key" } });
    const saveKey = within(key.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" });
    expect.soft(saveKey).toBeDisabled();
    await act(async () => finish());
    expect(saveKey).toBeEnabled();
    expect(saveProvider).toBeEnabled();
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
    expect(screen.getByLabelText("モデル")).toHaveValue("draft");
    expect(read).toHaveBeenCalledTimes(2);
    expect(status).toHaveBeenCalledTimes(2);
    expect.soft(name()).toHaveValue("試験用");
    expect(auto()).toHaveProperty("checked", !toggle);
    expect((await backend.getSettings()).autoRecordMeetings).toBe(!toggle);
    expect(status).toHaveBeenCalled();
  });

  it("[SET-002] 保存中の操作で接続先を往復してもモデルの下書きと保存後の値を保つ", async () => {
    const { backend, finish, unmount } = await startSave(() => {
      fireEvent.change(screen.getByLabelText("モデル"), { target: { value: "saved" } });
    });
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    fireEvent.change(name(), { target: { value: "編集" } });
    fireEvent.change(screen.getByLabelText("モデル"), { target: { value: "draft" } });
    fireEvent.change(screen.getByLabelText("接続先"), { target: { value: "openai" } });
    await act(async () => finish());
    expect(screen.getByLabelText("接続先")).toHaveValue("openai");
    expect(name()).toHaveValue("編集");
    expect((await backend.getSettings()).transcriptionModel).toBe("saved");
    fireEvent.change(screen.getByLabelText("接続先"), { target: { value: "openrouter" } });
    expect(screen.getByLabelText("モデル")).toHaveValue("draft");
  });

  const change = (label: string, value: string) =>
    fireEvent.change(screen.getByLabelText(label), { target: { value } });

  it.each([
    ["openai", "openrouter", "saved"],
    ["openrouter", "custom", "whisper-1"],
    ["custom", "openrouter", "openai/gpt-transcribe"],
  ] as const)("[SET-002] 開き直した後も %s から %s に変更した保存のモデル名を保つ", async (from, to, model) => {
    const { backend, finish, unmount } = await startSave(() => {
      change("接続先", to);
      if (to === "custom") change("接続先 URL", "https://example.com/v1");
      if (from !== "custom") change("モデル", model);
    }, createMemoryBackend({
      settings: { transcriptionProvider: from, transcriptionModel: "m0", transcriptionBaseUrl: "https://example.com/v1" },
    }));
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    if (from === "custom") {
      change("モデル", "m1");
    } else {
      change("接続先", to);
      change("接続先", from);
    }
    await act(async () => finish());
    const expected = { transcriptionProvider: to, transcriptionModel: model };
    expect(await backend.getSettings()).toMatchObject(expected);
    expect(screen.getByLabelText("接続先")).toHaveValue(to);
    expect(screen.getByLabelText("モデル")).toHaveValue(model);
    change("議事録での自分の呼び名", "試験用");
    await act(async () => { save(); });
    expect(await backend.getSettings()).toMatchObject({ ...expected, myName: "試験用" });
  });

  it.each([
    { initial: true, late: true },
    { initial: false, late: true },
    { initial: true, late: false },
  ])("[TRY-004] 開き直した後の読み直し中にトレイの通知が届く（初期値 $initial、保存前の通知 $late）", async ({ initial, late }) => {
    const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
    const events: Settings[] = [];
    // トレイのチェックは切り替えと画面の保存に合わせて更新し、画面への通知だけを遅らせる。
    let checked = initial;
    const stop = await backend.onSettingsChanged((value) => {
      checked = value.autoRecordMeetings;
      events.push(value);
    });
    const write = backend.saveSettings;
    backend.saveSettings = async (...args) => {
      const saved = await write(...args);
      checked = saved.autoRecordMeetings;
      return saved;
    };
    await backend.toggleAutoRecordFromTray();
    await backend.toggleAutoRecordFromTray();
    expect(events.map((event) => event.autoRecordMeetings)).toEqual([!initial, initial]);
    const { finish, unmount } = await startSave(() => fireEvent.click(auto()), backend);
    unmount();
    let notify!: (settings: Settings) => void;
    const listen = backend.onSettingsChanged;
    vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
      notify = cb;
      return listen(cb);
    });
    await act(async () => { openSettingsDialog(backend); });
    let resume!: () => void;
    const read = backend.getSettings;
    vi.spyOn(backend, "getSettings").mockImplementationOnce(async () => {
      const snapshot = await read();
      await new Promise<void>((resolve) => { resume = resolve; });
      return snapshot;
    });
    await act(async () => finish());
    expect((await read()).autoRecordMeetings).toBe(!initial);
    await act(async () => {
      if (late) events.forEach(notify);
      else await backend.toggleAutoRecordFromTray();
      resume();
    });
    stop();
    expect(checked).toBe(late ? !initial : initial);
    expect((await read()).autoRecordMeetings).toBe(checked);
    expect(auto()).toHaveProperty("checked", checked);
  });

  it("[SET-002] 開き直した後に保存先で入力したモデル名は接続先を往復しても残る", async () => {
    const { backend, finish, unmount } = await startSave(() => {
      change("接続先", "openrouter");
      change("モデル", "saved");
    }, createMemoryBackend());
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    change("接続先", "openrouter");
    change("モデル", "draft");
    change("接続先", "openai");
    await act(async () => finish());
    expect(screen.getByLabelText("接続先")).toHaveValue("openrouter");
    expect(screen.getByLabelText("モデル")).toHaveValue("draft");
    expect((await backend.getSettings()).transcriptionModel).toBe("saved");
    await act(async () => { save(); });
    expect((await backend.getSettings()).transcriptionModel).toBe("draft");
  });

  it("[SET-002][TRY-004] 開き直した後に自動録音を元に戻した編集を次の保存に反映する", async () => {
    const { backend, finish, unmount } = await startSave(() => fireEvent.click(auto()));
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    fireEvent.click(auto());
    fireEvent.click(auto());
    await act(async () => finish());
    expect(auto()).toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
    await act(async () => { save(); });
    expect((await backend.getSettings()).autoRecordMeetings).toBe(true);
  });

  it.each(["設定", "API キー"])("[SET-002][KEY-001] %sの保存失敗を表示し、開き直した後は再表示しない", async (target) => {
    const backend = createMemoryBackend();
    const { unmount } = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    const reason = "試験用の保存エラー";
    if (target === "設定") {
      vi.spyOn(backend, "saveSettings").mockRejectedValueOnce(reason);
      await act(async () => { save(); });
    } else {
      vi.spyOn(backend, "setApiKey").mockRejectedValueOnce(reason);
      const input = screen.getByLabelText("Anthropic（Claude） の API キー");
      fireEvent.change(input, { target: { value: "test-key" } });
      const button = within(input.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" });
      await act(async () => { fireEvent.click(button); });
    }
    expect(screen.getByText(reason)).toBeInTheDocument();
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    expect(name()).toBeInTheDocument();
    expect(screen.queryByText(reason)).not.toBeInTheDocument();
  });

  it("[SET-002] 保存中の操作で開き直した直後の読み込みが最後に終わっても古い値に戻らない", async () => {
    const { backend, finish, unmount } = await startSave(() => {
      fireEvent.change(name(), { target: { value: "保存後" } });
    });
    unmount();
    const old = await backend.getSettings();
    let respond!: () => void;
    vi.spyOn(backend, "getSettings").mockReturnValueOnce(new Promise((resolve) => {
      respond = () => resolve(old);
    }));
    await act(async () => { openSettingsDialog(backend); });
    await act(async () => finish());
    expect(name()).toHaveValue("保存後");
    await act(async () => respond());
    expect(name()).toHaveValue("保存後");
  });

  it("[SET-002] 保存の応答がなくても開き直した画面に設定とキーの状態を表示して閉じられる", async () => {
    const backend = createMemoryBackend({ settings: { myName: "現在" } });
    await backend.setApiKey("openai", "test-key");
    await backend.setApiKey("anthropic", "test-key");
    vi.spyOn(backend, "saveSettings").mockReturnValueOnce(new Promise(() => {}));
    const { unmount } = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    save();
    unmount();
    const close = vi.fn();
    await act(async () => { openSettingsDialog(backend, close); });
    expect(name()).toHaveValue("現在");
    expect(screen.getAllByText("設定済み")).toHaveLength(2);
    for (const button of screen.getAllByRole("button", { name: "削除" })) expect(button).toBeDisabled();
    fireEvent.click(screen.getAllByRole("button", { name: "閉じる" })[0]);
    expect(close).toHaveBeenCalledOnce();
  });

  it.each([true, false])("[KEY-001] キーの保存中に開き直して結果を表示する（成功 %s）", async (success) => {
    const backend = createMemoryBackend();
    const write = backend.setApiKey;
    let finish!: () => void;
    vi.spyOn(backend, "setApiKey").mockImplementationOnce(async (...args) => {
      await new Promise<void>((resolve) => { finish = resolve; });
      if (!success) throw new Error("キーの保存失敗");
      return write(...args);
    });
    const { unmount } = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    const key = screen.getByLabelText("Anthropic（Claude） の API キー");
    fireEvent.change(key, { target: { value: "test-key" } });
    fireEvent.click(within(key.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" }));
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    expect(screen.getByRole("button", { name: "保存中…" })).toBeDisabled();
    await act(async () => finish());
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
    if (success) expect(screen.getByText("設定済み")).toBeInTheDocument();
    else expect(screen.getByRole("status")).toHaveTextContent("キーの保存失敗");
  });

  it("[SET-002] 閉じた後の保存失敗は次に開いたときだけ表示する", async () => {
    const backend = createMemoryBackend();
    let fail!: () => void;
    vi.spyOn(backend, "saveSettings").mockReturnValueOnce(new Promise((_, reject) => {
      fail = () => reject("書き込み失敗");
    }));
    const first = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    save();
    first.unmount();
    await act(async () => fail());
    const second = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    expect(screen.getByRole("status")).toHaveTextContent("書き込み失敗");
    second.unmount();
    await act(async () => { openSettingsDialog(backend); });
    expect(screen.queryByText("書き込み失敗")).not.toBeInTheDocument();
  });

  it("[SET-002] 前の画面の保存に失敗しても、開き直した画面で保存できる", async () => {
    const backend = createMemoryBackend();
    let fail!: () => void;
    vi.spyOn(backend, "saveSettings").mockReturnValueOnce(new Promise((_, reject) => {
      fail = () => reject("保存失敗");
    }));
    const { unmount } = openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    save();
    unmount();
    await act(async () => { openSettingsDialog(backend); });
    expect(screen.getByRole("button", { name: "保存中…" })).toBeDisabled();
    await act(async () => fail());
    expect(screen.getByRole("status")).toHaveTextContent("保存失敗");
    fireEvent.change(name(), { target: { value: "再試行" } });
    await act(async () => { save(); });
    expect((await backend.getSettings()).myName).toBe("再試行");
    expect(screen.queryByText("保存失敗")).not.toBeInTheDocument();
  });

  it("[TRY-004] 書き込み後のトレイの変更を古い保存応答で戻さない", async () => {
    const backend = createMemoryBackend();
    const write = backend.saveSettings;
    let respond!: () => void;
    vi.spyOn(backend, "saveSettings").mockImplementationOnce(async (...args) => {
      const saved = await write(...args);
      await new Promise<void>((resolve) => { respond = resolve; });
      return saved;
    });
    openSettingsDialog(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    await act(async () => { save(); });
    await act(async () => { await backend.toggleAutoRecordFromTray(); });
    await act(async () => respond());
    expect(auto()).not.toBeChecked();
    expect((await backend.getSettings()).autoRecordMeetings).toBe(false);
  });

  it("[KEY-001] 設定の応答前に保存した API キーは古い応答の後も設定済みと表示する", async () => {
    const backend = createMemoryBackend();
    let respond!: (settings: Settings) => void;
    vi.spyOn(backend, "getSettings").mockReturnValueOnce(new Promise((resolve) => { respond = resolve; }));
    await act(async () => { openSettingsDialog(backend); });
    const input = screen.getByLabelText("Anthropic（Claude） の API キー");
    const field = within(input.closest(".api-key") as HTMLElement);
    fireEvent.change(input, { target: { value: "test-key" } });
    await userEvent.click(field.getByRole("button", { name: "保存" }));
    expect(field.getByText("設定済み")).toBeInTheDocument();
    await act(async () => respond(DEFAULT_SETTINGS));
    expect(field.getByText("設定済み")).toBeInTheDocument();
  });
});

describe("SettingsDialog: 読み込み・閉じ方・マイクと言語", () => {
  /** 用意したバックエンドで設定画面を開く（描画の前に、応答を差し替えたいとき用） */
  function open(backend: MemoryBackend) {
    const onClose = vi.fn();
    render(
      <BackendContext.Provider value={backend}>
        <SettingsDialogWithUpdater onClose={onClose} />
      </BackendContext.Provider>,
    );
    return { backend, onClose };
  }

  it("[SET-002] 保存せずに閉じると、変えた内容は捨てる", async () => {
    const user = userEvent.setup();
    const { backend, saveSettings, onClose } = setup();
    await user.type(await screen.findByLabelText("議事録での自分の呼び名"), "田花");
    await user.click(screen.getByLabelText(/相手の声/));
    await user.selectOptions(screen.getByLabelText("言語"), "en");

    await user.click(screen.getAllByRole("button", { name: "閉じる" })[1]);

    expect(onClose).toHaveBeenCalledOnce();
    expect(saveSettings).not.toHaveBeenCalled();
    expect(await backend.getSettings()).toEqual(DEFAULT_SETTINGS);
  });

  it("[SET-006] マイクの欄に、既定のマイクと使えるマイクの一覧を表示し、選んで保存できる", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const mic = await screen.findByLabelText("マイク");
    await waitFor(() => expect(within(mic).getAllByRole("option")).toHaveLength(3));
    expect(within(mic).getAllByRole("option").map((option) => option.textContent)).toEqual([
      "既定のマイク（マイク (Realtek High Definition Audio)）",
      "マイク (Realtek High Definition Audio)",
      "ヘッドセット マイク (USB Audio)",
    ]);
    expect(mic).toHaveValue("");

    await user.selectOptions(mic, "ヘッドセット マイク (USB Audio)");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).inputDeviceId).toBe("wasapi:headset"));

    // 既定のマイクに戻せる
    await user.selectOptions(mic, "");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).inputDeviceId).toBeNull());
  });

  it("[SET-006] 保存してあるマイクが見つからないときは「（見つからないデバイス）」として選んだままにする", async () => {
    const user = userEvent.setup();
    const { backend } = setup({ inputDeviceId: "wasapi:unplugged" });
    const mic = await screen.findByLabelText("マイク");
    await waitFor(() => expect(within(mic).getAllByRole("option")).toHaveLength(4));
    expect(mic).toHaveValue("wasapi:unplugged");
    expect(within(mic).getByRole("option", { name: "（見つからないデバイス）" })).toHaveValue("wasapi:unplugged");

    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました");
    expect((await backend.getSettings()).inputDeviceId).toBe("wasapi:unplugged");
  });

  it("[SET-006] マイクの一覧を取得できなかったら、欄の下に理由を表示する", async () => {
    const backend = createMemoryBackend();
    vi.spyOn(backend, "listAudioDevices").mockRejectedValue("音声デバイスのエラー: 入力デバイスを列挙できません");
    open(backend);
    const mic = await screen.findByLabelText(/^マイク/);
    const field = mic.closest("label") as HTMLElement;
    expect(await within(field).findByText("音声デバイスのエラー: 入力デバイスを列挙できません")).toBeInTheDocument();
    expect(within(mic).getAllByRole("option").map((option) => option.textContent)).toEqual(["既定のマイク"]);
  });

  it("[SET-007] 言語は、日本語・English・自動判定から選べる", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const language = await screen.findByLabelText("言語");
    expect(within(language).getAllByRole("option").map((option) => option.textContent)).toEqual([
      "日本語",
      "English",
      "自動判定",
    ]);
    expect(language).toHaveValue("ja");

    await user.selectOptions(language, "自動判定");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).language).toBe("auto"));
  });

  it("[SET-010] 画面の外側のクリック・「閉じる」・× で閉じる（画面の中のクリックでは閉じない）", async () => {
    const user = userEvent.setup();
    const { onClose } = setup();
    const dialog = await screen.findByRole("dialog", { name: "設定" });

    fireEvent.mouseDown(dialog);
    fireEvent.mouseDown(within(dialog).getByRole("heading", { name: "API キー" }));
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.mouseDown(dialog.parentElement as HTMLElement);
    expect(onClose).toHaveBeenCalledTimes(1);
    const [cross, close] = screen.getAllByRole("button", { name: "閉じる" });
    await user.click(cross);
    await user.click(close);
    expect(onClose).toHaveBeenCalledTimes(3);
  });

  it("[SET-013] 設定や API キーの状態を読み込めなかったら、下部に理由を表示する", async () => {
    const backend = createMemoryBackend();
    vi.spyOn(backend, "getSettings").mockRejectedValue("データベースエラー: database is locked");
    open(backend);
    expect(await screen.findByRole("status")).toHaveTextContent("データベースエラー: database is locked");
    expect(screen.getByRole("status")).toHaveClass("error-text");
    // 読み込めていない設定は保存できない
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeDisabled();
  });
});

describe("SettingsDialog: API キーの欄", () => {
  async function openWithKey() {
    const backend = createMemoryBackend();
    await backend.setApiKey("openai", "sk-saved-openai-key");
    const setApiKey = vi.spyOn(backend, "setApiKey");
    render(
      <BackendContext.Provider value={backend}>
        <SettingsDialogWithUpdater onClose={() => {}} />
      </BackendContext.Provider>,
    );
    const input = await screen.findByLabelText("OpenAI の API キー");
    const field = input.closest(".api-key") as HTMLElement;
    await within(field).findByText("設定済み");
    return { backend, setApiKey, input, field };
  }

  it("[KEY-003] 設定済みのキーは新しいキーで置き換えられ、入力が空白だけのときは保存を押せない", async () => {
    const user = userEvent.setup();
    const { setApiKey, input, field } = await openWithKey();
    const save = within(field).getByRole("button", { name: "保存" });
    expect(input).toHaveAttribute("placeholder", "新しいキーで置き換える");
    expect(save).toBeDisabled();

    await user.type(input, "   ");
    expect(save).toBeDisabled();
    await user.type(input, "{Enter}");
    expect(setApiKey).not.toHaveBeenCalled();

    await user.clear(input);
    await user.type(input, "sk-new-openai-key");
    await user.click(save);
    expect(setApiKey).toHaveBeenCalledExactlyOnceWith("openai", "sk-new-openai-key");
    await waitFor(() => expect(input).toHaveValue(""));
    expect(within(field).getByText("設定済み")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("OpenAI のキーを保存しました");
  });

  it("[KEY-007] キーを保存できなかったら、下部に理由を表示し、状態は変えない", async () => {
    const user = userEvent.setup();
    const { setApiKey } = setup();
    setApiKey.mockRejectedValue("資格情報ストアのエラー: アクセスが拒否されました");
    const input = await screen.findByLabelText("OpenAI の API キー");
    const field = input.closest(".api-key") as HTMLElement;

    await user.type(input, "sk-openai-key");
    await user.click(within(field).getByRole("button", { name: "保存" }));

    const status = await screen.findByRole("status");
    expect(status).toHaveTextContent("資格情報ストアのエラー: アクセスが拒否されました");
    expect(status).toHaveClass("error-text");
    expect(within(field).getByText("未設定")).toBeInTheDocument();
  });

  it.each(["保存", "削除"])("[KEY-007][KEY-008] キーの%s後にエラーが返ったら、入力を残してキーの有無を読み直す", async (action) => {
    const user = userEvent.setup();
    const deleting = action === "削除";
    const backend = createMemoryBackend({ settings: { transcriptionProvider: "openrouter" } });
    const writeKey = backend.setApiKey;
    if (deleting) await writeKey("openrouter", "sk-sample-before");
    vi.spyOn(backend, "setApiKey").mockImplementationOnce(async (provider, value) => {
      await writeKey(provider, value);
      throw "資格情報ストアのエラー: キーの有無を取得できませんでした";
    });
    openSettingsDialog(backend);

    const input = await screen.findByLabelText("OpenRouter の API キー");
    const field = within(input.closest(".api-key") as HTMLElement);
    expect(field.getByText(deleting ? "設定済み" : "未設定")).toBeInTheDocument();
    await user.type(input, "sk-sample-draft");
    await user.click(field.getByRole("button", { name: action }));

    expect(await screen.findByRole("status")).toHaveTextContent("資格情報ストアのエラー: キーの有無を取得できませんでした");
    expect(screen.getByRole("status")).toHaveClass("error-text");
    expect(field.getByText(deleting ? "未設定" : "設定済み")).toBeInTheDocument();
    expect(input).toHaveValue("sk-sample-draft");
  });

  it("[SEC-003] API キーの入力欄は伏せ字で、保存済みのキーは欄に表示しない", async () => {
    const { input } = await openWithKey();
    expect(input).toHaveAttribute("type", "password");
    expect(screen.getByLabelText("Anthropic（Claude） の API キー")).toHaveAttribute("type", "password");
    // 保存済みのキーは、どの欄にも、画面の文にも出ていない
    expect(input).toHaveValue("");
    expect(screen.queryByDisplayValue(/sk-saved/)).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain("sk-saved");
  });
});

describe("SettingsDialog: デバッグ用のログ", () => {
  it("[LOG-011][MTG-059] ［デバッグ用のログを保存…］で、保存ダイアログから zip を保存し、保存した場所を表示する", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const saveBundle = vi.spyOn(backend, "saveDebugBundle").mockResolvedValue("C:\\Users\\me\\debug.zip");

    await user.click(await screen.findByRole("button", { name: "デバッグ用のログを保存…" }));

    expect(saveBundle).toHaveBeenCalledWith(expect.stringMatching(/^kiroscribe-debug-\d{8}-\d{4}\.zip$/));
    expect(await screen.findByText("デバッグ用のログを保存しました: C:\\Users\\me\\debug.zip")).toBeInTheDocument();
    // 何が入るか（会議の検出の記録を含む）と、何が入らないかを、押す前に読める
    const logContents = screen.getByText(/不具合の原因を調べるための記録を、1 つの ZIP にまとめて保存します。/);
    expect(logContents).toHaveTextContent("終了理由、Windows のセッション終了通知、前回の終了記録の欠落");
    expect(logContents).toHaveTextContent("パニック時は、スレッド区分と進行中の処理区分を記録します。");
    expect(logContents).toHaveTextContent("ソース位置（ファイル・行・列）は、アプリ内の位置を確認できた場合に記録します。");
    expect(screen.getByText(/ログと会議の検出の記録に残すアプリ名は、既知の会議アプリ・ブラウザ・診断用の既知プロセス（update\.exe・msedgewebview2\.exe など）・Kiroscribe 自身の名前（置き場所を問わない。既知ストアアプリは正規化名）、システムドライブの Program Files・Program Files \(x86\)・Program Files\\WindowsApps 配下のアプリのうち ASCII の英数字と \. _ - だけで構成され、\.exe で終わる実行ファイル名、ストアアプリのパッケージ名（ASCII の英数字と \. _ - だけの名前。既知の発行元 ID 以外は publisher に置換）で、それ以外は other にまとめます。/)).toBeInTheDocument();
    expect(screen.getByText(/録音・ノート・文字起こし・議事録・AI チャットの内容、API キー、窓やタブの題、ローカルのパス、利用者名、外部由来の自由記述エラー本文、パニックのメッセージは記録しません。/)).toBeInTheDocument();
    expect(screen.getByText(/旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。/)).toBeInTheDocument();
    expect(screen.queryByText(/タブの名前/)).not.toBeInTheDocument();
  });

  it("[LOG-011] 保存ダイアログを取り消したら何も表示せず、保存できなかったら理由を表示する", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const saveBundle = vi.spyOn(backend, "saveDebugBundle").mockResolvedValue(null);
    const button = await screen.findByRole("button", { name: "デバッグ用のログを保存…" });

    await user.click(button);
    await waitFor(() => expect(saveBundle).toHaveBeenCalledOnce());
    expect(screen.queryByText(/デバッグ用のログを保存しました/)).not.toBeInTheDocument();

    saveBundle.mockRejectedValue("ファイルを保存できませんでした: アクセスが拒否されました。 (os error 5)");
    await user.click(button);
    expect(await screen.findByText("ファイルを保存できませんでした: アクセスが拒否されました。 (os error 5)")).toBeInTheDocument();
  });

  it("[LOG-011] zip のファイル名には、保存した日付と時刻を付ける", () => {
    expect(debugBundleFileName(new Date(2026, 10, 23, 9, 4))).toBe("kiroscribe-debug-20261123-0904.zip");
  });

  it("[LOG-010] 「詳しい記録を残す（24 時間）」をオンにすると期限を表示し、オフに戻せる", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const setVerbose = vi.spyOn(backend, "setDebugVerbose");
    const check = await screen.findByRole("checkbox", { name: /詳しい記録を残す（24 時間）/ });
    expect(check).not.toBeChecked();
    expect(screen.getByText(/オンにすると、24 時間だけ、細かい出来事/)).toBeInTheDocument();

    await user.click(check);
    expect(setVerbose).toHaveBeenLastCalledWith(true);
    expect(check).toBeChecked();
    expect(await screen.findByText(/^\d{1,2}\/\d{1,2} \d{1,2}:\d{2} まで、細かい出来事も記録します。時間が過ぎると、自動でオフに戻ります。$/)).toBeInTheDocument();

    await user.click(check);
    expect(setVerbose).toHaveBeenLastCalledWith(false);
    expect(check).not.toBeChecked();
  });

  it("[LOG-010] 期限が過ぎて本体がオフに戻していたら、開いたときにオフで表示する", async () => {
    let now = new Date(2026, 10, 27, 10, 0).getTime();
    const backend = createMemoryBackend({ now: () => now });
    expect((await backend.setDebugVerbose(true)).verboseUntil).toBe(now + 24 * 60 * 60 * 1000);
    now += 24 * 60 * 60 * 1000;
    render(
      <BackendContext.Provider value={backend}>
        <SettingsDialogWithUpdater onClose={vi.fn()} />
      </BackendContext.Provider>,
    );
    expect(await screen.findByRole("checkbox", { name: /詳しい記録を残す（24 時間）/ })).not.toBeChecked();
  });

  it("[LOG-010] 設定を開いたままでも補正した期限と自動終了を表示する", async () => {
    const backend = createMemoryBackend();
    const until = new Date(2026, 10, 27, 10, 0).getTime();
    vi.spyOn(backend, "getDebugLogStatus")
      .mockResolvedValueOnce({ verboseUntil: until })
      .mockResolvedValueOnce({ verboseUntil: until - 600_000 })
      .mockResolvedValue({ verboseUntil: null });
    vi.useFakeTimers();
    try {
      await act(async () => {
        openSettingsDialog(backend);
      });
      expect(screen.getByText(/11\/27 10:00 まで/)).toBeInTheDocument();
      await act(async () => vi.advanceTimersByTimeAsync(2000));
      expect(screen.getByText(/11\/27 9:50 まで/)).toBeInTheDocument();
      await act(async () => vi.advanceTimersByTimeAsync(2000));
      expect(screen.getByRole("checkbox", { name: /詳しい記録を残す/ })).not.toBeChecked();
    } finally {
      vi.useRealTimers();
    }
  });

  describe("[LOG-010] 詳しい記録の期限の再読み込み", () => {
    const until = new Date(2026, 10, 27, 10, 0).getTime();
    const advance = (ms: number) => act(async () => vi.advanceTimersByTimeAsync(ms));

    beforeEach(() => {
      vi.useFakeTimers();
    });
    afterEach(() => {
      vi.useRealTimers();
    });

    async function open(verboseUntil: number | null = until) {
      const backend = createMemoryBackend();
      const read = vi.spyOn(backend, "getDebugLogStatus").mockResolvedValue({ verboseUntil });
      const write = vi.spyOn(backend, "setDebugVerbose");
      let view!: ReturnType<typeof render>;
      await act(async () => {
        view = openSettingsDialog(backend);
      });
      const check = screen.getByRole("checkbox", { name: /詳しい記録を残す/ });
      return { read, write, check, unmount: view.unmount };
    }

    function pendingStatus() {
      let resolve!: (status: DebugLogStatus) => void;
      const promise = new Promise<DebugLogStatus>((done) => {
        resolve = done;
      });
      return { promise, resolve };
    }

    it("2秒ごとに読み直し、閉じると停止する", async () => {
      const { read, unmount } = await open();
      await advance(10_000);
      expect(read).toHaveBeenCalledTimes(6);
      unmount();
      await advance(20_000);
      expect(read).toHaveBeenCalledTimes(6);
    });

    it("オフの間は初回だけ読み込む", async () => {
      const { read } = await open(null);
      await advance(20_000);
      expect(read).toHaveBeenCalledOnce();
    });

    it("オフにした後に古い応答が届いてもオンに戻らない", async () => {
      const { read, write, check } = await open();
      const old = pendingStatus();
      read.mockReturnValueOnce(old.promise);
      await advance(2000);
      expect(read).toHaveBeenCalledTimes(2);
      write.mockResolvedValue({ verboseUntil: null });
      await act(async () => {
        fireEvent.click(check);
      });
      expect(check).not.toBeChecked();
      await act(async () => old.resolve({ verboseUntil: until }));
      expect(check).not.toBeChecked();
      await advance(5000);
      expect(read).toHaveBeenCalledTimes(2);
    });

    it("切り替え中は古い応答を反映せず、読み直しも止める", async () => {
      const { read, write, check } = await open();
      const old = pendingStatus();
      const change = pendingStatus();
      read.mockReturnValueOnce(old.promise);
      await advance(2000);
      write.mockReturnValueOnce(change.promise);
      fireEvent.click(check);
      await act(async () => old.resolve({ verboseUntil: null }));
      expect(check).toBeChecked();
      expect(check).toBeDisabled();
      await advance(10_000);
      expect(read).toHaveBeenCalledTimes(2);
      await act(async () => change.resolve({ verboseUntil: null }));
      expect(check).not.toBeChecked();
      expect(check).toBeEnabled();
    });

    it("失敗したら前の期限を残し、次に成功したときに更新する", async () => {
      const { read } = await open();
      read.mockRejectedValueOnce(new Error("読み込み失敗"));
      await advance(2000);
      expect(screen.getByText(/11\/27 10:00 まで/)).toBeInTheDocument();
      read.mockResolvedValue({ verboseUntil: until - 600_000 });
      await advance(2000);
      expect(screen.getByText(/11\/27 9:50 まで/)).toBeInTheDocument();
    });
  });

  it("[LOG-010] 切り替えの途中は、次の切り替えを受け付けない", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    let finish: () => void = () => undefined;
    const setVerbose = vi.spyOn(backend, "setDebugVerbose").mockImplementation(
      (enabled) =>
        new Promise((resolve) => {
          finish = () => resolve({ verboseUntil: enabled ? Date.now() + 1000 : null });
        }),
    );
    const check = await screen.findByRole("checkbox", { name: /詳しい記録を残す（24 時間）/ });

    await user.click(check);
    expect(check).toBeDisabled();
    await user.click(check);
    expect(setVerbose).toHaveBeenCalledOnce();

    finish();
    await waitFor(() => expect(check).toBeEnabled());
    expect(check).toBeChecked();
  });
});

describe("SettingsDialog: デバッグ用のログの提出", () => {
  function setupSubmit(
    submitLogs?: (progress: (value: { sent: number; total: number }) => void) => Promise<LogSubmission>,
  ) {
    const confirm = vi.fn(() => true);
    const backend = createMemoryBackend({ confirm, submitLogs });
    const submit = vi.spyOn(backend, "submitDebugLogs");
    const dialog = (open: boolean) => (
      <BackendContext.Provider value={backend}>
        {open && <SettingsDialogWithUpdater onClose={() => undefined} />}
      </BackendContext.Provider>
    );
    const { rerender } = render(dialog(true));
    return { backend, confirm, submit, setOpen: (open: boolean) => rerender(dialog(open)) };
  }

  it("[SET-014][SEC-015] 押すと、送るもの・送らないもの・置く期間・送信元の IP の記録を確認し、取り消したら送らない", async () => {
    const user = userEvent.setup();
    const { confirm, submit } = setupSubmit();
    confirm.mockReturnValue(false);

    await user.click(await screen.findByRole("button", { name: "デバッグ用のログを提出…" }));

    expect(confirm).toHaveBeenCalledWith(DEBUG_LOG_SUBMIT_CONFIRM);
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("送るもの: アプリの動きの記録（会議の検出の判断、処理の成否・時間・エラー分類コード）、会議の検出の記録（マイク使用の開始・終了の時刻、録音セッションの状態、拡張機能の通知、Slack のログの状態、Zoom の会議の窓があるか。未知のブラウザ名は other、Zoom サブドメインは *.zoom.us）、");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("終了理由、Windows のセッション終了通知、前回の終了記録の欠落");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("パニック時は、スレッド区分と進行中の処理区分を記録します。");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("ソース位置（ファイル・行・列）は、アプリ内の位置を確認できた場合に記録します。");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("ログと会議の検出の記録に残すアプリ名: 既知の会議アプリ・ブラウザ・診断用の既知プロセス（update.exe・msedgewebview2.exe など）・Kiroscribe 自身の名前（置き場所を問わない。既知ストアアプリは正規化名）、システムドライブの Program Files・Program Files (x86)・Program Files\\WindowsApps 配下のアプリのうち ASCII の英数字と . _ - だけで構成され、.exe で終わる実行ファイル名、ストアアプリのパッケージ名（ASCII の英数字と . _ - だけの名前。既知の発行元 ID 以外は publisher に置換）。それ以外は other");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("接続先・言語・モデルは既知の区分。「その他」の URL とホスト名は含めない");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("送らないもの: 録音・ノート・文字起こし・議事録・AI チャットの内容、API キー、窓やタブの題、ローカルのパス、利用者名、外部由来の自由記述エラー本文、パニックのメッセージ");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).not.toContain("タブの名前");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("導入ごとに作る乱数の ID");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain("30 日で消します");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).toContain(
      "送ると、受付先が送信元の IP アドレスを、開発者だけが見られる場所に記録し、ログと同じく 30 日で消します。",
    );
    expect(DEBUG_LOG_SUBMIT_CONFIRM).not.toContain("アプリの作者");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).not.toContain("受け取り側");
    expect(DEBUG_LOG_SUBMIT_CONFIRM).not.toContain("IP アドレスを送");
    expect(submit).not.toHaveBeenCalled();
    expect(screen.queryByText(/ログを提出しました/)).not.toBeInTheDocument();
  });

  it("[SET-015] 確認中や送信中に設定を開き直しても提出を重ねない", async () => {
    const user = userEvent.setup();
    let answer: (value: boolean) => void = () => undefined;
    let finish: (submission: LogSubmission) => void = () => undefined;
    const { backend, submit, setOpen } = setupSubmit(() => new Promise((resolve) => { finish = resolve; }));
    const confirm = vi.spyOn(backend, "confirm").mockImplementation(() => new Promise((resolve) => { answer = resolve; }));
    const findButton = () => screen.findByRole("button", { name: "デバッグ用のログを提出…" });

    await user.dblClick(await findButton());
    setOpen(false);
    setOpen(true);
    expect(await findButton()).toBeDisabled();
    await user.click(await findButton());
    expect(confirm).toHaveBeenCalledOnce();
    expect(submit).not.toHaveBeenCalled();

    await act(async () => answer(true));
    setOpen(false);
    setOpen(true);
    expect(await findButton()).toBeDisabled();
    expect(screen.getByText("ログをまとめています…")).toBeInTheDocument();
    expect(submit).toHaveBeenCalledOnce();

    await act(async () => finish({ id: "KS-20261127-7F3A", receivedAt: "2026-11-27T12:50:30.217Z" }));
    expect(await findButton()).toBeEnabled();
    expect(screen.getByText(/ログを提出しました/)).toBeInTheDocument();
  });

  it("[SET-015][IPC-005] 購読の登録後に提出し、提出の失敗時に解除する", async () => {
    const user = userEvent.setup();
    const { backend, submit } = setupSubmit();
    const unsubscribe = vi.fn();
    let registered: () => void = () => undefined;
    let reportOther: () => void = () => undefined;
    let fail: (error: Error) => void = () => undefined;
    vi.spyOn(backend, "onLogSubmitProgress").mockImplementation(
      (report) => new Promise((resolve) => {
        registered = () => resolve(unsubscribe);
        reportOther = () => report({ requestId: "other", sent: 100, total: 100 });
        submit.mockImplementationOnce((requestId) => new Promise((_, reject) => {
          report({ requestId, sent: 1, total: 4 });
          fail = reject;
        }));
      }),
    );

    await user.click(await screen.findByRole("button", { name: "デバッグ用のログを提出…" }));
    expect(submit).not.toHaveBeenCalled();
    await act(async () => registered());
    expect(await screen.findByRole("progressbar")).toHaveAttribute("value", "25");
    act(() => reportOther());
    expect(screen.getByRole("progressbar")).toHaveAttribute("value", "25");
    await act(async () => fail(new Error("模擬サーバーへの送信に失敗しました")));
    expect(await screen.findByText("模擬サーバーへの送信に失敗しました")).toBeInTheDocument();
    expect(submit).toHaveBeenCalledOnce();
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it("[SET-015] 送っている間は進み具合を出してボタンを押せなくし、終わったら提出の番号を出す", async () => {
    const user = userEvent.setup();
    let report: (value: { sent: number; total: number }) => void = () => undefined;
    let finish: (submission: LogSubmission) => void = () => undefined;
    const { backend, submit } = setupSubmit(
      (progress) =>
        new Promise((resolve) => {
          report = progress;
          finish = resolve;
        }),
    );
    const copy = vi.spyOn(backend, "copyText");
    const button = await screen.findByRole("button", { name: "デバッグ用のログを提出…" });

    await user.click(button);
    expect(submit).toHaveBeenCalledOnce();
    expect(await screen.findByText("ログをまとめています…")).toBeInTheDocument();
    expect(button).toBeDisabled();

    act(() => report({ sent: 1_000, total: 4_000 }));
    expect(await screen.findByText(/ログを送っています… 25%/)).toBeInTheDocument();
    expect(screen.getByRole("progressbar", { name: "ログの送信" })).toHaveAttribute("value", "25");

    await act(async () => finish({ id: "KS-20261127-7F3A", receivedAt: "2026-11-27T12:50:30.217Z" }));
    expect(await screen.findByText(/ログを提出しました。提出の番号:/)).toHaveTextContent(
      "ログを提出しました。提出の番号: KS-20261127-7F3A（問い合わせるときに伝えてください）",
    );
    expect(button).toBeEnabled();
    expect(screen.queryByText(/ログを送っています/)).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "番号をコピー" }));
    expect(copy).toHaveBeenCalledWith("KS-20261127-7F3A");
  });

  it("[SET-016] 送れなかったときは理由を出し、もう一度押せる", async () => {
    const user = userEvent.setup();
    const { submit } = setupSubmit(() =>
      Promise.reject("ログを送れませんでした。送り先につながりませんでした。インターネットに接続しているか、プロキシの設定を確かめてください（接続が拒否されました）"),
    );
    const button = await screen.findByRole("button", { name: "デバッグ用のログを提出…" });

    await user.click(button);
    expect(await screen.findByText(/ログを送れませんでした。送り先につながりませんでした/)).toBeInTheDocument();
    expect(button).toBeEnabled();

    submit.mockResolvedValueOnce({ id: "KS-20261127-AAAA", receivedAt: "2026-11-27T12:50:30.217Z" });
    await user.click(button);
    expect(await screen.findByText(/ログを提出しました。提出の番号:/)).toHaveTextContent("KS-20261127-AAAA");
    expect(screen.queryByText(/ログを送れませんでした/)).not.toBeInTheDocument();
  });

  it("[SET-016] オフラインのときは送らずに、つながっていないことを出す", async () => {
    const user = userEvent.setup();
    const { confirm, submit } = setupSubmit();
    const online = vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
    try {
      await user.click(await screen.findByRole("button", { name: "デバッグ用のログを提出…" }));
      expect(await screen.findByText(DEBUG_LOG_SUBMIT_OFFLINE)).toBeInTheDocument();
      expect(confirm).not.toHaveBeenCalled();
      expect(submit).not.toHaveBeenCalled();
    } finally {
      online.mockRestore();
    }
  });

  it("[MTG-062] 信号の源ごとの状態を表示し、古い知らせでは上書きしない", async () => {
    const { backend } = setup();
    expect(await screen.findByText("ログで検出中")).toBeInTheDocument();
    expect(screen.getByText("会議の窓は無い")).toBeInTheDocument();
    expect(screen.getByText("会議アプリはマイクを使っていません")).toBeInTheDocument();
    const browsers = screen.getByRole("list", { name: "ブラウザの拡張機能" });
    expect(within(browsers).getAllByText("未接続")).toHaveLength(8);
    expect(within(browsers).getByText("Zen")).toBeInTheDocument();

    const current = await backend.getMeetingSignalStatus();
    backend.setMeetingSignalStatus({
      ...current,
      revision: 2,
      slack: "logMissing",
      zoomWindow: true,
      microphone: ["teams"],
      browsers: current.browsers.map((browser) =>
        browser.id === "zen" ? { ...browser, state: "connected", version: "0.4.3" } : browser,
      ),
    });
    expect(await screen.findByText("ログが見つからないため、マイクの使用で検出中")).toBeInTheDocument();
    expect(screen.getByText("接続済み（0.4.3）")).toBeInTheDocument();
    expect(screen.getByText("会議の窓がある")).toBeInTheDocument();
    expect(screen.getByText("Teams がマイクを使っています")).toBeInTheDocument();

    backend.setMeetingSignalStatus({ ...current, revision: 1, slack: "logShapeChanged" });
    expect(screen.getByText("ログが見つからないため、マイクの使用で検出中")).toBeInTheDocument();
    expect(screen.queryByText("ログの形が変わったため、マイクの使用で検出中")).not.toBeInTheDocument();
  });

  it("[MTG-063] 拡張機能を入れるとフォルダを開き、入れ方を表示する。開けなくても入れ方は残る", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const button = await screen.findByRole("button", { name: "拡張機能を入れる" });

    let release: (() => void) | undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const open = vi.spyOn(backend, "openMeetingExtension").mockImplementation(() => gate);
    fireEvent.click(button);
    fireEvent.click(button);
    expect(open).toHaveBeenCalledOnce();
    expect(await screen.findByRole("dialog", { name: "拡張機能の入れ方" })).toBeInTheDocument();
    expect(screen.getByText(/パッケージ化されていない拡張機能を読み込む/)).toBeInTheDocument();
    expect(screen.getByText(/kiroscribe-meeting-signals\.xpi/)).toBeInTheDocument();
    release?.();
    await waitFor(() => expect(button).toBeEnabled());

    open.mockRestore();
    backend.failExtensionOpen("拡張機能を入れるフォルダを開けませんでした");
    await user.click(screen.getByRole("button", { name: "入れ方を閉じる" }));
    await user.click(button);
    expect(await screen.findByText("拡張機能を入れるフォルダを開けませんでした")).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "拡張機能の入れ方" })).toBeInTheDocument();
    expect(backend.extensionOpens).toBe(1);
  });
});

describe("SettingsDialog: 文字起こしの接続先", () => {
  async function openWithCustomKey(failCustomKeyDelete: () => boolean) {
    const backend = createMemoryBackend({
      settings: {
        transcriptionProvider: "custom",
        transcriptionBaseUrl: "https://api-a.example.com/v1",
        transcriptionModel: "whisper-1",
      },
      failCustomKeyDelete,
    });
    await backend.setApiKey("custom", "sk-custom-a");
    openSettingsDialog(backend);

    const urlInput = await screen.findByLabelText("接続先 URL");
    const keyInput = screen.getByLabelText("OpenAI 互換 API の API キー");
    const field = keyInput.closest(".api-key") as HTMLElement;
    await within(field).findByText("設定済み");
    return { backend, urlInput, keyInput, field };
  }

  it("[SET-021][KEY-008][KEY-009] OpenRouter を選ぶと固定 URL の説明・モデル入力・発行リンクを表示し、キーを分けて保存できる", async () => {
    const user = userEvent.setup();
    const { backend, setApiKey } = setup();
    const openExternal = vi.spyOn(backend, "openExternal");

    const providerSelect = await screen.findByLabelText("接続先");
    expect(providerSelect).toHaveValue("openai");
    expect(within(providerSelect).getAllByRole("option").map((o) => [o.getAttribute("value"), o.textContent])).toEqual([
      ["openai", "OpenAI"],
      ["openrouter", "OpenRouter"],
      ["custom", "その他（OpenAI 互換）"],
    ]);
    expect(screen.queryByLabelText("接続先 URL")).not.toBeInTheDocument();

    // OpenAI の欄に入力途中の文字があっても、接続先を切り替えると空になる
    await user.type(screen.getByLabelText("OpenAI の API キー"), "sk-openai-draft");
    await user.selectOptions(providerSelect, "openrouter");

    expect(screen.queryByLabelText("OpenAI の API キー")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("接続先 URL")).not.toBeInTheDocument();
    expect(screen.getByText(/送り先は https:\/\/openrouter\.ai\/api\/v1 に固定されます/)).toBeInTheDocument();

    const keyInput = screen.getByLabelText("OpenRouter の API キー");
    expect(keyInput).toHaveValue("");
    await user.click(screen.getByRole("button", { name: "OpenRouter のキーを発行する" }));
    expect(openExternal).toHaveBeenCalledWith("https://openrouter.ai/keys");

    await user.type(keyInput, "sk-or-v1-sample");
    const field = keyInput.closest(".api-key") as HTMLElement;
    await user.click(within(field).getByRole("button", { name: "保存" }));
    expect(setApiKey).toHaveBeenCalledWith("openrouter", "sk-or-v1-sample");
    expect(await within(field).findByText("設定済み")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("OpenRouter のキーを保存しました");

    // モデルの初期値は openai/gpt-transcribe で、入力で変えられる
    const modelInput = screen.getByLabelText("モデル");
    expect(modelInput).toHaveValue("openai/gpt-transcribe");
    await user.clear(modelInput);
    await user.type(modelInput, "openai/whisper-large-v3");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));

    await waitFor(async () => {
      const saved = await backend.getSettings();
      expect(saved.transcriptionProvider).toBe("openrouter");
      expect(saved.transcriptionModel).toBe("openai/whisper-large-v3");
    });

    // OpenAI に戻しても OpenAI のキーは未設定のまま（接続先ごとに分離）
    await user.selectOptions(providerSelect, "openai");
    const openaiField = screen.getByLabelText("OpenAI の API キー").closest(".api-key") as HTMLElement;
    expect(within(openaiField).getByText("未設定")).toBeInTheDocument();
  });

  it("[SET-021][KEY-009][KEY-010] その他（OpenAI 互換）では発行リンクを出さず、URL 検証とホスト変更時のキー削除を行う", async () => {
    const user = userEvent.setup();
    const { backend, setApiKey } = setup();

    const providerSelect = await screen.findByLabelText("接続先");
    await user.selectOptions(providerSelect, "custom");

    // 「その他」ではキー発行リンクを出さない（Anthropic の 1 件のみ）
    expect(screen.queryByRole("button", { name: /OpenAI 互換 API のキーを発行する/ })).not.toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: /のキーを発行する$/ })).toHaveLength(1);

    const urlInput = screen.getByLabelText("接続先 URL");
    const modelInput = screen.getByLabelText("モデル");
    const keyInput = screen.getByLabelText("OpenAI 互換 API の API キー");
    expect(keyInput).toBeDisabled();

    // http:// は断る
    const getSettings = vi.spyOn(backend, "getSettings");
    const getApiKeyStatus = vi.spyOn(backend, "getApiKeyStatus");
    await user.type(urlInput, "http://api-a.example.com/v1");
    await user.type(modelInput, "whisper-1");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(await screen.findByRole("status")).toHaveTextContent("https:// で始まる有効な URL");
    expect(getSettings).toHaveBeenCalledOnce();
    expect(getApiKeyStatus).toHaveBeenCalledOnce();
    expect(urlInput).toHaveValue("http://api-a.example.com/v1");
    expect(keyInput).toBeDisabled();

    // https:// の URL（末尾の /audio/transcriptions/ 付き）を正規化して保存する
    await user.clear(urlInput);
    await user.type(urlInput, "https://api-a.example.com/v1/audio/transcriptions/");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => {
      const saved = await backend.getSettings();
      expect(saved.transcriptionProvider).toBe("custom");
      expect(saved.transcriptionBaseUrl).toBe("https://api-a.example.com/v1");
      expect(saved.transcriptionModel).toBe("whisper-1");
    });
    expect(urlInput).toHaveValue("https://api-a.example.com/v1");

    // URL を保存するとキーを保存できるようになる
    expect(keyInput).toBeEnabled();
    await user.type(keyInput, "sk-custom-a");
    const field = keyInput.closest(".api-key") as HTMLElement;
    await user.click(within(field).getByRole("button", { name: "保存" }));
    expect(setApiKey).toHaveBeenCalledWith("custom", "sk-custom-a");
    expect(await within(field).findByText("設定済み")).toBeInTheDocument();

    // 別のホストへ変えると警告を出し、保存すると前のホスト用のキーが削除されて未設定に戻る
    await user.clear(urlInput);
    await user.type(urlInput, "https://api-b.example.com/v1");
    expect(screen.getByText(/前のホスト用のキーは削除されます/)).toBeInTheDocument();
    expect(keyInput).toBeDisabled();

    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(await screen.findByRole("status")).toHaveTextContent(
      "設定を保存しました。接続先のホストが変わったため、OpenAI 互換 API のキーを削除しました",
    );
    expect(await within(field).findByText("未設定")).toBeInTheDocument();
    expect(keyInput).toBeEnabled();
  });

  it("[KEY-010] 前のホスト用のキーの削除に失敗しても誤って削除済みと出さず、次の保存で成功したときだけ知らせる", async () => {
    const user = userEvent.setup();
    let failDelete = false;
    const { backend, urlInput, keyInput, field } = await openWithCustomKey(() => failDelete);
    const saves = vi.spyOn(backend, "saveSettings");

    // 1 回目: ホストを変えて保存するが、前のキーの削除に失敗する
    failDelete = true;
    await user.clear(urlInput);
    const draftUrl = "https://api-b.example.com/v1/audio/transcriptions/";
    await user.type(urlInput, draftUrl);
    await user.click(screen.getByRole("button", { name: "設定を保存" }));

    const firstStatus = await screen.findByRole("status");
    expect(firstStatus).toHaveClass("error-text");
    expect(firstStatus).toHaveTextContent(
      "設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした",
    );
    expect(firstStatus.textContent).not.toContain("キーを削除しました");
    expect((await backend.getSettings()).transcriptionBaseUrl).toBe("https://api-b.example.com/v1");
    // 残ったキーは新しいホストでは使えない
    expect((await backend.getApiKeyStatus()).custom).toBe(false);
    expect(within(field).getByText("未設定")).toBeInTheDocument();
    expect(urlInput).toHaveValue(draftUrl);
    expect(keyInput).toBeEnabled();

    fireEvent.change(urlInput, { target: { value: "https://api-a.example.com/v1" } });
    expect(keyInput).toBeDisabled();
    expect(within(field).getByRole("button", { name: "保存" })).toBeDisabled();
    fireEvent.change(urlInput, { target: { value: draftUrl } });
    expect(keyInput).toBeEnabled();

    // 2 回目: 削除の失敗が続く間は、もう一度エラーになり「削除しました」を出さない
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(saves).toHaveBeenCalledTimes(2);
    const secondStatus = await screen.findByRole("status");
    expect(secondStatus).toHaveClass("error-text");
    expect(secondStatus).toHaveTextContent(
      "設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした",
    );
    expect(secondStatus.textContent).not.toContain("キーを削除しました");
    expect(keyInput).toBeEnabled();

    // 3 回目: 障害が解消して保存に成功したときだけ「削除しました」を出す
    failDelete = false;
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    const thirdStatus = await screen.findByRole("status");
    expect(thirdStatus).toHaveClass("ok-text");
    expect(thirdStatus).toHaveTextContent(
      "設定を保存しました。接続先のホストが変わったため、OpenAI 互換 API のキーを削除しました",
    );
    expect(await within(field).findByText("未設定")).toBeInTheDocument();
    expect(keyInput).toBeEnabled();

    // 4 回目: すでに削除済みなので通常の保存完了だけを出す
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(await screen.findByRole("status")).toHaveTextContent(/^設定を保存しました$/);
  });

  it("[KEY-010] 削除に失敗したキーを新しいホスト用のキーで上書きできる", async () => {
    const user = userEvent.setup();
    const { backend, urlInput, keyInput, field } = await openWithCustomKey(() => true);
    const saveKey = vi.spyOn(backend, "setApiKey");
    fireEvent.change(urlInput, { target: { value: "https://api-b.example.com/v1" } });
    const saveSettings = screen.getByRole("button", { name: "設定を保存" });
    await user.click(saveSettings);
    expect(await screen.findByRole("status")).toHaveTextContent("キーを削除できませんでした");

    await user.type(keyInput, "sk-custom-b");
    await user.click(within(field).getByRole("button", { name: "保存" }));
    expect(saveKey).toHaveBeenCalledExactlyOnceWith("custom", "sk-custom-b");
    expect(await screen.findByRole("status")).toHaveTextContent("OpenAI 互換 API のキーを保存しました");
    expect((await backend.getApiKeyStatus()).custom).toBe(true);

    await user.click(saveSettings);
    expect(await screen.findByRole("status")).toHaveTextContent(/^設定を保存しました$/);
    expect(within(field).getByText("設定済み")).toBeInTheDocument();
  });

  it.each(["getSettings", "getApiKeyStatus"] as const)("[SET-002] %s で読み直せないときは元の保存エラーと現在の表示を保つ", async (read) => {
    const user = userEvent.setup();
    const { backend, urlInput, keyInput, field } = await openWithCustomKey(() => true);
    const reload = vi.spyOn(backend, read).mockRejectedValueOnce("状態を読み直せませんでした");
    fireEvent.change(urlInput, { target: { value: "https://api-b.example.com/v1" } });
    await user.click(screen.getByRole("button", { name: "設定を保存" }));

    expect(await screen.findByRole("status")).toHaveTextContent("キーを削除できませんでした");
    expect(reload).toHaveBeenCalledOnce();
    expect(urlInput).toHaveValue("https://api-b.example.com/v1");
    expect(keyInput).toBeDisabled();
    expect(within(field).getByText("設定済み")).toBeInTheDocument();
  });

  it("[SET-002] 保存エラー後の読み直し中にトレイから設定を変えても、編集中の接続先を保つ", async () => {
    const user = userEvent.setup();
    const { backend, urlInput, keyInput, field } = await openWithCustomKey(() => true);
    let finishRead!: () => void;
    const reading = new Promise<void>((resolve) => { finishRead = resolve; });
    const getSettings = backend.getSettings;
    const reload = vi.spyOn(backend, "getSettings").mockImplementationOnce(async () => {
      const settings = await getSettings();
      await reading;
      return settings;
    });
    fireEvent.change(urlInput, { target: { value: "https://api-b.example.com/v1" } });
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(reload).toHaveBeenCalledOnce();

    const model = screen.getByLabelText("モデル");
    fireEvent.change(urlInput, { target: { value: "https://api-a.example.com/v1" } });
    expect(within(field).getByRole("button", { name: "削除" })).toBeDisabled();
    fireEvent.change(urlInput, { target: { value: "https://api-c.example.com/v1" } });
    fireEvent.change(model, { target: { value: "whisper-test" } });
    await act(async () => {
      await backend.toggleAutoRecordFromTray();
      finishRead();
    });

    expect(await screen.findByRole("status")).toHaveTextContent("キーを削除できませんでした");
    expect(reload).toHaveBeenCalledTimes(2);
    expect(screen.getByLabelText(/会議を検出したら自動で録音/)).not.toBeChecked();
    expect(urlInput).toHaveValue("https://api-c.example.com/v1");
    expect(model).toHaveValue("whisper-test");
    expect(keyInput).toBeDisabled();
    fireEvent.change(urlInput, { target: { value: "https://api-b.example.com/v1" } });
    expect(keyInput).toBeEnabled();
  });

  it("[KEY-010] 削除後にキーの有無を読み直せなくても、削除結果を反映する", async () => {
    const user = userEvent.setup();
    const { backend, urlInput, keyInput, field } = await openWithCustomKey(() => false);
    vi.spyOn(backend, "getApiKeyStatus").mockRejectedValueOnce("キーの有無を取得できませんでした");
    fireEvent.change(urlInput, { target: { value: "https://api-b.example.com/v1" } });
    await user.click(screen.getByRole("button", { name: "設定を保存" }));

    expect(await screen.findByRole("status")).toHaveTextContent("OpenAI 互換 API のキーを削除しました");
    expect(within(field).getByText("未設定")).toBeInTheDocument();
    expect(keyInput).toBeEnabled();
  });
});
