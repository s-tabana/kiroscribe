import { useEffect, useRef, useState, type MouseEvent as ReactMouseEvent, type RefObject } from "react";

/**
 * モーダルダイアログのキー、外側のクリック、フォーカスの共通の処理。
 * 効くのは、重なりの一番上のダイアログだけにする。
 */
export function useModalDialog(onClose: () => void, initialFocus?: RefObject<HTMLElement | null>) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  // 開いたボタン。表示に反映される前に覚える（反映の後は、ボタンが使えなくなりフォーカスを失うことがある）
  const [opener] = useState(() => document.activeElement as HTMLElement | null);

  useEffect(() => {
    const element = dialogRef.current;
    if (!element) return;
    const entry: OpenDialog = { element, close: () => onCloseRef.current() };
    add(entry);
    // 通知などで上のダイアログより下に開いたときは、フォーカスを移さない
    if (topDialog() === entry) (initialFocus?.current ?? element).focus();
    return () => {
      remove(entry);
      restoreFocus(element, opener);
    };
  }, [initialFocus, opener]);

  const onBackdropMouseDown = (e: ReactMouseEvent) => {
    if (e.target !== e.currentTarget) return;
    // 押下でフォーカスが移ると、閉じた後に開いたボタンへ戻せない
    e.preventDefault();
    // ダブルクリックで開いたときの 2 回目の押下では閉じない
    if (e.detail >= 2) return;
    ignoreRestOfMultiClick();
    onCloseRef.current();
  };

  return { dialogRef, onBackdropMouseDown };
}

interface OpenDialog {
  element: HTMLElement;
  close(): void;
}

/** 開いているダイアログ */
const openDialogs = new Set<OpenDialog>();

function add(entry: OpenDialog) {
  if (openDialogs.size === 0) window.addEventListener("keydown", onKeyDown);
  openDialogs.add(entry);
}

function remove(entry: OpenDialog) {
  openDialogs.delete(entry);
  if (openDialogs.size === 0) window.removeEventListener("keydown", onKeyDown);
}

/** モーダルダイアログを開いているか。下の画面のキー操作を止める判定に使う */
export function isModalDialogOpen() {
  return document.querySelector('[aria-modal="true"]') !== null;
}

/** 画面で一番上に出ているダイアログ。重なりの順は、文書内の並び順と同じ */
function topDialog(): OpenDialog | undefined {
  let top: OpenDialog | undefined;
  for (const entry of openDialogs) {
    // 画面から消えて、後始末を待っているものは数えない
    if (!entry.element.isConnected) continue;
    if (!top || top.element.compareDocumentPosition(entry.element) & Node.DOCUMENT_POSITION_FOLLOWING) top = entry;
  }
  return top;
}

// window で受け取る。ダイアログの中の欄が Esc を自分で使うとき（伝播を止める）は、ここに届かない
function onKeyDown(e: KeyboardEvent) {
  const top = topDialog();
  if (!top) return;
  if (e.repeat && isRepeatIgnored(e)) {
    // キーを押し続けたときのくり返しの入力では、ボタンを動かさず、どの画面も閉じない
    e.preventDefault();
  } else if (e.key === "Escape") {
    // 変換中の Esc は、変換の取り消しに使う
    if (!e.isComposing && e.keyCode !== 229) top.close();
  } else if (e.key === "Tab") {
    keepFocusInside(top.element, e);
  }
}

function isRepeatIgnored(e: KeyboardEvent) {
  if (e.key === "Escape") return true;
  // Enter と Space はボタンだけ止める。文字の入力欄や本文のスクロールでは、くり返しを使う
  return (e.key === "Enter" || e.key === " ") && e.target instanceof HTMLButtonElement;
}

const FOCUSABLE = "a[href], button, input, select, textarea, summary, [tabindex]";

/** Tab で移れる要素（使えないもの、隠れているものを除く） */
function focusableIn(dialog: HTMLElement) {
  return [...dialog.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((item) => {
    if (item.matches(':disabled, [tabindex="-1"]') || item.closest("[hidden]")) return false;
    const closed = item.closest("details:not([open])");
    return !closed || (item.tagName === "SUMMARY" && item.parentElement === closed);
  });
}

/** Tab の移動を、ダイアログの中で循環させる。端でないときは、ブラウザの移動に任せる */
function keepFocusInside(dialog: HTMLElement, e: KeyboardEvent) {
  const items = focusableIn(dialog);
  const active = document.activeElement;
  const side = e.shiftKey ? Node.DOCUMENT_POSITION_PRECEDING : Node.DOCUMENT_POSITION_FOLLOWING;
  const hasNext =
    active !== null &&
    dialog.contains(active) &&
    items.some((item) => item !== active && active.compareDocumentPosition(item) & side);
  if (hasNext) return;
  e.preventDefault();
  (items[e.shiftKey ? items.length - 1 : 0] ?? dialog).focus();
}

/**
 * 閉じた後のフォーカスを、開いたボタンに戻す。
 * ボタンが無いか使えないときは下のダイアログに置き、下になければ画面に残す。
 */
function restoreFocus(closed: HTMLElement, opener: HTMLElement | null) {
  const active = document.activeElement;
  // 閉じる操作と同時にほかの欄へ移ったフォーカスは、動かさない
  if (active && active !== document.body && !closed.contains(active)) return;
  const below = topDialog()?.element;
  const usable =
    opener !== null &&
    opener !== document.body &&
    opener.isConnected &&
    !opener.matches(":disabled") &&
    (!below || below.contains(opener));
  if (usable) {
    // 入力欄などに戻すときは、表示位置をカーソルまで動かさない
    opener.focus({ preventScroll: !(opener instanceof HTMLButtonElement) });
    ignoreHeldEnter();
  } else {
    below?.focus();
  }
}

/** 閉じた Enter を押し続けても、戻った先のボタンで開き直さない */
function ignoreHeldEnter() {
  const onKey = (e: KeyboardEvent) => {
    if (e.type === "keydown" && e.repeat) {
      if (e.key === "Enter") e.preventDefault();
      return;
    }
    window.removeEventListener("keydown", onKey, true);
    window.removeEventListener("keyup", onKey, true);
  };
  window.addEventListener("keydown", onKey, true);
  window.addEventListener("keyup", onKey, true);
}

const CLICK_EVENTS = ["mousedown", "mouseup", "click", "dblclick"] as const;

/** 外側の押下で閉じた後、同じダブルクリックの 2 回目以降の押下を、下の画面に届けない */
function ignoreRestOfMultiClick() {
  const onMouse = (e: MouseEvent) => {
    if (e.detail >= 2) {
      e.preventDefault();
      e.stopPropagation();
    } else if (e.type === "mousedown") {
      // 次のクリックが始まった
      CLICK_EVENTS.forEach((type) => window.removeEventListener(type, onMouse, true));
    }
  };
  CLICK_EVENTS.forEach((type) => window.addEventListener(type, onMouse, true));
}
