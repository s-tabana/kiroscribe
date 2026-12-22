import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { SettingsDialogWithUpdater } from "../test/SettingsDialogWithUpdater";
import { BackendContext } from "../lib/backend";
import { createMemoryBackend, type MemoryBackend } from "../lib/memoryBackend";
import type { RevisedSettings } from "../lib/types";

// 設定画面の「会議の自動録音」の表示は、読み取り・保存の応答・通知が届く順番によらず、保存した値と同じになる。
// 値には通し番号が付いていて、画面は、持っている番号より新しい値だけを使う。

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const auto = () => screen.getByLabelText<HTMLInputElement>(/会議を検出したら自動で録音/);
const click = () => fireEvent.click(auto());
const rename = (value: string) =>
  fireEvent.change(screen.getByLabelText("議事録での自分の呼び名"), { target: { value } });
const save = () => fireEvent.click(screen.getByRole("button", { name: "設定を保存" }));
const stored = async (backend: MemoryBackend) => (await backend.getSettings()).autoRecordMeetings;
const toggle = (backend: MemoryBackend) => act(async () => { await backend.toggleAutoRecordFromTray(); });

function open(backend: MemoryBackend) {
  return render(
    <BackendContext.Provider value={backend}>
      <SettingsDialogWithUpdater onClose={() => {}} />
    </BackendContext.Provider>,
  );
}

/** 通知を保留し、あとで順番を選んで、いま開いている画面に届ける。 */
function holdNotices(backend: MemoryBackend) {
  const queue: RevisedSettings[] = [];
  let deliver: (settings: RevisedSettings) => void = () => {};
  const listen = backend.onSettingsChanged;
  vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
    deliver = cb;
    return listen((settings) => { queue.push(settings); });
  });
  return {
    queue,
    send: (settings: RevisedSettings) => act(async () => deliver(settings)),
  };
}

/** 保存の応答を、書き込みのあとで止める。 */
function holdSave(backend: MemoryBackend, outcome: "success" | "failure" = "success") {
  const write = backend.saveSettings;
  let respond!: () => void;
  const waiting = new Promise<void>((resolve) => { respond = resolve; });
  const request = vi.spyOn(backend, "saveSettings").mockImplementationOnce(async (...args) => {
    if (outcome === "failure") {
      await waiting;
      throw "入力エラー";
    }
    const saved = await write(...args);
    await waiting;
    return saved;
  });
  return { request, respond: () => act(async () => respond()) };
}

/** 次の設定の読み取りを、状態を読んだあとで止める。 */
function holdRead(backend: MemoryBackend) {
  const read = backend.getSettings;
  let resume!: () => void;
  const waiting = new Promise<void>((resolve) => { resume = resolve; });
  const request = vi.spyOn(backend, "getSettings").mockImplementationOnce(async () => {
    const snapshot = await read();
    await waiting;
    return snapshot;
  });
  return { request, resume: () => act(async () => resume()) };
}

