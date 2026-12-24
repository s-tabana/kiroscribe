import { useEffect, useId, useRef, useState } from "react";

interface LogSubmitDialogProps {
  onSend(): void;
  onCancel(): void;
}

interface Section {
  heading: string;
  lead?: string;
  items: string[];
}

/** 開いたときに見せるまとめ */
const SUMMARY: Section[] = [
  {
    heading: "送るもの",
    items: [
      "アプリの動きの記録",
      "会議の検出の記録（使ったアプリの名前と、会議のサイトのホスト名を含むことがあります）",
      "アプリと Windows のバージョン、CPU の種類などの環境の情報",
      "設定のオン・オフと、選んだサービスの区分",
    ],
  },
  {
    heading: "送らないもの",
    items: ["録音・ノート・文字起こし・議事録・AI チャットの内容と、API キー"],
  },
];

const RETENTION =
  "送ったログは開発者だけが見られる場所に置き、30 日で消します。受付先が記録する送信元の IP アドレスも、同じ扱いです。";

/**
 * ログの ZIP に入るものと入らないもの。保存の説明と提出の確認で同じ内容を出す。
 * ZIP に入るものを変えたら、ここと ZIP の README.txt（`debug_bundle.rs`）を合わせる
 */
const BUNDLE_SECTIONS: Section[] = [
  {
    heading: "ZIP に入るもの",
    items: [
      "アプリの動きの記録（会議の検出の判断、文字起こしと AI の処理（議事録の作成、AI チャット）の成否・時間・エラー分類コード、ノートごとの乱数の ID）",
      "起動と終了、更新の確認とインストール、録音と文字起こしの件数・時間・データの量、モデルの一覧の取得の成否と件数、画面のエラーと失敗した操作の分類、拡張機能との接続の準備の失敗、ログの提出の結果と提出の番号",
      "会議の相棒の判定・選択の成否と停止の理由、相棒のウィンドウの状態、相棒が読んだブラウザの履歴とブックマークの件数",
      "ログには、終了理由、Windows のセッション終了通知、前回の終了記録の欠落も含まれます。",
      "パニック時は、スレッド区分と進行中の処理区分を記録します。",
      "ソース位置（ファイル・行・列）は、アプリ内の位置を確認できた場合に記録します。",
      "「詳しい記録を残す」をオンにした間は、文字起こしの 1 件ごとの話者・時刻・文字数・捨てた理由も記録します。",
      "会議の検出の記録（マイク使用の開始・終了の時刻、録音セッションの状態、拡張機能の通知、Slack のログの状態、Zoom の会議の窓があるか。未知のブラウザ名は other、Zoom サブドメインは *.zoom.us）",
      "会議の検出の判断と記録には、会議のサイトのホスト名、ブラウザのプロセス ID と起動時刻、マイクの許可の状態も含まれます。",
    ],
  },
  {
    heading: "環境の情報と設定",
    items: [
      "アプリと OS のバージョン",
      "Windows のビルド番号",
      "CPU の種類",
      "ZIP を作った時刻",
      "「詳しい記録を残す」の期限",
      "設定の API キー・呼び名・マイクは、設定済みかどうかだけ",
      "会議の相棒・相手の声の取り込み・会議の自動検出・Windows の起動時の起動・自動更新のオン・オフ",
      "接続先・言語・モデルは既知の区分。「その他」の URL とホスト名は含めない",
    ],
  },
  {
    heading: "記録するアプリ名の範囲",
    lead: "ログと会議の検出の記録に残すアプリ名は、次の範囲です。",
    items: [
      "既知の会議アプリ・ブラウザ・診断用の既知プロセス（update.exe・msedgewebview2.exe など）・Kiroscribe 自身の名前（置き場所を問わない。既知ストアアプリは正規化名）",
      "Windows の既定の Program Files・Program Files (x86)（通常は C: ドライブ）と、その中の WindowsApps 配下のアプリのうち ASCII の英数字と . _ - だけで構成され、.exe で終わる実行ファイル名",
      "ストアアプリのパッケージ名（ASCII の英数字と . _ - だけの名前。既知の発行元 ID 以外は publisher に置換）",
      "それ以外は other",
    ],
  },
  {
    heading: "ZIP に入らないもの",
    items: [
      "録音・ノート・文字起こし・議事録・AI チャットの内容",
      "API キー",
      "窓やタブの題",
      "URL のパスとクエリ",
      "ローカルのパス",
      "利用者名",
      "外部由来の自由記述エラー本文",
      "パニックのメッセージ",
      "文字起こしの「その他（OpenAI 互換）」で入力した URL・ホスト名・自由入力のモデル名",
      "旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。",
    ],
  },
];

