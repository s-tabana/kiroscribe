// 設定の「会議の自動検出」に出す、信号の源の文。
// 本体が返す状態（MeetingSignalStatus）を、仕様の文言にする。

import type { BrowserExtensionStatus, MeetingSignalApp, MeetingSignalStatus, SlackSignalMode } from "./types";

/** 設定に出すブラウザ。本体の NOTICE_BROWSERS と同じ順。 */
export const SIGNAL_BROWSERS: { id: string; label: string }[] = [
  { id: "chrome", label: "Chrome" },
  { id: "edge", label: "Edge" },
  { id: "brave", label: "Brave" },
  { id: "vivaldi", label: "Vivaldi" },
  { id: "opera", label: "Opera" },
  { id: "arc", label: "Arc" },
  { id: "firefox", label: "Firefox" },
  { id: "zen", label: "Zen" },
];

const MIC_LABEL: Record<MeetingSignalApp, string> = {
  slackHuddle: "Slack",
  zoom: "Zoom",
  teams: "Teams",
  discord: "Discord",
};

/** まだ調べていないときの状態。ブラウザはすべて未接続。 */
export function emptyMeetingSignals(): MeetingSignalStatus {
  return {
    revision: 0,
    browsers: SIGNAL_BROWSERS.map((browser) => ({ ...browser, state: "missing", version: null })),
    slack: "log",
    zoomWindow: false,
    microphone: [],
  };
}

/** ブラウザの拡張機能の行の文。 */
export function browserExtensionStatusText(row: BrowserExtensionStatus): string {
  if (row.state === "outdated") return "拡張機能を入れ直してください";
  if (row.state === "missing") return "未接続";
  const version = displayVersion(row.version);
  return version ? `接続済み（${version}）` : "接続済み";
}

/** Slack の検出の文。 */
export function slackStatusText(mode: SlackSignalMode): string {
  switch (mode) {
    case "log":
      return "ログで検出中";
    case "logMissing":
      return "ログが見つからないため、マイクの使用で検出中";
    case "startUnavailable":
      return "Slack の起動時刻を確認できないため、マイクの使用で検出中";
    case "logShapeChanged":
      return "ログの形が変わったため、マイクの使用で検出中";
  }
}

/** Zoom の会議の窓の文。 */
export function zoomWindowStatusText(present: boolean): string {
  return present ? "会議の窓がある" : "会議の窓は無い";
}

/** マイクを使っているデスクトップの会議アプリの文。 */
export function microphoneStatusText(apps: MeetingSignalApp[]): string {
  if (apps.length === 0) return "会議アプリはマイクを使っていません";
  const names = apps.map((app) => MIC_LABEL[app]).join("、");
  return `${names} がマイクを使っています`;
}

function displayVersion(version: string | null): string {
  const text = (version ?? "").trim();
  return [...text].slice(0, 32).join("");
}