describe("設定画面の自動録音: 課題の事象の順番", () => {
  it.each([true, false])(
    "[TRY-004] 保存より前の切り替えの通知が、開き直した後の読み直しの途中に届いても、保存値とトレイのチェックに合わせる（初期値 %s）",
    async (initial) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const notices = holdNotices(backend);
      const first = open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");

      // トレイで 2 回切り替える。通知は届かない。
      await toggle(backend);
      await toggle(backend);
      expect(notices.queue).toHaveLength(2);
      // 画面で自動録音を変えて保存する。書き込みは終わっているが、応答は届かない。
      click();
      const saving = holdSave(backend);
      await act(async () => { save(); });
      // 保存が終わる前に、設定を閉じて開き直す。
      first.unmount();
      await act(async () => { open(backend); });
      expect(auto().checked).toBe(!initial);
      // 保存の応答が届き、画面が設定を読み直す。その途中に、保存より前の通知が届く。
      const reading = holdRead(backend);
      await saving.respond();
      expect(reading.request).toHaveBeenCalledOnce();
      for (const notice of notices.queue) await notices.send(notice);
      await reading.resume();

      expect(await stored(backend)).toBe(!initial);
      expect(auto().checked).toBe(!initial);
      // 保存し直しても、自動録音は変わらない。
      rename("再保存");
      const again = vi.spyOn(backend, "saveSettings");
      await act(async () => { save(); });
      expect(again).toHaveBeenLastCalledWith(expect.objectContaining({ myName: "再保存" }), false);
      expect(await stored(backend)).toBe(!initial);
    },
  );

  it.each([true, false])(
    "[TRY-004] 読み直しの途中に、保存より後の切り替えの通知が届いたときは、その値を表示する（初期値 %s）",
    async (initial) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const notices = holdNotices(backend);
      const first = open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      click();
      const saving = holdSave(backend);
      await act(async () => { save(); });
      first.unmount();
      await act(async () => { open(backend); });
      const reading = holdRead(backend);
      await saving.respond();
      // 読み取りは、保存した値を返す。そのあとに切り替えて、通知が先に届く。
      await toggle(backend);
      expect(notices.queue.at(-1)?.autoRecordMeetings).toBe(initial);
      await notices.send(notices.queue.at(-1)!);
      await reading.resume();

      expect(await stored(backend)).toBe(initial);
      expect(auto().checked).toBe(initial);
    },
  );

  it("[TRY-004] 読み直しの途中に通知が届かないときの動きは変わらない", async () => {
    const backend = createMemoryBackend();
    const first = open(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    click();
    const saving = holdSave(backend);
    await act(async () => { save(); });
    first.unmount();
    await act(async () => { open(backend); });
    await saving.respond();
    expect(auto().checked).toBe(false);
    expect(await stored(backend)).toBe(false);
    expect(screen.getByRole("button", { name: "設定を保存" })).toBeEnabled();
  });
});