/** 提出するときだけの内容 */
const SUBMIT_SECTIONS: Section[] = [
  {
    heading: "送るときに添えるもの",
    items: ["提出には、このアプリの導入ごとに作る乱数の ID を添えます。利用者名や端末名は ID に含めません。"],
  },
  {
    heading: "保管と削除",
    items: [
      "送ったログは開発者だけが見られる場所に置き、30 日で消します。",
      "送ると、受付先が送信元の IP アドレスを、開発者だけが見られる場所に記録し、ログと同じく 30 日で消します。",
    ],
  },
];

/** ログを提出する前の確認。まとめと、開いて読む詳しい内容を出す。開いたときは「やめる」を選ぶ */
export function LogSubmitDialog({ onSend, onCancel }: LogSubmitDialogProps) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const id = useId();

  useEffect(() => {
    cancelRef.current?.focus();
  }, []);

  useEffect(() => {
    // 下の設定画面より先にキーを受け取り、Esc で設定画面まで閉じないようにする
    const onKey = (e: KeyboardEvent) => {
      if (e.repeat && (e.key === "Escape" || e.key === "Enter" || e.key === " ")) {
        // キーを押し続けたときのくり返しの入力では、ボタンを動かさず、どの画面も閉じない
        e.preventDefault();
        e.stopPropagation();
      } else if (e.key === "Escape") {
        e.stopPropagation();
        if (!e.isComposing && e.keyCode !== 229) onCancel();
      } else if (e.key === "Tab" && dialogRef.current) {
        keepFocusInside(dialogRef.current, e);
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onCancel]);

  return (
    <div
      className="modal-backdrop modal-backdrop-top"
      onMouseDown={(e) => {
        if (e.target !== e.currentTarget) return;
        // 押下でフォーカスが移ると、閉じた後に提出のボタンへ戻せない
        e.preventDefault();
        // ダブルクリックで開いたときの 2 回目の押下では閉じない
        if (e.detail < 2) onCancel();
      }}
    >
      <div
        className="modal log-submit-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby={`${id}-title`}
        aria-describedby={`${id}-summary`}
        ref={dialogRef}
        tabIndex={-1}
      >
        <header className="modal-header">
          <h2 id={`${id}-title`}>デバッグ用のログを開発者に送ります</h2>
        </header>
        <div className="modal-body" role="region" aria-label="送る内容の説明" tabIndex={0}>
          <div id={`${id}-summary`}>
            <Sections sections={SUMMARY} heading="h3" idPrefix={`${id}-s`} />
            <p>{RETENTION}</p>
          </div>
          <LogDetails heading="h3" extra={SUBMIT_SECTIONS} />
        </div>
        <footer className="modal-footer">
          <button type="button" className="button" ref={cancelRef} onClick={onCancel}>
            やめる
          </button>
          <button type="button" className="button button-primary" onClick={onSend}>
            送る
          </button>
        </footer>
      </div>
    </div>
  );
}

interface LogDetailsProps {
  /** 見出しの階層 */
  heading: "h3" | "h4";
  /** ZIP の内容の後に足す内容 */
  extra?: Section[];
}

/** 「詳しい内容」のボタンと、押すと開く説明。始めは閉じる */
export function LogDetails({ heading, extra = [] }: LogDetailsProps) {
  const [open, setOpen] = useState(false);
  const id = useId();
  return (
    <>
      <button
        type="button"
        className="link-button log-toggle"
        id={`${id}-toggle`}
        aria-expanded={open}
        aria-controls={`${id}-details`}
        onClick={() => setOpen((value) => !value)}
      >
        詳しい内容
      </button>
      <div
        className="log-details"
        id={`${id}-details`}
        role="group"
        aria-labelledby={`${id}-toggle`}
        hidden={!open}
      >
        {open && <Sections sections={[...BUNDLE_SECTIONS, ...extra]} heading={heading} idPrefix={`${id}-d`} />}
      </div>
    </>
  );
}

interface SectionsProps {
  sections: Section[];
  heading: "h3" | "h4";
  idPrefix: string;
}

function Sections({ sections, heading: Heading, idPrefix }: SectionsProps) {
  return sections.map((section, index) => (
    <section key={section.heading}>
      <Heading id={`${idPrefix}${index}`}>{section.heading}</Heading>
      {section.lead && <p>{section.lead}</p>}
      <ul aria-labelledby={`${idPrefix}${index}`}>
        {section.items.map((item) => (
          <li key={item}>{item}</li>
        ))}
      </ul>
    </section>
  ));
}

/** Tab の移動を、ダイアログの中で循環させる */
function keepFocusInside(dialog: HTMLElement, e: KeyboardEvent) {
  const items = [...dialog.querySelectorAll<HTMLElement>('button:not([disabled]), [tabindex="0"]')];
  const at = items.indexOf(document.activeElement as HTMLElement);
  const step = e.shiftKey ? -1 : 1;
  const next = at < 0 ? (e.shiftKey ? items.length - 1 : 0) : (at + step + items.length) % items.length;
  e.preventDefault();
  items[next]?.focus();
}
