import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { SettingsDialogWithUpdater } from "../test/SettingsDialogWithUpdater";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend } from "../lib/memoryBackend";
import { COMPANION_PRICES, hourlyCostText, hourlyCostUsd, indexStatusText } from "../lib/companion";
import type { BrowserListing, Settings } from "../lib/types";

const FOLDER = "C:\\Users\\tabana\\Documents\\共有資料";

function setup(settings: Partial<Settings> = {}, pickFolder: () => string | null = () => FOLDER) {
  const backend = createMemoryBackend({ settings, pickFolder });
  const saveSettings = vi.spyOn(backend, "saveSettings");
  render(
    <BackendContext.Provider value={backend}>
      <SettingsDialogWithUpdater onClose={() => undefined} />
    </BackendContext.Provider>,
  );
  return { backend, saveSettings };
}

const section = async () => (await screen.findByRole("heading", { name: "会議の相棒" })).closest("section") as HTMLElement;
const companionCheck = () => screen.getByLabelText(/録音中に、聞かれたことに答える資料を探す（会議の相棒）/);

describe("会議の相棒の設定", () => {
  it("[CMP-036][CMP-077] 相棒は初期値でオン。送り先・送るもの・費用をいつも表示し、切り替えは「設定を保存」で保存する", async () => {
    const user = userEvent.setup();
    const { backend, saveSettings } = setup();
    const area = await section();
    expect(companionCheck()).toBeChecked();
    expect(area).toHaveTextContent(
      "見つかった資料は、画面右下の相棒のウィンドウと文字起こしの該当する発言の直後に表示します。",
    );
    const list = within(area).getByLabelText("会議の相棒が PC の外に送るもの");
    expect(list).toHaveTextContent("Anthropic（Claude）");
    expect(list).toHaveTextContent("資料を求めていそうな発言");
    expect(list).toHaveTextContent("題名・場所");
    expect(list).toHaveTextContent("「中身を送らない」にしたフォルダは、抜粋を送りません");
    expect(list).toHaveTextContent("お使いの Anthropic の API キーに請求されます。1 時間の会議で最大 約 0.03 ドル");

    // チェックを外しただけでは保存しない（確認のダイアログも出さない）
    const confirm = vi.spyOn(backend, "confirm");
    await user.click(companionCheck());
    expect(companionCheck()).not.toBeChecked();
    expect(confirm).not.toHaveBeenCalled();
    expect((await backend.getSettings()).companion).toBe(true);
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(saveSettings).toHaveBeenCalledOnce();
    expect((await backend.getSettings()).companion).toBe(false);
  });

  it("[CMP-077][CMP-054][CMP-055] 費用の目安は、相棒のモデルの単価で、判定 60 回・選択 15 回から計算する", () => {
    // 入力 60×1,500 + 15×4,500 = 157,500 トークン、出力 60×200 + 15×400 = 18,000 トークン
    expect(hourlyCostUsd("claude-haiku-5-5")).toBeCloseTo((157_500 * 0.1 + 18_000 * 0.5) / 1e6, 10);
    expect(hourlyCostUsd("claude-opus-5-5")).toBeCloseTo((157_500 * 4 + 18_000 * 20) / 1e6, 10);
    expect(hourlyCostText("claude-haiku-5-5")).toBe("1 時間の会議で最大 約 0.03 ドル");
    expect(hourlyCostText("claude-opus-5-5")).toBe("1 時間の会議で最大 約 0.99 ドル");
    expect(hourlyCostText("claude-sonnet-5-5")).toBe("1 時間の会議で最大 約 0.50 ドル");
    expect(hourlyCostText("claude-fable-5-2")).toBe("1 時間の会議で最大 約 1.98 ドル");
    expect(hourlyCostText("claude-opus-5-6")).toBe("1 時間の会議で最大 約 0.99 ドル");
    expect(hourlyCostText("claude-sonnet-5-6")).toBe("1 時間の会議で最大 約 0.50 ドル");
    expect(hourlyCostUsd("claude-future-9")).toBeNull();
    expect(hourlyCostText("claude-future-9")).toBe("費用の目安は不明です。このモデルの料金は、Anthropic の料金表で確かめてください");
    expect(Object.keys(COMPANION_PRICES).sort()).toEqual([
      "claude-fable-5-2",
      "claude-haiku-5-5",
      "claude-opus-5-5",
      "claude-opus-5-6",
      "claude-sonnet-5-5",
      "claude-sonnet-5-6",
    ]);
  });

  it("[IDX-016][IDX-120][IDX-121][CMP-077] 「Kiroscribe の過去のノート」は初期値でオン。送るものを表示し、切り替えは「設定を保存」で保存する", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const area = await section();
    const notes = within(area).getByLabelText(/Kiroscribe の過去のノート/);
    expect(notes).toBeChecked();
    expect(within(area).getByText(/見つかったノートの題名・作成日時と抜粋は、相棒が資料を選ぶときに Anthropic へ送られます/)).toBeInTheDocument();
    expect(within(area).getByLabelText("会議の相棒が PC の外に送るもの")).toHaveTextContent("過去のノートで見つかったノートの題名・作成日時と抜粋");

    const confirm = vi.spyOn(backend, "confirm");
    await user.click(notes);
    expect(confirm).not.toHaveBeenCalled();
    expect((await backend.getSettings()).companionNotes).toBe(true);
    expect(within(area).getByLabelText("会議の相棒が PC の外に送るもの")).not.toHaveTextContent("過去のノート");
    // 判定には、過去のノートをオフにしても、録音中のノートの題名を送る
    expect(within(area).getByLabelText("会議の相棒が PC の外に送るもの")).toHaveTextContent("録音中のノートの題名");
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).companionNotes).toBe(false));
  });

  it("[CMP-037] 相棒のモデルは Claude のモデルと同じ選択肢から選べ、初期値は claude-haiku-5-5。一覧にない値は残す", async () => {
    const user = userEvent.setup();
    setup();
    const area = await section();
    const select = within(area).getByLabelText("相棒のモデル") as HTMLSelectElement;
    expect(select.value).toBe("claude-haiku-5-5");
    expect(Array.from(select.options).map((o) => o.value)).toEqual([
      "claude-opus-5-6",
      "claude-sonnet-5-6",
      "claude-opus-5-5",
      "claude-sonnet-5-5",
      "claude-haiku-5-5",
      "claude-fable-5-2",
    ]);
    await user.selectOptions(select, "claude-opus-5-5");
    expect(within(area).getByLabelText("会議の相棒が PC の外に送るもの")).toHaveTextContent("約 0.99 ドル");
  });

  it("[CMP-037] 一覧にない相棒のモデルが保存されているときは、末尾に出して選んだままにする", async () => {
    const { backend } = setup({ companionModel: "claude-future-9" });
    const area = await section();
    const select = within(area).getByLabelText("相棒のモデル") as HTMLSelectElement;
    expect(select.value).toBe("claude-future-9");
    expect(Array.from(select.options).at(-1)?.value).toBe("claude-future-9");
    await userEvent.setup().click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).companionModel).toBe("claude-future-9"));
  });

  it("[IDX-001][IDX-036][IDX-037][IDX-034] フォルダを足すと、その場で保存し、パス・件数・「中身を送らない」・「外す」を表示する", async () => {
    const user = userEvent.setup();
    const { backend, saveSettings } = setup();
    const area = await section();
    expect(within(area).getByText(/足したフォルダの中の資料の題名・場所・抜粋は、相棒が資料を選ぶときに Anthropic へ送られます/)).toBeInTheDocument();
    expect(within(area).queryByRole("list")).not.toBeInTheDocument();

    await user.click(within(area).getByRole("button", { name: "フォルダを追加…" }));
    const row = (await within(area).findByText(FOLDER)).closest("li") as HTMLElement;
    expect(within(row).getByText("12 件")).toBeInTheDocument();
    const noContent = within(row).getByLabelText("中身を送らない");
    expect(noContent).not.toBeChecked();
    expect(saveSettings).not.toHaveBeenCalled();
    expect((await backend.getSearchIndexStatus()).folders.map((f) => f.path)).toEqual([FOLDER]);

    await user.click(noContent);
    await waitFor(() => expect(within(row).getByLabelText("中身を送らない")).toBeChecked());
    expect((await backend.getSearchIndexStatus()).folders[0].noContent).toBe(true);
    expect(saveSettings).not.toHaveBeenCalled();

    // 同じフォルダは 2 回足さない
    await user.click(within(area).getByRole("button", { name: "フォルダを追加…" }));
    await waitFor(async () => expect((await backend.getSearchIndexStatus()).folders).toHaveLength(1));

    await user.click(within(row).getByRole("button", { name: `${FOLDER} を外す` }));
    await waitFor(() => expect(within(area).queryByText(FOLDER)).not.toBeInTheDocument());
    expect((await backend.getSearchIndexStatus()).folders).toEqual([]);
    expect(saveSettings).not.toHaveBeenCalled();
  });

  it("フォルダを選ぶダイアログを取り消したら、何も足さない", async () => {
    const user = userEvent.setup();
    const { backend } = setup({}, () => null);
    const area = await section();
    await user.click(within(area).getByRole("button", { name: "フォルダを追加…" }));
    await waitFor(async () => expect((await backend.getSearchIndexStatus()).folders).toEqual([]));
    expect(within(area).queryByRole("list")).not.toBeInTheDocument();
  });

  it("[IDX-088][IDX-003][IDX-095][IDX-054] 索引の状態と、一部だけ入れたフォルダ・見つからないフォルダ・確認が必要なフォルダを表示する", async () => {
    const { backend } = setup();
    const area = await section();
    const folder = { noContent: false, missing: false, truncated: false, unconfirmed: false };
    backend.setSearchIndexStatus({
      state: "building",
      done: 1234,
      total: 5000,
      folders: [
        { ...folder, path: "D:\\多い", files: 20000, truncated: true },
        { ...folder, path: "E:\\外した", files: 3, missing: true },
        { ...folder, path: "F:\\前の設定", files: 0, unconfirmed: true },
      ],
    });
    expect(await within(area).findByText("索引を作っています（1,234 / 5,000 件）")).toBeInTheDocument();
    const many = within(area).getByText("D:\\多い").closest("li") as HTMLElement;
    expect(many).toHaveTextContent("20,000 件・一部だけ索引に入れています（20,000 件まで）");
    const missing = within(area).getByText("E:\\外した").closest("li") as HTMLElement;
    expect(missing).toHaveTextContent("見つかりません");
    const unconfirmed = within(area).getByText("F:\\前の設定").closest("li") as HTMLElement;
    expect(unconfirmed).toHaveTextContent("確認が必要です。「フォルダを追加…」で、このフォルダをもう一度選んでください");
    expect(unconfirmed).not.toHaveTextContent("0 件");
    expect(within(area).getByRole("button", { name: "索引を作り直す" })).toBeDisabled();

    const updatedAt = new Date(2026, 10, 27, 11, 20).getTime();
    backend.setSearchIndexStatus({ state: "ready", done: 0, total: 0, files: 5000, updatedAt });
    expect(await within(area).findByText("索引に入っています: 5,000 件（11:20 に更新）")).toBeInTheDocument();
  });

  it("[IDX-088] 開いた直後、待ち受けの登録が済むまでに届いた知らせも、登録が済んでから読み直して表示する", async () => {
    const backend = createMemoryBackend({ settings: { companion: true } });
    const subscribe = backend.onSearchIndexStatus.bind(backend);
    let ready = () => undefined as void;
    vi.spyOn(backend, "onSearchIndexStatus").mockImplementation((cb, onReady) => {
      let registered = false;
      const off = subscribe((status) => registered && cb(status));
      ready = () => {
        registered = true;
        onReady?.();
      };
      return off;
    });
    const before = await backend.getSearchIndexStatus();
    vi.spyOn(backend, "getSearchIndexStatus").mockResolvedValueOnce({ ...before, state: "building" });
    render(
      <BackendContext.Provider value={backend}>
        <SettingsDialogWithUpdater onClose={() => undefined} />
      </BackendContext.Provider>,
    );
    const area = await section();
    expect(await within(area).findByText("索引を作っています")).toBeInTheDocument();
    // 登録が済む前に、作り終えた知らせが届く（受け取れない）
    backend.setSearchIndexStatus({ state: "ready", files: 3, updatedAt: null });
    ready();
    expect(await within(area).findByText("索引に入っています: 3 件")).toBeInTheDocument();
  });

  it("[IDX-088] 索引の状態の文", () => {
    const base = { done: 0, total: 0, files: 0, updatedAt: null, folders: [], browser: [], revision: 0 };
    expect(indexStatusText({ ...base, state: "building", done: 1234, total: 5000 })).toBe("索引を作っています（1,234 / 5,000 件）");
    expect(indexStatusText({ ...base, state: "ready", files: 5000, updatedAt: new Date(2026, 0, 1, 9, 5).getTime() })).toBe(
      "索引に入っています: 5,000 件（9:05 に更新）",
    );
    expect(indexStatusText({ ...base, state: "off" })).toBe("会議の相棒がオフのため、索引は作っていません");
    expect(indexStatusText({ ...base, state: "erasing" })).toBe("会議の相棒をオフにしたため、索引の中身を消しています");
  });

  it("[IDX-011][IDX-103][IDX-028] 「索引を作り直す」は相棒がオンのときだけ押せる。オフにして保存すると、索引を空にする", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const area = await section();
    await user.click(within(area).getByRole("button", { name: "フォルダを追加…" }));
    await within(area).findByText("12 件");
    const rebuild = vi.spyOn(backend, "rebuildSearchIndex");
    await user.click(within(area).getByRole("button", { name: "索引を作り直す" }));
    expect(rebuild).toHaveBeenCalledOnce();

    await user.click(companionCheck());
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    expect(await within(area).findByText("会議の相棒がオフのため、索引は作っていません")).toBeInTheDocument();
    expect(within(area).getByText("0 件")).toBeInTheDocument();
    expect(within(area).getByText(FOLDER)).toBeInTheDocument();
    expect(within(area).getByRole("button", { name: "索引を作り直す" })).toBeDisabled();
    await expect(backend.rebuildSearchIndex()).rejects.toBe("会議の相棒がオフのときは、索引を作り直せません");
  });

  it("[IDX-088] 相棒をオンにした通知が完了の後に届いても、作成中の表示に戻らない", async () => {
    const user = userEvent.setup();
    const { backend } = setup({ companion: false });
    const area = await section();
    await user.click(companionCheck());
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    const accepted = (await backend.getSearchIndexStatus()).revision + 1;
    act(() => backend.setSearchIndexStatus({ state: "ready", files: 3, updatedAt: null, revision: accepted + 1 }));
    expect(within(area).getByText("索引に入っています: 3 件")).toBeInTheDocument();
    act(() => backend.setSearchIndexStatus({ state: "building", revision: accepted }));
    expect(within(area).getByText("索引に入っています: 3 件")).toBeInTheDocument();
  });

  it("[IDX-088] 戻り値より先に届いた新しい知らせを、古い戻り値で上書きしない", async () => {
    const { backend } = setup();
    const area = await section();
    // 作り直しの戻り値（作っている途中）が届く前に、作り終えた知らせが届く
    vi.spyOn(backend, "rebuildSearchIndex").mockImplementation(async () => {
      const building = { ...(await backend.getSearchIndexStatus()), state: "building" as const };
      backend.setSearchIndexStatus({ state: "ready", files: 7, updatedAt: new Date(2026, 10, 27, 9, 0).getTime(), revision: building.revision + 2 });
      return { ...building, revision: building.revision + 1 };
    });
    const rebuild = within(area).getByRole("button", { name: "索引を作り直す" });
    await waitFor(() => expect(rebuild).toBeEnabled());
    vi.useFakeTimers();
    try {
      fireEvent.click(rebuild);
      // 戻り値が画面に反映される時点より後まで時計を進める
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_000);
      });
    } finally {
      vi.useRealTimers();
    }
    expect(within(area).getByText("索引に入っています: 7 件（9:00 に更新）")).toBeInTheDocument();
  });

  it("[IDX-034] 「中身を送らない」を切り替えても、索引の状態と更新した時刻は変わらない", async () => {
    const user = userEvent.setup();
    const { backend } = setup();
    const area = await section();
    await user.click(within(area).getByRole("button", { name: "フォルダを追加…" }));
    await within(area).findByText("12 件");
    const before = await backend.getSearchIndexStatus();
    await user.click(within(area).getByLabelText("中身を送らない"));
    await waitFor(async () => expect((await backend.getSearchIndexStatus()).folders[0].noContent).toBe(true));
    const after = await backend.getSearchIndexStatus();
    expect(after.state).toBe(before.state);
    expect(after.updatedAt).toBe(before.updatedAt);

    // 一覧にあるフォルダを選び直しても、何も変えない
    await user.click(within(area).getByRole("button", { name: "フォルダを追加…" }));
    expect((await backend.getSearchIndexStatus()).revision).toBe(after.revision);
  });

  it("[CMP-077][CMP-055] 料金の分からないモデルでは、多めに見積もった額とは書かない", async () => {
    setup({ companionModel: "claude-future-9" });
    const area = await section();
    const list = within(area).getByLabelText("会議の相棒が PC の外に送るもの");
    expect(list).toHaveTextContent("費用の目安は不明です。このモデルの料金は、Anthropic の料金表で確かめてください");
    expect(list).not.toHaveTextContent("多めに見積もった額");
  });
});