describe("設定画面の自動録音: 開いた直後と保存の失敗", () => {
  it.each([true, false])(
    "[TRY-004] 最初の読み込みの途中に、前の切り替えの通知が届いても、保存値とトレイのチェックに合わせる（初期値 %s）",
    async (initial) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const notices = holdNotices(backend);
      // 画面を開く前に 2 回切り替えて、通知を保留する。画面は、あとで届く通知の購読を持つ。
      const listening = open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      await toggle(backend);
      await toggle(backend);
      listening.unmount();

      const reading = holdRead(backend);
      await act(async () => { open(backend); });
      expect(reading.request).toHaveBeenCalledOnce();
      // 読み取りの応答（番号 2）より前の切り替えの通知を、後ろから届ける。
      for (const notice of [...notices.queue].reverse()) await notices.send(notice);
      await reading.resume();

      expect(await stored(backend)).toBe(initial);
      expect(auto().checked).toBe(initial);
      rename("再保存");
      const again = vi.spyOn(backend, "saveSettings");
      await act(async () => { save(); });
      expect(again).toHaveBeenLastCalledWith(expect.anything(), false);
      expect(await stored(backend)).toBe(initial);
    },
  );

  it.each([true, false])(
    "[TRY-004] 最初の読み込みより前に届いた通知のほうが新しいときは、通知の値を表示する（初期値 %s）",
    async (initial) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const read = backend.getSettings;
      let respond!: () => void;
      const waiting = new Promise<void>((resolve) => { respond = resolve; });
      // 読み取りは切り替えの前の状態を返し、応答は切り替えの通知より遅れる。
      vi.spyOn(backend, "getSettings").mockImplementationOnce(async () => {
        const snapshot = await read();
        await waiting;
        return snapshot;
      });
      await act(async () => { open(backend); });
      await toggle(backend);
      await act(async () => respond());
      expect(await stored(backend)).toBe(!initial);
      expect(auto().checked).toBe(!initial);
    },
  );

  it.each([
    { when: "保存の途中", initial: true },
    { when: "保存の途中", initial: false },
    { when: "失敗の後の読み直しの途中", initial: true },
    { when: "失敗の後の読み直しの途中", initial: false },
    { when: "読み直しの後", initial: true },
    { when: "読み直しの後", initial: false },
  ])(
    "[TRY-004] 保存が失敗し、$when に古い通知が届いても、保存値に合わせ、保存し直しても値が変わらない（初期値 $initial）",
    async ({ when, initial }) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const notices = holdNotices(backend);
      open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      // 切り替えを 2 回して、保存値は初期値のまま、通知（番号 1・2）が保留になる。
      await toggle(backend);
      await toggle(backend);
      const [older, newer] = notices.queue;
      expect([older.autoRecordMeetings, newer.autoRecordMeetings]).toEqual([!initial, initial]);

      rename("保存前");
      const failing = holdSave(backend, "failure");
      await act(async () => { save(); });
      // 通知を、新しいほうから届ける。古い通知が最後に届く。
      const deliver = async () => { await notices.send(newer); await notices.send(older); };
      if (when === "保存の途中") await deliver();
      const reading = holdRead(backend);
      await failing.respond();
      expect(screen.getByRole("status")).toHaveTextContent("入力エラー");
      if (when === "失敗の後の読み直しの途中") await deliver();
      await reading.resume();
      if (when === "読み直しの後") await deliver();

      expect(await stored(backend)).toBe(initial);
      expect(auto().checked).toBe(initial);
      rename("再保存");
      const again = vi.spyOn(backend, "saveSettings");
      await act(async () => { save(); });
      expect(again).toHaveBeenLastCalledWith(expect.objectContaining({ myName: "再保存" }), false);
      expect(await stored(backend)).toBe(initial);
    },
  );

  it.each([true, false])(
    "[TRY-004] 保存が失敗したとき、画面で変えた自動録音は残り、保存し直すとその値が保存される（初期値 %s）",
    async (initial) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      click();
      const failing = holdSave(backend, "failure");
      await act(async () => { save(); });
      await failing.respond();
      expect(screen.getByRole("status")).toHaveTextContent("入力エラー");
      expect(auto().checked).toBe(!initial);
      expect(await stored(backend)).toBe(initial);

      const again = vi.spyOn(backend, "saveSettings");
      await act(async () => { save(); });
      expect(again).toHaveBeenLastCalledWith(expect.objectContaining({ autoRecordMeetings: !initial }), true);
      expect(await stored(backend)).toBe(!initial);
      expect(auto().checked).toBe(!initial);
    },
  );

  it.each([true, false])(
    "[TRY-004] 画面で変えた後に古い通知が届いても変えた値が残り、新しい切り替えの通知が届いたときは切り替えた値を表示する（初期値 %s）",
    async (initial) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const notices = holdNotices(backend);
      const recorder = open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      await toggle(backend);
      await toggle(backend);
      recorder.unmount();
      const stale = [...notices.queue];

      await act(async () => { open(backend); });
      click();
      expect(auto().checked).toBe(!initial);
      for (const notice of stale) await notices.send(notice);
      expect(auto().checked).toBe(!initial);

      // 画面で変えた後に、トレイで 2 回切り替える。新しい通知の最後の値を表示する。
      await toggle(backend);
      await toggle(backend);
      const fresh = notices.queue.slice(-2);
      expect(fresh.map((notice) => notice.autoRecordMeetings)).toEqual([!initial, initial]);
      await notices.send(fresh[0]);
      expect(auto().checked).toBe(!initial);
      await notices.send(fresh[1]);
      expect(auto().checked).toBe(initial);
      expect(await stored(backend)).toBe(initial);
    },
  );
});

