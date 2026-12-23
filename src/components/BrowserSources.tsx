import { useEffect, useState } from "react";
import { errorMessage, useBackend } from "../lib/backend";
import type {
  BrowserFailure,
  BrowserKind,
  BrowserListing,
  BrowserProfileRef,
  BrowserReadReason,
  Settings,
} from "../lib/types";

const BROWSER_NAMES: Record<BrowserKind, string> = { chrome: "Chrome", edge: "Edge" };
const REASONS: Record<BrowserReadReason, string> = {
  missing: "見つかりません",
  unopenable: "開けません",
  writing: "書き込み中",
  copyFailed: "写しを作れない",
  unsupported: "対応していない形式",
};
const KINDS: Record<BrowserFailure["kind"], string> = { history: "履歴", bookmark: "ブックマーク" };

interface BrowserSourcesProps {
  settings: Settings;
  /** 読めなかった履歴とブックマーク（保存した選択を読んだ結果） */
  failures: BrowserFailure[];
  onEnabledChange(value: boolean): void;
  onProfilesChange(value: BrowserProfileRef[]): void;
  onError(message: string): void;
}

const same = (a: BrowserProfileRef, b: BrowserProfileRef) => a.browser === b.browser && a.dir === b.dir;

/**
 * 「会議の相棒」の欄の、ブラウザの履歴とブックマーク。オンとオフとプロファイルの選択は「設定を保存」で保存する。
 * プロファイルの一覧は、オンのあいだだけ読んで表示する。
 */
export function BrowserSources({ settings, failures, onEnabledChange, onProfilesChange, onError }: BrowserSourcesProps) {
  const backend = useBackend();
  const enabled = settings.companionBrowser;
  const [listings, setListings] = useState<BrowserListing[] | null>(null);

  useEffect(() => {
    if (!enabled) return;
    let active = true;
    backend
      .getBrowserProfiles()
      .then((next) => active && setListings(next))
      .catch((err) => onError(errorMessage(err)));
    return () => {
      active = false;
      setListings(null);
    };
    // onError は表示の場所を変えるだけなので、読み直さない
  }, [backend, enabled]);

  const selected = settings.browserProfiles;
  const toggle = (profile: BrowserProfileRef, checked: boolean) =>
    onProfilesChange(
      checked
        ? [...selected, { browser: profile.browser, dir: profile.dir }]
        : selected.filter((other) => !same(other, profile)),
    );

  const row = (profile: BrowserProfileRef, name: string) => {
    const checked = selected.some((other) => same(other, profile));
    const reasons = checked ? failures.filter((failure) => same(failure, profile)) : [];
    return (
      <label key={`${profile.browser}/${profile.dir}`} className="check">
        <input type="checkbox" checked={checked} onChange={(e) => toggle(profile, e.target.checked)} />
        <span>
          {`${BROWSER_NAMES[profile.browser]}: ${name}`}
          {reasons.map((failure) => (
            <small key={failure.kind}>{`${KINDS[failure.kind]}: ${REASONS[failure.reason]}`}</small>
          ))}
        </span>
      </label>
    );
  };

  // 一覧にないプロファイルを選んでいるときも、選択を外せるように表示する
  const unlisted = selected.filter(
    (profile) => !listings?.some((listing) => listing.profiles.some((other) => same(other, profile))),
  );

  return (
    <>
      <label className="check">
        <input type="checkbox" checked={enabled} onChange={(e) => onEnabledChange(e.target.checked)} />
        <span>
          ブラウザの履歴とブックマーク（Chrome・Edge）
          <small>
            {"以前に見たページとブックマークから、題名・URL・ブックマークのフォルダの名前で探します（ページの本文は読みません）。" +
              "ページの題名と、クエリとフラグメントを除いた URL は、相棒が資料を選ぶときに Anthropic へ送られます。" +
              "ブックマークのフォルダの名前は送られません。" +
              "ほかの端末から同期された履歴と、アカウントに保存したブックマークも含まれることがあります。"}
          </small>
        </span>
      </label>
      {enabled && listings && (
        <div className="companion-folders" role="group" aria-labelledby="browser-profiles-title">
          <h4 id="browser-profiles-title">探すプロファイル</h4>
          {listings.map((listing) => (
            <div key={listing.browser}>
              {listing.failure && (
                <p className="hint">{`${BROWSER_NAMES[listing.browser]}: ${REASONS[listing.failure]}`}</p>
              )}
              {listing.profiles.map((profile) => row(profile, profile.name))}
            </div>
          ))}
          {unlisted.map((profile) => row(profile, profile.dir))}
          {selected.length === 0 && <p className="hint">探すプロファイルを選んでください。</p>}
        </div>
      )}
    </>
  );
}
