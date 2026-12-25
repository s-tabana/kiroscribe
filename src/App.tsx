import { useCallback, useEffect, useMemo, useState } from "react";
import { errorMessage, useBackend } from "./lib/backend";
import { useNoteList } from "./hooks/useNoteList";
import type { HelpTab } from "./lib/types";
import { isModalDialogOpen } from "./hooks/useModalDialog";
import { useRecordingController } from "./hooks/useRecordingStatus";
import { useUpdateNotice, useUpdater } from "./hooks/useUpdater";
import { Sidebar } from "./components/Sidebar";
import { NoteView, type RecordingControls } from "./components/NoteView";
import { SettingsDialog } from "./components/SettingsDialog";
import { HelpDialog } from "./components/HelpDialog";
import { CloseIcon, NoteIcon, PlusIcon } from "./components/icons";

interface Notice {
  message: string;
  /** API キー未設定などのときに設定画面へ誘導する */
  openSettings?: boolean;
}

/** 入力が止まってから、本文まで含めた検索を問い合わせるまでの時間 */
const SEARCH_DELAY_MS = 150;

function toNotice(err: unknown): Notice {
  const message = errorMessage(err);
  return { message, openSettings: message.includes("API キー") };
}

export function App() {
  const backend = useBackend();
  const [justCreatedId, setJustCreatedId] = useState<string | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [query, setQuery] = useState("");
  /** メモの本文・議事録・文字起こしまで含めた検索の結果（どの検索の文字に対するものかと、当てはまるノート） */
  const [found, setFound] = useState<{ query: string; ids: Set<string> } | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [helpTab, setHelpTab] = useState<HelpTab | null>(null);
  const updater = useUpdater(backend);
  const [updatedVersion, dismissUpdated] = useUpdateNotice(backend);
  const { status: recordingStatus, run: runRecording } = useRecordingController(backend);
  const [recordingBusy, setRecordingBusy] = useState(false);

  const reportError = useCallback((error: unknown) => setNotice(toNotice(error)), []);
  const { notes, selectedId, loading, create, update, deleteNote, select } = useNoteList(backend, reportError);

  // 検索: タイトルとプレビューは画面でその場で絞り込み（Sidebar）、メモの本文・議事録・文字起こしは本体に問い合わせる。
  // ノートの内容が変わったときも問い合わせ直す
  useEffect(() => {
    const wanted = query.trim();
    if (!wanted) {
      setFound(null);
      return;
    }
    let active = true;
    const timer = setTimeout(() => {
      backend
        .searchNotes(wanted)
        .then((ids) => active && setFound({ query: wanted, ids: new Set(ids) }))
        // 問い合わせできないときは、タイトルとプレビューでの絞り込みだけにする
        .catch(() => undefined);
    }, SEARCH_DELAY_MS);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [backend, query, notes]);

  // 録音中に起きた問題（文字起こしの失敗・デバイスのエラーなど）を知らせる
  useEffect(() => backend.onRecordingError((e) => setNotice(toNotice(e.message))), [backend]);
  useEffect(() => backend.onCompanionNotice(setNotice), [backend]);

  // ポップアップ・相棒ウィンドウから「ノートを開く」「議事録を作成」「設定を開く」「詳細」
  const [enhanceRequestId, setEnhanceRequestId] = useState<string | null>(null);
  const [companionDetailRequest, setCompanionDetailRequest] = useState<{
    noteId: string;
    segmentId: number;
    seq: number;
  } | null>(null);
  const openNote = useCallback((id: string) => {
    select(id, true);
  }, [select]);

  useEffect(() => {
    const offOpen = backend.onOpenNote(({ noteId, enhance }) => {
      setSettingsOpen(false);
      setQuery("");
      openNote(noteId);
      setEnhanceRequestId(enhance ? noteId : null);
    });
    const offCompanionDetail = backend.onOpenCompanionDetail(({ noteId, segmentId }) => {
      setSettingsOpen(false);
      setHelpTab(null);
      setQuery("");
      openNote(noteId);
      setCompanionDetailRequest((prev) => ({ noteId, segmentId, seq: (prev?.seq ?? 0) + 1 }));
    });
    const offSettings = backend.onOpenSettings(() => setSettingsOpen(true));
    return () => {
      offOpen();
      offCompanionDetail();
      offSettings();
    };
  }, [backend, openNote]);

  const createNote = useCallback(async () => {
    try {
      const id = await create();
      if (id) {
        setQuery("");
        setJustCreatedId(id);
      }
      return id;
    } catch (err) {
      setNotice(toNotice(err));
    }
  }, [create]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") {
        e.preventDefault();
        // モーダルダイアログを開いている間は、下の画面にノートを作らず、フォーカスも移さない
        if (!isModalDialogOpen()) void createNote();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [createNote]);

  const confirmDelete = async (id: string) => {
    const ok = await backend.confirm(
      "このノートを削除しますか？\nメモ・文字起こし・議事録もすべて削除され、元に戻せません。",
      "ノートの削除",
    );
    if (!ok) return;
    try {
      await deleteNote(id);
    } catch (err) {
      setNotice(toNotice(err));
    }
  };

  const recording: RecordingControls = useMemo(() => {
    const run = async (action: () => Promise<void>) => {
      setRecordingBusy(true);
      try {
        await action();
      } catch (err) {
        setNotice(toNotice(err));
      } finally {
        setRecordingBusy(false);
      }
    };
    return {
      status: recordingStatus,
      busy: recordingBusy,
      start: (noteId) => void run(() => runRecording(() => backend.startRecording(noteId))),
      // 新しいノートを作って開き、そこで録音を始める（作れなかったら録音しない）
      startInNewNote: () =>
        void run(async () => {
          const id = await createNote();
          if (id) await runRecording(() => backend.startRecording(id));
        }),
      pause: () => void run(() => runRecording(() => backend.pauseRecording())),
      resume: () => void run(() => runRecording(() => backend.resumeRecording())),
      stop: () => void run(() => runRecording(() => backend.stopRecording())),
    };
  }, [backend, recordingStatus, recordingBusy, runRecording, createNote]);

  return (
    <div className="app">
      <Sidebar
        notes={notes}
        loading={loading}
        selectedId={selectedId}
        recordingStatus={recordingStatus}
        query={query}
        foundIds={found && found.query === query.trim() ? found.ids : null}
        isPreview={backend.isPreview}
        updater={updater}
        updatedVersion={updatedVersion}
        onDismissUpdated={dismissUpdated}
        onOpenReleaseNotes={() => {
          setHelpTab("releases");
          dismissUpdated();
        }}
        onQueryChange={setQuery}
        onSelect={select}
        onCreate={() => void createNote()}
        onOpenSettings={() => setSettingsOpen(true)}
        onOpenHelp={() => setHelpTab("guide")}
      />

      <main className="main">
        {notice && (
          <div className="toast" role="alert">
            <span>{notice.message}</span>
            {notice.openSettings && (
              <button
                type="button"
                className="button"
                onClick={() => {
                  setSettingsOpen(true);
                  setNotice(null);
                }}
              >
                設定を開く
              </button>
            )}
            <button
              type="button"
              className="icon-button"
              onClick={() => setNotice(null)}
              aria-label="お知らせを閉じる"
            >
              <CloseIcon size={15} />
            </button>
          </div>
        )}
        {selectedId ? (
          <NoteView
            key={selectedId}
            noteId={selectedId}
            autoFocusTitle={selectedId === justCreatedId}
            recording={recording}
            onChanged={update}
            onDelete={(id) => void confirmDelete(id)}
            onOpenNote={openNote}
            onOpenSettings={() => setSettingsOpen(true)}
            dialogOpen={settingsOpen || helpTab !== null}
            onError={(message) => setNotice(toNotice(message))}
            autoEnhance={enhanceRequestId === selectedId}
            onAutoEnhanceHandled={() => setEnhanceRequestId(null)}
            openCompanionDetail={
              companionDetailRequest?.noteId === selectedId
                ? { segmentId: companionDetailRequest.segmentId, seq: companionDetailRequest.seq }
                : null
            }
            onCompanionDetailHandled={() => setCompanionDetailRequest(null)}
          />
        ) : (
          !loading && (
            <div className="empty-state">
              <NoteIcon size={40} />
              <h1>最初の会議ノートを作りましょう</h1>
              <p>
                会議中は要点だけメモ。録音した文字起こしと合わせて、
                <br />
                あとで AI が議事録に仕上げます。
              </p>
              <button type="button" className="button button-primary" onClick={() => void createNote()}>
                <PlusIcon size={16} />
                新しいノート
              </button>
            </div>
          )
        )}
      </main>

      {settingsOpen && <SettingsDialog updater={updater} onClose={() => setSettingsOpen(false)} />}
      {helpTab && <HelpDialog initialTab={helpTab} onClose={() => setHelpTab(null)} />}
    </div>
  );
}