describe("設定画面の自動録音: 古い通知のあとの編集と、最後のトレイの切り替え", () => {
  it.each([
    { initial: true, failure: false, early: false },
    { initial: true, failure: false, early: true },
    { initial: true, failure: true, early: false },
    { initial: true, failure: true, early: true },
    { initial: false, failure: false, early: false },
    { initial: false, failure: false, early: true },
    { initial: false, failure: true, early: false },
    { initial: false, failure: true, early: true },
  ])(
    "[TRY-004] 古い通知のあとに画面で変えても、最後のトレイの切り替えを表示し、保存し直しても戻さない（初期値 $initial、保存の失敗 $failure、最後の通知が応答より先 $early）",
    async ({ initial, failure, early }) => {
      const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
      const notices = holdNotices(backend);
      open(backend);
      await screen.findByLabelText("議事録での自分の呼び名");
      rename("最初");
      // 保存の前に切り替えて、通知を保留にする。初期値がオンなら 2 回、オフなら 1 回切り替える。
      await toggle(backend);
      if (initial) await toggle(backend);
      const old = [...notices.queue];
      const saving = holdSave(backend, failure ? "failure" : "success");
      await act(async () => { save(); });
      // 古い通知が届く。その後に画面で変える。
      for (const notice of old) await notices.send(notice);
      click();
      click();
      // 最後に、トレイで切り替える。
      await toggle(backend);
      const last = notices.queue.at(-1)!;
      if (early) await notices.send(last);
      await saving.respond();
      if (!early) await notices.send(last);

      const finalValue = await stored(backend);
      expect(auto().checked).toBe(finalValue);
      rename("再保存");
      const again = vi.spyOn(backend, "saveSettings");
      await act(async () => { save(); });
      expect(again).toHaveBeenLastCalledWith(expect.objectContaining({ myName: "再保存" }), false);
      expect(await stored(backend)).toBe(finalValue);
    },
  );

  it("[TRY-004] 保存を始める前の同じ画面で、保存の応答より前にトレイで切り替えても、保存し直しで戻さない", async () => {
    const backend = createMemoryBackend({ settings: { autoRecordMeetings: true } });
    const notices = holdNotices(backend);
    open(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    rename("変更1");
    const saving = holdSave(backend);
    await act(async () => { save(); });
    // 保存中に、画面で変えて元に戻し、そのあとトレイでオフにする。通知は応答の後に届く。
    click();
    click();
    expect(auto().checked).toBe(true);
    await toggle(backend);
    await saving.respond();
    await notices.send(notices.queue[0]);

    expect(await stored(backend)).toBe(false);
    expect(auto().checked).toBe(false);
    rename("変更2");
    const again = vi.spyOn(backend, "saveSettings");
    await act(async () => { save(); });
    expect(again).toHaveBeenLastCalledWith(expect.anything(), false);
    expect(await stored(backend)).toBe(false);
  });

  it("[TRY-004] 開き直した後に、画面で変えて元に戻し、トレイでオフにしても、前の保存の応答の後の再保存で戻さない", async () => {
    const backend = createMemoryBackend({ settings: { autoRecordMeetings: true } });
    const first = open(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    rename("変更1");
    const saving = holdSave(backend);
    await act(async () => { save(); });
    first.unmount();

    const notices = holdNotices(backend);
    await act(async () => { open(backend); });
    click();
    click();
    expect(auto().checked).toBe(true);
    await toggle(backend);
    await saving.respond();
    await notices.send(notices.queue[0]);

    expect(await stored(backend)).toBe(false);
    expect(auto().checked).toBe(false);
    rename("変更2");
    const again = vi.spyOn(backend, "saveSettings");
    await act(async () => { save(); });
    expect(again).toHaveBeenLastCalledWith(expect.anything(), false);
    expect(await stored(backend)).toBe(false);
  });

  it("[TRY-004] 保存の失敗の後に、画面で元に戻してからトレイでオフにしても、読み直しの後の再保存で戻さない", async () => {
    const backend = createMemoryBackend({ settings: { autoRecordMeetings: true } });
    const notices = holdNotices(backend);
    open(backend);
    await screen.findByLabelText("議事録での自分の呼び名");
    click();
    const failing = holdSave(backend, "failure");
    await act(async () => { save(); });
    click();
    await toggle(backend);
    await failing.respond();
    await notices.send(notices.queue[0]);

    expect(await stored(backend)).toBe(false);
    expect(auto().checked).toBe(false);
    rename("変更2");
    const again = vi.spyOn(backend, "saveSettings");
    await act(async () => { save(); });
    expect(again).toHaveBeenLastCalledWith(expect.anything(), false);
    expect(await stored(backend)).toBe(false);
  });
});

// ---- 届く順番を入れ替える、固定した乱数の種のテスト ----

/** 乱数（mulberry32）。種を固定して、同じ順番を繰り返す。 */
function random(seed: number) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

type Delivery =
  | { type: "reread-call"; instance: number }
  | { type: "read"; instance: number; initial: boolean; value: RevisedSettings }
  | { type: "notice"; instance: number; value: RevisedSettings }
  | { type: "saved"; instance: number; value: RevisedSettings }
  | { type: "click"; instance: number };

interface Instance {
  id: number;
  reads: number;
  /** 設定を開いたときに、前の画面の保存が終わっていなかったか */
  afterPendingSave: boolean;
}

/**
 * 読み取り・保存の応答・通知を、すぐには届けずに保留にし、乱数の順番で届ける。
 * 本体の値は、読み取りと保存の時点の値を、応答に載せて返す。
 */
function scrambledWorld(initial: boolean, next: () => number) {
  const backend = createMemoryBackend({ settings: { autoRecordMeetings: initial } });
  const pending: { release: () => void }[] = [];
  const log: Delivery[] = [];
  let current: Instance | null = null;
  let seq = 0;
  let pendingSaves = 0;
  const subscriptions = new Set<number>();

  const listen = backend.onSettingsChanged;
  vi.spyOn(backend, "onSettingsChanged").mockImplementation(async (cb) => {
    const owner = current!;
    const id = ++seq;
    subscriptions.add(id);
    const unsubscribe = await listen((value) => {
      pending.push({
        release: () => {
          if (!subscriptions.has(id)) return;
          log.push({ type: "notice", instance: owner.id, value });
          cb(value);
        },
      });
    });
    return () => {
      subscriptions.delete(id);
      unsubscribe();
    };
  });

  const read = backend.getSettings;
  vi.spyOn(backend, "getSettings").mockImplementation(() => {
    const owner = current!;
    const initialRead = owner.reads++ === 0;
    if (!initialRead) log.push({ type: "reread-call", instance: owner.id });
    const snapshot = read();
    return new Promise((resolve) => {
      pending.push({
        release: () => {
          void snapshot.then((value) => {
            log.push({ type: "read", instance: owner.id, initial: initialRead, value });
            resolve(value);
          });
        },
      });
    });
  });

  const write = backend.saveSettings;
  let failNext = false;
  vi.spyOn(backend, "saveSettings").mockImplementation((settings, changed) => {
    const owner = current!;
    const fails = failNext;
    failNext = false;
    pendingSaves += 1;
    const applied = fails ? null : write(settings, changed);
    return new Promise((resolve, reject) => {
      pending.push({
        release: () => {
          pendingSaves -= 1;
          if (!applied) return reject("入力エラー");
          void applied.then((value) => {
            log.push({ type: "saved", instance: owner.id, value });
            resolve(value);
          });
        },
      });
    });
  });

  const deliverOne = async () => {
    const [message] = pending.splice(Math.floor(next() * pending.length), 1);
    await act(async () => { message.release(); });
  };

  let view: ReturnType<typeof open> | null = null;
  const openInstance = async () => {
    view?.unmount();
    current = { id: (current?.id ?? 0) + 1, reads: 0, afterPendingSave: pendingSaves > 0 };
    await act(async () => { view = open(backend); });
  };

  const enabledSave = () => {
    const button = screen.queryByRole("button", { name: "設定を保存" });
    return button && !(button as HTMLButtonElement).disabled ? button : null;
  };
  const actions = {
    toggle: async () => { await toggle(backend); },
    click: async () => {
      if (!screen.queryByLabelText(/会議を検出したら自動で録音/) || !enabledSave()) return;
      log.push({ type: "click", instance: current!.id });
      await act(async () => { click(); });
    },
    save: async () => {
      const button = enabledSave();
      if (!button) return;
      failNext = next() < 0.25;
      await act(async () => { fireEvent.click(button); });
    },
    reopen: openInstance,
    deliver: async () => { if (pending.length) await deliverOne(); },
  };
  const bag = (Object.entries({ toggle: 3, click: 3, save: 3, reopen: 1, deliver: 6 }) as [keyof typeof actions, number][])
    .flatMap(([name, weight]) => Array<keyof typeof actions>(weight).fill(name));

  return {
    backend,
    log,
    /** 本体の保存値（保留にしない読み取り） */
    stored: async () => (await read()).autoRecordMeetings,
    get instance() { return current!; },
    async run(steps: number) {
      await openInstance();
      for (let step = 0; step < steps; step++) await actions[bag[Math.floor(next() * bag.length)]]();
      // 保留の応答と通知を、すべて乱数の順番で届ける。届けた結果の読み直しも、同じように届ける。
      for (let guard = 0; pending.length && guard < 200; guard++) await deliverOne();
      expect(pending).toHaveLength(0);
    },
  };
}

/** 届いた順番から、最後の画面が出すはずの値と、利用者の未保存の変更の有無を求める。 */
function expectedView(log: Delivery[], instance: Instance) {
  let held: RevisedSettings | null = null;
  let shown: boolean | null = null;
  let edited = false;
  let rereadStarted = false;
  const adopt = (value: RevisedSettings) => {
    if (held && value.autoRecordRevision <= held.autoRecordRevision) return;
    held = value;
    shown = value.autoRecordMeetings;
    edited = false;
  };
  for (const entry of log.filter((item) => item.instance === instance.id)) {
    if (entry.type === "click") {
      shown = !shown;
      edited = true;
    } else if (entry.type === "reread-call") {
      rereadStarted = true;
    } else if (entry.type === "read") {
      // 開き直した画面の最初の読み取りは、読み直しを始めた後に届いたら捨てる。
      if (entry.initial && instance.afterPendingSave && rereadStarted) continue;
      adopt(entry.value);
    } else {
      adopt(entry.value);
    }
  }
  return { shown, edited };
}

const ROUNDS = 240;

describe("設定画面の自動録音: 通知と応答の届く順番を入れ替える", () => {
  it("[TRY-004] 固定した乱数の種で順番を入れ替えても、未保存の変更が無ければ本体の値と、あればその変更と同じになる", async () => {
    const next = random(20261222);
    let withEdit = 0;
    for (let round = 0; round < ROUNDS; round++) {
      cleanup();
      vi.restoreAllMocks();
      const world = scrambledWorld(next() < 0.5, next);
      await world.run(6 + Math.floor(next() * 8));

      const expected = expectedView(world.log, world.instance);
      const actual = auto().checked;
      const label = `${round} 回目: ${JSON.stringify(world.log.map((item) => item.type))}`;
      expect(actual, label).toBe(expected.shown);
      if (expected.edited) withEdit += 1;
      else expect(actual, label).toBe(await world.stored());
    }
    // 未保存の変更が残る場合と、残らない場合の両方を、数を数えて確かめる。
    expect(withEdit).toBeGreaterThan(10);
    expect(withEdit).toBeLessThan(ROUNDS - 10);
  }, 30_000);
});
