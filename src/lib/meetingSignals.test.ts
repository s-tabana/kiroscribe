import { describe, expect, it } from "vitest";
import {
  browserExtensionStatusText,
  emptyMeetingSignals,
  microphoneStatusText,
  slackStatusText,
  zoomWindowStatusText,
} from "./meetingSignals";
import type { BrowserExtensionStatus } from "./types";

const row = (state: BrowserExtensionStatus["state"], version: string | null): BrowserExtensionStatus => ({
  id: "zen",
  label: "Zen",
  state,
  version,
});

describe("meetingSignals", () => {
  it("[MTG-207] Slack の起動時刻を確認できないときは理由を表示する", () => {
    expect(slackStatusText("startUnavailable")).toBe("Slack の起動時刻を確認できないため、マイクの使用で検出中");
  });

  it("[MTG-205][MTG-207][MTG-208][MTG-209] 拡張機能・Slack・Zoom・マイクの状態を、決めた文にする", () => {
    expect(browserExtensionStatusText(row("connected", "0.4.3"))).toBe("接続済み（0.4.3）");
    expect(browserExtensionStatusText(row("missing", null))).toBe("未接続");
    expect(browserExtensionStatusText(row("outdated", null))).toBe("拡張機能を入れ直してください");
    expect(slackStatusText("log")).toBe("ログで検出中");
    expect(slackStatusText("logMissing")).toBe("ログが見つからないため、マイクの使用で検出中");
    expect(slackStatusText("logShapeChanged")).toBe("ログの形が変わったため、マイクの使用で検出中");
    expect(zoomWindowStatusText(true)).toBe("会議の窓がある");
    expect(zoomWindowStatusText(false)).toBe("会議の窓は無い");
    expect(microphoneStatusText([])).toBe("会議アプリはマイクを使っていません");
    expect(microphoneStatusText(["teams", "discord"])).toBe("Teams、Discord がマイクを使っています");

    const empty = emptyMeetingSignals();
    expect(empty.browsers.map((browser) => browser.label)).toEqual([
      "Chrome",
      "Edge",
      "Brave",
      "Vivaldi",
      "Opera",
      "Arc",
      "Firefox",
      "Zen",
    ]);
    expect(empty.browsers.every((browser) => browser.state === "missing")).toBe(true);
  });
});
