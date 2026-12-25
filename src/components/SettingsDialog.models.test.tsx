import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { SettingsDialogWithUpdater } from "../test/SettingsDialogWithUpdater";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import type { ModelChoice, ModelListView, Provider, Settings } from "../lib/types";

function choice(id: string, extra: Partial<ModelChoice> = {}): ModelChoice {
  return {
    id,
    displayName: null,
    retiresOn: null,
    deprecated: false,
    selectable: true,
    companion: true,
    ...extra,
  };
}

const view = (models: ModelChoice[] | null, error: string | null = null): ModelListView => ({ models, error });

const BUILTIN = [
  "claude-opus-5-6",
  "claude-sonnet-5-6",
  "claude-opus-5-5",
  "claude-sonnet-5-5",
  "claude-haiku-5-5",
  "claude-fable-5-2",
];

interface Lists {
  saved?: Partial<Record<Provider, ModelListView>>;
  fetched?: Partial<Record<Provider, ModelListView | Promise<ModelListView>>>;
}

/** キーを登録し、接続先ごとの一覧の応答を決めた backend */
async function prepare(lists: Lists, keys: Provider[] = ["anthropic"], settings: Partial<Settings> = {}) {
  const backend = createMemoryBackend({ settings });
  for (const provider of keys) await backend.setApiKey(provider, "key");
  const get = vi.spyOn(backend, "getModelList").mockImplementation(async (provider) =>
    lists.saved?.[provider] ?? view(null),
  );
  const refresh = vi.spyOn(backend, "refreshModelList").mockImplementation(async (provider) =>
    lists.fetched?.[provider] ?? lists.saved?.[provider] ?? view(null),
  );
  return { backend, get, refresh };
}

function open(backend: MemoryBackend, onClose: () => void = () => {}) {
  return render(
    <BackendContext.Provider value={backend}>
      <SettingsDialogWithUpdater onClose={onClose} />
    </BackendContext.Provider>,
  );
}

const ids = (select: HTMLElement) =>
  (within(select).getAllByRole("option") as HTMLOptionElement[]).map((option) => option.value);
const labels = (select: HTMLElement) =>
  within(select)
    .getAllByRole("option")
    .map((option) => option.textContent);
const claudeSelect = () => screen.findByLabelText("Claude のモデル") as Promise<HTMLSelectElement>;
const calls = (spy: { mock: { calls: [Provider][] } }) => spy.mock.calls.map(([provider]) => provider);