describe("会議の相棒の欄の説明と、オフにしたときの探し先", () => {
  it("[IDX-036] 欄に、送る場所はフォルダの名前と、そこからの相対のパスであることを表示する", async () => {
    setup();
    const area = await section();
    expect(within(area).getByLabelText("会議の相棒が PC の外に送るもの")).toHaveTextContent(
      "探すフォルダで見つかった資料の題名・場所（フォルダの名前と、そこからの相対のパス）・抜粋",
    );
  });

  it("[IDX-028] 相棒をオフにして保存しても、探し先ごとのオンとオフを変えない", async () => {
    const user = userEvent.setup();
    const sources = {
      companionNotes: false,
      companionBrowser: true,
      browserProfiles: [{ browser: "chrome" as const, dir: "Default" }],
    };
    const { backend } = setup({ companion: true, ...sources });
    await section();
    await user.click(companionCheck());
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).companion).toBe(false));
    expect(await backend.getSettings()).toMatchObject(sources);
  });
});

describe("ブラウザの履歴とブックマークの設定", () => {
  const browserCheck = () => screen.getByLabelText(/^ブラウザの履歴とブックマーク（Chrome・Edge）/);
  const sends = () => screen.getByLabelText("会議の相棒が PC の外に送るもの");
  const profiles = () => screen.queryByRole("group", { name: "探すプロファイル" });
  const LISTINGS: BrowserListing[] = [
    {
      browser: "chrome",
      profiles: [
        { browser: "chrome", dir: "Default", name: "仕事用" },
        { browser: "chrome", dir: "Profile 1", name: "個人用" },
      ],
      failure: null,
    },
    { browser: "edge", profiles: [], failure: "missing" },
  ];

  function setupBrowser(settings: Partial<Settings> = {}) {
    const rendered = setup(settings);
    const list = vi.spyOn(rendered.backend, "getBrowserProfiles").mockResolvedValue(LISTINGS);
    return { ...rendered, list };
  }

  it("[IDX-020][IDX-064][IDX-065][IDX-029][IDX-067][IDX-025][IDX-080] 初期値はオフで、オンにするまでプロファイルを読まない。オンにして選び、「設定を保存」で保存する", async () => {
    const user = userEvent.setup();
    const { backend, list } = setupBrowser();
    await section();
    expect(browserCheck()).not.toBeChecked();
    expect(profiles()).not.toBeInTheDocument();
    expect(list).not.toHaveBeenCalled();
    expect(sends()).not.toHaveTextContent("ブラウザ");
    const description = browserCheck().closest("label") as HTMLElement;
    expect(description).toHaveTextContent("クエリとフラグメントを除いた URL は、相棒が資料を選ぶときに Anthropic へ送られます");
    expect(description).toHaveTextContent("ブックマークのフォルダの名前は送られません");
    expect(description).toHaveTextContent("ほかの端末から同期された履歴と、アカウントに保存したブックマークも含まれることがあります");

    await user.click(browserCheck());
    const work = await screen.findByRole("checkbox", { name: "Chrome: 仕事用" });
    expect(work).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: "Chrome: 個人用" })).not.toBeChecked();
    expect(profiles()).toHaveTextContent("Edge: 見つかりません");
    expect(profiles()).toHaveTextContent("探すプロファイルを選んでください。");
    expect(sends()).toHaveTextContent("クエリとフラグメントを除いた URL");
    expect(sends()).toHaveTextContent("ブラウザの履歴の全体・ブックマークのフォルダの名前は送りません");

    await user.click(work);
    expect(profiles()).not.toHaveTextContent("探すプロファイルを選んでください。");
    // 保存するまでは、オフのまま
    expect((await backend.getSettings()).companionBrowser).toBe(false);
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).companionBrowser).toBe(true));
    expect((await backend.getSettings()).browserProfiles).toEqual([{ browser: "chrome", dir: "Default" }]);
  });

  it("[IDX-065] ブラウザをオンにしてプロファイルを選んでも、保存せずに閉じるとオフのままにする", async () => {
    const user = userEvent.setup();
    const { backend, saveSettings } = setupBrowser();
    await section();
    await user.click(browserCheck());
    await user.click(await screen.findByRole("checkbox", { name: "Chrome: 仕事用" }));
    await user.click(screen.getAllByRole("button", { name: "閉じる" })[1]);

    expect(saveSettings).not.toHaveBeenCalled();
    const saved = await backend.getSettings();
    expect(saved.companionBrowser).toBe(false);
    expect(saved.browserProfiles).toEqual([]);
  });

  it("[IDX-068] オフにすると一覧を閉じ、もう一度オンにすると同じ選択で表示する", async () => {
    const user = userEvent.setup();
    const { backend } = setupBrowser({
      companionBrowser: true,
      browserProfiles: [{ browser: "chrome", dir: "Profile 1" }],
    });
    expect(await screen.findByRole("checkbox", { name: "Chrome: 個人用" })).toBeChecked();

    await user.click(browserCheck());
    expect(profiles()).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "設定を保存" }));
    await waitFor(async () => expect((await backend.getSettings()).companionBrowser).toBe(false));
    expect((await backend.getSettings()).browserProfiles).toEqual([{ browser: "chrome", dir: "Profile 1" }]);

    await user.click(browserCheck());
    expect(await screen.findByRole("checkbox", { name: "Chrome: 個人用" })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: "Chrome: 仕事用" })).not.toBeChecked();
  });

  it("[IDX-084] 読めなかった履歴とブックマークの理由を表示し、一覧にないプロファイルは選択を外せる", async () => {
    const user = userEvent.setup();
    const backend = createMemoryBackend({
      settings: {
        companionBrowser: true,
        browserProfiles: [
          { browser: "chrome", dir: "Default" },
          { browser: "chrome", dir: "Profile 1" },
          { browser: "edge", dir: "Profile 9" },
        ],
      },
    });
    vi.spyOn(backend, "getBrowserProfiles").mockResolvedValue(LISTINGS);
    const status = await backend.getSearchIndexStatus();
    vi.spyOn(backend, "getSearchIndexStatus").mockResolvedValue({
      ...status,
      browser: [
        { browser: "chrome", dir: "Default", kind: "history", reason: "writing" },
        { browser: "chrome", dir: "Default", kind: "bookmark", reason: "unsupported" },
        { browser: "edge", dir: "Profile 9", kind: "history", reason: "unopenable" },
        { browser: "chrome", dir: "Profile 1", kind: "history", reason: "copyFailed" },
      ],
    });
    render(
      <BackendContext.Provider value={backend}>
        <SettingsDialogWithUpdater onClose={() => undefined} />
      </BackendContext.Provider>,
    );

    const work = await screen.findByRole("checkbox", { name: /^Chrome: 仕事用/ });
    await waitFor(() => expect(work.closest("label")).toHaveTextContent("履歴: 書き込み中"));
    expect(work.closest("label")).toHaveTextContent("ブックマーク: 対応していない形式");
    const personal = screen.getByRole("checkbox", { name: /^Chrome: 個人用/ });
    expect(personal.closest("label")).toHaveTextContent("履歴: 写しを作れない");
    const gone = screen.getByRole("checkbox", { name: /^Edge: Profile 9/ });
    expect(gone.closest("label")).toHaveTextContent("履歴: 開けません");
    await user.click(gone);
    expect(screen.queryByRole("checkbox", { name: /^Edge: Profile 9/ })).not.toBeInTheDocument();
  });
});