describe("SettingsDialog: モデルの一覧", () => {
  it("[SET-022][SET-070][SET-077][SET-079][SET-009] 保存してある一覧を出してから、取り直した一覧に置き換える", async () => {
    let finish: (value: ModelListView) => void = () => {};
    const { backend, refresh } = await prepare({
      saved: { anthropic: view([choice("claude-opus-5-6", { displayName: "Claude Opus 5.6" })]) },
      fetched: { anthropic: new Promise((resolve) => (finish = resolve)) },
    });
    open(backend);

    const select = await claudeSelect();
    await waitFor(() => expect(labels(select)).toEqual(["Claude Opus 5.6（標準）"]));

    finish(
      view([
        choice("claude-next-6", { displayName: "Claude Next 6" }),
        choice("claude-opus-5-6", { displayName: "Claude Opus 5.6" }),
        choice("claude-old-4", { retiresOn: "2027-05-01", deprecated: true }),
        choice("claude-older-3", { deprecated: true }),
      ]),
    );
    await waitFor(() =>
      expect(labels(select)).toEqual([
        "Claude Next 6",
        "Claude Opus 5.6（標準）",
        "claude-old-4（2027-05-01 に終了予定）",
        "claude-older-3（非推奨）",
      ]),
    );
    expect(select).toHaveValue("claude-opus-5-6");
    expect(refresh).toHaveBeenCalledWith("anthropic");
  });

  it("[SET-061][SET-068] キーを登録していない接続先の一覧は取りに行かず、アプリの一覧を出す", async () => {
    const { backend, get, refresh } = await prepare({}, []);
    open(backend);

    const select = await claudeSelect();
    expect(ids(select)).toEqual(BUILTIN);
    await screen.findByLabelText("議事録での自分の呼び名");
    expect(get).not.toHaveBeenCalled();
    expect(refresh).not.toHaveBeenCalled();
  });

  it("[SET-068] 取得に失敗したら理由を表示し、保存してある一覧を使う", async () => {
    const { backend } = await prepare({
      fetched: {
        anthropic: view([choice("claude-opus-5-6")], "接続できませんでした（Anthropic）"),
      },
    });
    open(backend);

    const select = await claudeSelect();
    expect(
      await screen.findByText(
        "Anthropic のモデルの一覧を取得できませんでした: 接続できませんでした（Anthropic）。保存してある一覧を表示しています。",
      ),
    ).toBeInTheDocument();
    expect(ids(select)).toEqual(["claude-opus-5-6"]);
  });

  it("[SET-068] 保存してある一覧がなく取得に失敗したら、アプリの一覧を使う", async () => {
    const { backend } = await prepare({ fetched: { anthropic: view(null, "応答がありません") } });
    open(backend);

    const select = await claudeSelect();
    expect(
      await screen.findByText(
        "Anthropic のモデルの一覧を取得できませんでした: 応答がありません。アプリに入っている一覧を表示しています。",
      ),
    ).toBeInTheDocument();
    expect(ids(select)).toEqual(BUILTIN);
  });

  it("[SET-079] 一覧にないモデルと終了予定のモデルは、選んだまま知らせる", async () => {
    const user = userEvent.setup();
    const { backend } = await prepare(
      {
        fetched: {
          anthropic: view([
            choice("claude-opus-5-6"),
            choice("claude-old-4", { retiresOn: "2027-05-01" }),
          ]),
        },
      },
      ["anthropic"],
      { claudeModel: "claude-gone-1", companion: true, companionModel: "claude-old-4" },
    );
    open(backend);

    const select = await claudeSelect();
    expect(
      await screen.findByText("選んでいるモデル「claude-gone-1」は、接続先の一覧にありません。"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("選んでいるモデル「claude-old-4」は、2027-05-01 に提供が終わる予定です。"),
    ).toBeInTheDocument();
    expect(select).toHaveValue("claude-gone-1");
    expect(ids(select)).toEqual(["claude-opus-5-6", "claude-old-4", "claude-gone-1"]);

    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました");
    const saved = await backend.getSettings();
    expect(saved.claudeModel).toBe("claude-gone-1");
    expect(saved.companionModel).toBe("claude-old-4");
  });

  it("[SET-078][CMP-037] 会議の相棒には、応答の形式を指定できないモデルを出さない", async () => {
    const { backend } = await prepare(
      {
        fetched: {
          anthropic: view([
            choice("claude-haiku-5-5"),
            choice("claude-plain-1", { companion: false }),
          ]),
        },
      },
      ["anthropic"],
      { companion: true },
    );
    open(backend);

    const claude = await claudeSelect();
    const companion = screen.getByLabelText("相棒のモデル");
    await waitFor(() => expect(ids(claude)).toContain("claude-plain-1"));
    expect(ids(companion)).toEqual(["claude-haiku-5-5"]);
  });

  it("[SET-079][CMP-037] 保存してある相棒のモデルが応答の形式を指定できないときは、選んだまま知らせる", async () => {
    const { backend } = await prepare(
      { fetched: { anthropic: view([choice("claude-plain-1", { companion: false })]) } },
      ["anthropic"],
      { companion: true, companionModel: "claude-plain-1" },
    );
    open(backend);

    expect(
      await screen.findByText(
        "選んでいるモデル「claude-plain-1」は、会議の相棒が使う応答の形式に対応していません。",
      ),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("相棒のモデル")).toHaveValue("claude-plain-1");
  });

  it("[SET-022][SET-071][SET-077][SET-008] OpenAI の文字起こしは、一覧のうち文字起こしに使えるモデルから選ぶ", async () => {
    const user = userEvent.setup();
    const { backend } = await prepare(
      {
        fetched: {
          openai: view([
            choice("gpt-next-transcribe"),
            choice("gpt-transcribe"),
            choice("gpt-next-chat", { selectable: false }),
          ]),
        },
      },
      ["openai"],
    );
    open(backend);

    const select = await screen.findByLabelText("モデル");
    await waitFor(() => expect(ids(select)).toEqual(["gpt-next-transcribe", "gpt-transcribe"]));
    expect(labels(select)).toEqual(["gpt-next-transcribe", "gpt-transcribe（標準）"]);
    await user.selectOptions(select, "gpt-next-transcribe");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました");
    expect((await backend.getSettings()).transcriptionModel).toBe("gpt-next-transcribe");
  });

  it("[SET-029] 一覧にない OpenAI の文字起こしのモデル名は書き換えず、選んだまま保存できる", async () => {
    const user = userEvent.setup();
    const { backend } = await prepare({}, [], { transcriptionModel: "my-transcriber" });
    open(backend);

    const select = await screen.findByLabelText("モデル");
    expect(select).toHaveValue("my-transcriber");
    expect(ids(select)).toEqual(["gpt-transcribe", "my-transcriber"]);
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました");
    expect((await backend.getSettings()).transcriptionModel).toBe("my-transcriber");
  });

  it("[SET-029] 取得した一覧に OpenAI の文字起こしのモデル名がないときは、書き換えずに知らせる", async () => {
    const { backend } = await prepare({ fetched: { openai: view([choice("gpt-transcribe")]) } }, ["openai"], {
      transcriptionModel: "my-transcriber",
    });
    open(backend);

    expect(
      await screen.findByText("選んでいるモデル「my-transcriber」は、接続先の一覧にありません。"),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("モデル")).toHaveValue("my-transcriber");
    expect((await backend.getSettings()).transcriptionModel).toBe("my-transcriber");
  });

  it("[SET-061][SET-067] 接続先を往復しても取り直さず、キーを保存すると取り直し、削除すると一覧を使わない", async () => {
    const user = userEvent.setup();
    const { backend, refresh } = await prepare(
      {
        fetched: {
          anthropic: view([choice("claude-opus-5-6")]),
          openrouter: view([choice("openai/gpt-transcribe")]),
        },
      },
      ["anthropic", "openai", "openrouter"],
    );
    open(backend);
    await claudeSelect();
    await waitFor(() => expect(calls(refresh)).toEqual(["anthropic", "openai"]));

    const provider = screen.getByLabelText("接続先");
    await user.selectOptions(provider, "openrouter");
    await waitFor(() => expect(calls(refresh)).toEqual(["anthropic", "openai", "openrouter"]));
    await user.selectOptions(provider, "openai");
    await user.selectOptions(provider, "openrouter");
    expect(await screen.findByLabelText("一覧から選ぶ")).toBeInTheDocument();
    expect(calls(refresh)).toEqual(["anthropic", "openai", "openrouter"]);

    const input = screen.getByLabelText("Anthropic（Claude） の API キー");
    const field = input.closest(".api-key") as HTMLElement;
    await user.type(input, "new-key");
    await user.click(within(field).getByRole("button", { name: "保存" }));
    await waitFor(() => expect(calls(refresh)).toEqual(["anthropic", "openai", "openrouter", "anthropic"]));

    await user.click(within(field).getByRole("button", { name: "削除" }));
    await within(field).findByText("未設定");
    await waitFor(async () => expect(ids(await claudeSelect())).toEqual(BUILTIN));
    expect(calls(refresh)).toHaveLength(4);
  });

  it("[SET-067] 前のキーで始めた取得が後から届いても、一覧を上書きしない", async () => {
    const user = userEvent.setup();
    let finishOld: (value: ModelListView) => void = () => {};
    const { backend, refresh } = await prepare({});
    refresh
      .mockImplementationOnce(() => new Promise((resolve) => (finishOld = resolve)))
      .mockImplementation(async () => view([choice("claude-new-key")]));
    open(backend);
    const select = await claudeSelect();
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));

    const input = screen.getByLabelText("Anthropic（Claude） の API キー");
    await user.type(input, "new-key");
    await user.click(within(input.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" }));
    await waitFor(() => expect(ids(select)).toContain("claude-new-key"));

    await act(async () => finishOld(view([choice("claude-old-key")])));
    expect(ids(select)).not.toContain("claude-old-key");
  });

  it("[SET-055][SET-062][SET-072] 「その他」は保存した URL と画面の URL が同じときだけ一覧を出し、名前で絞り込んで選べる", async () => {
    const user = userEvent.setup();
    const models = [choice("alpha-speech"), choice("beta-speech"), choice("beta-chat")];
    const { backend, refresh } = await prepare({ fetched: { custom: view(models) } }, [], {
      transcriptionProvider: "custom",
      transcriptionBaseUrl: "https://example.com/v1",
      transcriptionModel: "my-model",
    });
    await backend.setApiKey("custom", "key");
    open(backend);

    const select = await screen.findByLabelText("一覧から選ぶ");
    await waitFor(() => expect(ids(select)).toEqual(["", "alpha-speech", "beta-speech", "beta-chat"]));
    expect(select).toHaveValue("");
    expect(screen.getByLabelText("モデル")).toHaveValue("my-model");

    await user.type(screen.getByLabelText("一覧を名前で絞り込む"), "BETA");
    expect(ids(select)).toEqual(["", "beta-speech", "beta-chat"]);
    await user.selectOptions(select, "beta-speech");
    expect(screen.getByLabelText("モデル")).toHaveValue("beta-speech");

    const url = screen.getByLabelText("接続先 URL");
    await user.type(url, "x");
    expect(screen.queryByLabelText("一覧から選ぶ")).not.toBeInTheDocument();
    await user.type(url, "{Backspace}/");
    expect(screen.getByLabelText("一覧から選ぶ")).toBeInTheDocument();
    expect(calls(refresh).filter((p) => p === "custom")).toHaveLength(1);
  });

  it("[SET-072] OpenAI の文字起こしの一覧には、取得中も取得した後も絞り込みの欄を出さない", async () => {
    let finish: (value: ModelListView) => void = () => {};
    const { backend } = await prepare({ fetched: { openai: new Promise((resolve) => (finish = resolve)) } }, ["openai"]);
    open(backend);

    const select = await screen.findByLabelText("モデル", { selector: "select" });
    expect(await screen.findByText("モデルの一覧を取得しています。")).toBeInTheDocument();
    expect(screen.queryByLabelText("一覧を名前で絞り込む")).not.toBeInTheDocument();
    await act(async () => finish(view([choice("gpt-transcribe"), choice("gpt-next-transcribe")])));
    await waitFor(() => expect(ids(select)).toEqual(["gpt-transcribe", "gpt-next-transcribe"]));
    expect(screen.queryByLabelText("一覧を名前で絞り込む")).not.toBeInTheDocument();
  });

  it("[SET-072] Claude のモデルと相棒のモデルには、一覧の取得中も取得した後も絞り込みの欄を出さない", async () => {
    let finish: (value: ModelListView) => void = () => {};
    const { backend } = await prepare(
      { fetched: { anthropic: new Promise((resolve) => (finish = resolve)) } },
      ["anthropic"],
      { companion: true },
    );
    open(backend);

    const claude = await claudeSelect();
    const companion = screen.getByLabelText("相棒のモデル");
    await waitFor(() => expect(screen.getAllByText("モデルの一覧を取得しています。")).toHaveLength(2));
    expect(screen.queryByLabelText("一覧を名前で絞り込む")).not.toBeInTheDocument();
    await act(async () => finish(view([choice("claude-next-6")])));
    await waitFor(() => expect(ids(claude)).toContain("claude-next-6"));
    expect(ids(companion)).toContain("claude-next-6");
    expect(screen.queryByLabelText("一覧を名前で絞り込む")).not.toBeInTheDocument();
  });

  it("[SET-061] 「その他」の URL を変えて保存すると、キーがあるときは取り直す", async () => {
    const user = userEvent.setup();
    const { backend, refresh } = await prepare({ fetched: { custom: view([choice("one")]) } }, [], {
      transcriptionProvider: "custom",
      transcriptionBaseUrl: "https://example.com/v1",
      transcriptionModel: "one",
    });
    await backend.setApiKey("custom", "key");
    open(backend);
    await screen.findByLabelText("一覧から選ぶ");

    const url = screen.getByLabelText("接続先 URL");
    await user.clear(url);
    await user.type(url, "https://example.com/v2");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました");

    await waitFor(() => expect(calls(refresh).filter((p) => p === "custom")).toHaveLength(2));
  });

  it("[SET-068] 「その他」の一覧を取得できないときは理由を表示し、モデル名を入力して保存できる", async () => {
    const user = userEvent.setup();
    const { backend } = await prepare({ fetched: { custom: view(null, "404 が返りました") } }, [], {
      transcriptionProvider: "custom",
      transcriptionBaseUrl: "https://example.com/v1",
      transcriptionModel: "old",
    });
    await backend.setApiKey("custom", "key");
    open(backend);

    expect(
      await screen.findByText(
        "文字起こしのモデルの一覧を取得できませんでした: 404 が返りました。モデル名を入力して保存できます。",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText("一覧から選ぶ")).not.toBeInTheDocument();
    const model = screen.getByLabelText("モデル");
    await user.clear(model);
    await user.type(model, "typed-model");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await screen.findByText("設定を保存しました");
    expect((await backend.getSettings()).transcriptionModel).toBe("typed-model");
  });

  it("[SET-022] 取得中に画面を閉じても取得は続き、開き直すと保存した一覧を出す", async () => {
    let stored = view(null);
    let finish = () => {};
    const { backend, get, refresh } = await prepare({});
    get.mockImplementation(async () => stored);
    refresh
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finish = () => {
              stored = view([choice("claude-opus-5-6"), choice("claude-saved-1")]);
              resolve(stored);
            };
          }),
      )
      .mockImplementation(() => new Promise(() => {}));
    const first = open(backend);
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));

    first.unmount();
    await act(async () => finish());
    open(backend);

    const select = await claudeSelect();
    await waitFor(() => expect(ids(select)).toEqual(["claude-opus-5-6", "claude-saved-1"]));
  });

  it("[SET-061] 前の画面のキーの保存が終わるまで、開き直した画面は一覧を取り直さない", async () => {
    const user = userEvent.setup();
    const { backend, get, refresh } = await prepare({});
    const setApiKey = backend.setApiKey.bind(backend);
    let finish = () => {};
    vi.spyOn(backend, "setApiKey").mockImplementation(
      (provider, value) =>
        new Promise((resolve, reject) => {
          finish = () => void setApiKey(provider, value).then(resolve, reject);
        }),
    );
    const first = open(backend);
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    const input = screen.getByLabelText("Anthropic（Claude） の API キー");
    await user.type(input, "new-key");
    await user.click(within(input.closest(".api-key") as HTMLElement).getByRole("button", { name: "保存" }));

    first.unmount();
    open(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    await screen.findByText("設定済み");
    expect(get).toHaveBeenCalledTimes(1);
    expect(refresh).toHaveBeenCalledTimes(1);

    await act(async () => finish());
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(2));
  });

  it("[SET-074][SET-075] 一覧の取得が終わるまで各モデルの欄の項目名と同じ行の右端に知らせ、失敗の理由と同時には出さない", async () => {
    const LOADING = "モデルの一覧を取得しています。";
    let finishClaude: (value: ModelListView) => void = () => {};
    let finishOpenAi: (value: ModelListView) => void = () => {};
    const { backend } = await prepare(
      {
        saved: { anthropic: view([choice("claude-opus-5-6")]) },
        fetched: {
          anthropic: new Promise((resolve) => (finishClaude = resolve)),
          openai: new Promise((resolve) => (finishOpenAi = resolve)),
        },
      },
      ["anthropic", "openai"],
      { companion: true },
    );
    open(backend);

    // 文字起こし・Claude・会議の相棒の 3 つの欄
    await waitFor(() => expect(screen.getAllByText(LOADING)).toHaveLength(3));
    // 知らせは画面と読み上げの対象で、項目名には含めず、各モデルの欄の中に出す
    const fields = ["モデル", "Claude のモデル", "相棒のモデル"].map((name) =>
      screen.getByLabelText(name, { selector: "select" }).closest(".model-field"),
    );
    screen.getAllByText(LOADING).forEach((notice, index) => {
      expect(notice).toBeVisible();
      expect(notice.closest('[aria-hidden="true"], label')).toBeNull();
      expect(notice.parentElement).toBe(fields[index]);
    });
    await act(async () => finishClaude(view([choice("claude-opus-5-6")])));
    expect(screen.getAllByText(LOADING)).toHaveLength(1);
    await act(async () => finishOpenAi(view(null, "応答がありません")));
    expect(screen.queryByText(LOADING)).not.toBeInTheDocument();
    expect(screen.getByText(/文字起こしのモデルの一覧を取得できませんでした/)).toBeInTheDocument();
  });

  it.each(["openrouter", "custom"] as const)(
    "[SET-076] 一覧を 1 度も読めていない %s は、取得中から絞り込みと「一覧から選ぶ」の欄を出し、操作できない",
    async (provider) => {
      const user = userEvent.setup();
      let finish: (value: ModelListView) => void = () => {};
      const { backend } = await prepare({ fetched: { [provider]: new Promise((resolve) => (finish = resolve)) } }, [], {
        transcriptionProvider: provider,
        transcriptionBaseUrl: "https://example.com/v1",
        transcriptionModel: "my-model",
      });
      await backend.setApiKey(provider, "key");
      open(backend);

      const select = await screen.findByLabelText("一覧から選ぶ");
      const filter = screen.getByLabelText("一覧を名前で絞り込む");
      expect(select).toBeDisabled();
      expect(labels(select)).toEqual(["取得中です"]);
      expect(filter).toBeDisabled();
      await user.type(filter, "alpha");
      expect(filter).toHaveValue("");
      expect(screen.getByText("モデルの一覧を取得しています。")).toBeInTheDocument();
      await act(async () => finish(view([choice("alpha-speech")])));
      expect(screen.getByLabelText("一覧から選ぶ")).toBe(select);
      expect(select).toBeEnabled();
      expect(filter).toBeEnabled();
      expect(ids(select)).toEqual(["", "alpha-speech"]);
      expect(labels(select)[0]).toBe("選んでください（1 件）");
    },
  );

  it.each(["openrouter", "custom"] as const)(
    "[SET-072][SET-076] 保存してある一覧がある %s は、取り直しの間も絞り込みと選択ができる",
    async (provider) => {
      const user = userEvent.setup();
      const { backend } = await prepare(
        {
          saved: { [provider]: view([choice("alpha-speech"), choice("beta-speech")]) },
          fetched: { [provider]: new Promise(() => {}) },
        },
        [],
        { transcriptionProvider: provider, transcriptionBaseUrl: "https://example.com/v1" },
      );
      await backend.setApiKey(provider, "key");
      open(backend);

      const select = await screen.findByLabelText("一覧から選ぶ");
      await waitFor(() => expect(select).toBeEnabled());
      expect(screen.getByText("モデルの一覧を取得しています。")).toBeInTheDocument();
      await user.type(screen.getByLabelText("一覧を名前で絞り込む"), "beta");
      expect(ids(select)).toEqual(["", "beta-speech"]);
    },
  );

  it.each(["openrouter", "custom"] as const)(
    "[SET-076] %s の取得が成功して 0 件のときは、件数を 0 件と表示する",
    async (provider) => {
      const { backend } = await prepare({ fetched: { [provider]: view([]) } }, [], {
        transcriptionProvider: provider,
        transcriptionBaseUrl: "https://example.com/v1",
      });
      await backend.setApiKey(provider, "key");
      open(backend);

      const select = await screen.findByLabelText("一覧から選ぶ");
      await waitFor(() => expect(select).toBeEnabled());
      expect(labels(select)).toEqual(["選んでください（0 件）"]);
      expect(screen.getByLabelText("一覧を名前で絞り込む")).toBeEnabled();
    },
  );

  it.each(["openai", "openrouter", "custom"] as const)(
    "[SET-061] キーを登録していない %s には、取得中の知らせと「一覧から選ぶ」の欄を出さない",
    async (provider) => {
      const { backend } = await prepare({}, [], {
        transcriptionProvider: provider,
        transcriptionBaseUrl: "https://example.com/v1",
      });
      open(backend);

      await screen.findByLabelText("議事録での自分の呼び名");
      await screen.findAllByText("未設定");
      expect(screen.queryByText("モデルの一覧を取得しています。")).not.toBeInTheDocument();
      expect(screen.queryByLabelText("一覧から選ぶ")).not.toBeInTheDocument();
      expect(screen.queryByLabelText("一覧を名前で絞り込む")).not.toBeInTheDocument();
    },
  );

  it("[SET-034] 絞り込みの欄の Esc は、文字があれば消去だけを行い、無ければ画面を閉じる", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const { backend } = await prepare({ fetched: { custom: view([choice("beta-speech")]) } }, [], {
      transcriptionProvider: "custom",
      transcriptionBaseUrl: "https://example.com/v1",
      transcriptionModel: "my-model",
    });
    await backend.setApiKey("custom", "key");
    open(backend, onClose);
    const filter = await screen.findByLabelText("一覧を名前で絞り込む");
    await waitFor(() => expect(filter).toBeEnabled());
    const composing = () => {
      fireEvent.keyDown(filter, { key: "Escape", isComposing: true });
      fireEvent.keyDown(filter, { key: "Escape", keyCode: 229 });
    };

    await user.type(filter, "beta");
    composing();
    expect(filter).toHaveValue("beta");
    await user.keyboard("{Escape}");
    expect(filter).toHaveValue("");
    composing();
    expect(onClose).not.toHaveBeenCalled();

    await user.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("[SET-077][CMP-037] 相棒の選択では、相棒の初期値のモデルに「（標準）」を付ける（アプリの一覧）", async () => {
    const { backend } = await prepare({}, [], { companion: true });
    open(backend);

    const claude = await claudeSelect();
    const companion = screen.getByLabelText("相棒のモデル");
    expect(labels(companion)).toContain("Claude Haiku 5.5（標準）（最も速くて安い）");
    expect(labels(companion)).toContain("Claude Opus 5.6");
    expect(labels(claude)).toContain("Claude Opus 5.6（標準）");
    expect(labels(claude)).toContain("Claude Haiku 5.5（最も速くて安い）");
  });

  it("[SET-077][CMP-037] 相棒の選択では、相棒の初期値のモデルに「（標準）」を付ける（接続先の一覧）", async () => {
    const { backend } = await prepare(
      { fetched: { anthropic: view([choice("claude-opus-5-6"), choice("claude-haiku-5-5")]) } },
      ["anthropic"],
      { companion: true },
    );
    open(backend);

    const claude = await claudeSelect();
    const companion = screen.getByLabelText("相棒のモデル");
    await waitFor(() => expect(labels(companion)).toEqual(["claude-opus-5-6", "claude-haiku-5-5（標準）"]));
    expect(labels(claude)).toEqual(["claude-opus-5-6（標準）", "claude-haiku-5-5"]);
  });

  it("「その他」のモデル名の欄に、仮の名前で保存して選び直せることを説明する", async () => {
    const user = userEvent.setup();
    const { backend } = await prepare({}, [], { transcriptionProvider: "custom" });
    open(backend);

    const help = "モデル名が分からないときは、仮の名前で保存し、API キーを保存した後に一覧から選び直せます。";
    expect(await screen.findByLabelText("モデル")).toHaveAccessibleDescription(help);
    await user.selectOptions(screen.getByLabelText("接続先"), "openrouter");
    expect(screen.queryByText(help)).not.toBeInTheDocument();
  });
});
