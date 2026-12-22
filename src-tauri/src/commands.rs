//! フロントエンドから `invoke` で呼ばれるコマンド。ロジックは kiroscribe-core に置き、ここは薄く保つ。

use kiroscribe_core::export::{note_to_markdown, suggested_file_name, ExportOptions};
use kiroscribe_core::notes::{Note, NotePatch, NoteSummary};
use kiroscribe_core::secrets::{self, ApiKeyStatus, Provider, MSG_SAVE_CUSTOM_URL_FIRST};
use kiroscribe_core::settings::{custom_base_url_origin, RevisedSettings, Settings};
use tauri::{Manager, State};

use crate::error::{CmdResult, CommandError};
use crate::recording::RecorderState;
use crate::runtime::AppHandle;
use crate::state::AppState;

// ---- ノート ----

#[tauri::command]
pub fn list_notes(state: State<'_, AppState>) -> CmdResult<Vec<NoteSummary>> {
    Ok(state.db().list_notes()?)
}

/// 検索の文字を、タイトル・自分のメモ・議事録・文字起こしのどれかに含むノートの ID を、一覧と同じ並びで返す。
/// 画面は、その場で分かるタイトルとプレビューでの絞り込みに、この結果を足して表示する。
#[tauri::command]
pub fn search_notes(state: State<'_, AppState>, query: String) -> CmdResult<Vec<String>> {
    Ok(state.db().search_notes(&query)?)
}

#[tauri::command]
pub fn create_note(state: State<'_, AppState>) -> CmdResult<Note> {
    Ok(state.db().create_note()?)
}

#[tauri::command]
pub fn get_note(state: State<'_, AppState>, id: String) -> CmdResult<Note> {
    Ok(state.db().get_note(&id)?)
}

#[tauri::command]
pub fn update_note(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    patch: NotePatch,
) -> CmdResult<Note> {
    let note = state.db().update_note(&id, &patch)?;
    crate::companion::note_saved(&app, &id);
    Ok(note)
}

#[tauri::command]
pub async fn delete_note(
    app: AppHandle,
    state: State<'_, AppState>,
    recorder: State<'_, RecorderState>,
    id: String,
) -> CmdResult<()> {
    if recorder.busy_note_id().await.as_deref() == Some(id.as_str()) {
        return Err(CommandError(
            "録音中のノートは削除できません。先に録音を停止してください".into(),
        ));
    }
    state.db().delete_note(&id)?;
    crate::companion::note_deleted(&app, &id);
    Ok(())
}

// ---- 設定 ----

#[tauri::command]
pub fn get_settings(app: AppHandle, state: State<'_, AppState>) -> CmdResult<RevisedSettings> {
    Ok(crate::debug::load_revised_settings(&app, &state.db())?)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSettingsResult {
    #[serde(flatten)]
    pub(crate) settings: RevisedSettings,
    #[serde(skip_serializing_if = "Option::is_none")]
    deleted_custom_key: Option<bool>,
}

pub(crate) mod dialog {
    use super::*;

    #[tauri::command]
    pub async fn save_settings(
        app: AppHandle,
        state: State<'_, AppState>,
        settings: Settings,
        auto_record_changed: Option<bool>,
    ) -> CmdResult<SaveSettingsResult> {
        if auto_record_changed.unwrap_or(true) {
            super::save_settings(app, state, settings).await
        } else {
            save_settings_inner(app, state, settings, None).await
        }
    }
}

pub async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> CmdResult<SaveSettingsResult> {
    let revision = state.tray_revision();
    save_settings_inner(app, state, settings, Some(revision)).await
}

async fn save_settings_inner(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
    tray_revision: Option<u64>,
) -> CmdResult<SaveSettingsResult> {
    let save = state.settings_save.lock().await;
    let recorder = app.state::<RecorderState>();
    let (before, revised, companion_sync) = recorder
        .with_companion(|active| {
            crate::companion::live::save_settings(&app, &state, active, settings, tray_revision)
        })
        .await?;
    if let Some((snapshot, cause)) = companion_sync {
        crate::companion::window::sync_snapshot(&app, snapshot, cause);
    }
    let was_auto_recording = before
        .as_ref()
        .is_some_and(|before| before.auto_record_meetings);
    let saved = &revised.settings;
    let after_origin = custom_base_url_origin(&saved.transcription_base_url);
    // 索引の検索が終わるのを待つ間も、録音の操作を実行できるようにする。
    tokio::task::block_in_place(|| {
        crate::companion::settings_changed(&app, before.as_ref(), saved)
    });
    crate::background::apply_settings(&app, saved, &save).await;
    crate::update::apply_settings(&app, saved);
    crate::meeting_watch::settings_changed(&app, was_auto_recording, saved);
    let deleted = secrets::delete_mismatched_custom_api_key(state.secrets.as_ref(), after_origin.as_deref())
        .map_err(|err| {
            // 先頭の「設定は保存しましたが」で、画面は保存済みの失敗と見分ける（`SETTINGS_SAVED_ERROR_PREFIX`）。
            CommandError(format!(
                "設定は保存しましたが、前のホスト用の OpenAI 互換 API のキーを削除できませんでした（{err}）。前のキーは新しいホストには送られません。もう一度「設定を保存」を押してください"
            ))
        })?;
    Ok(SaveSettingsResult {
        settings: revised,
        deleted_custom_key: deleted.then_some(true),
    })
}

fn saved_custom_origin(app: &AppHandle, state: &AppState) -> Option<String> {
    crate::debug::load_settings(app, &state.db())
        .ok()
        .and_then(|s| custom_base_url_origin(&s.transcription_base_url))
}

/// キーが設定済みかどうかだけを返す。値はフロントに返さない。
#[tauri::command(async)]
pub fn get_api_key_status(app: AppHandle, state: State<'_, AppState>) -> CmdResult<ApiKeyStatus> {
    let origin = saved_custom_origin(&app, &state);
    Ok(secrets::api_key_status_for_origin(
        state.secrets.as_ref(),
        origin.as_deref(),
    )?)
}

/// キーを保存する（空文字なら削除）。保存後の状態を返す。
#[tauri::command]
pub async fn set_api_key(
    app: AppHandle,
    state: State<'_, AppState>,
    provider: Provider,
    value: String,
) -> CmdResult<ApiKeyStatus> {
    if provider == Provider::Anthropic {
        let recorder = app.state::<RecorderState>();
        let companion_sync = recorder
            .with_companion(|active| -> CmdResult<_> {
                secrets::set_api_key(state.secrets.as_ref(), provider, &value)?;
                Ok(active.and_then(|companion| {
                    let key = value.trim();
                    companion.apply_key_locked((!key.is_empty()).then(|| key.to_string()))
                }))
            })
            .await?;
        if let Some((snapshot, cause)) = companion_sync {
            crate::companion::window::sync_snapshot(&app, snapshot, cause);
        }
        let origin = saved_custom_origin(&app, &state);
        return Ok(secrets::api_key_status_for_origin(
            state.secrets.as_ref(),
            origin.as_deref(),
        )?);
    }
    if provider == Provider::Custom {
        let _save = state.settings_save.lock().await;
        if value.trim().is_empty() {
            state.secrets.delete(Provider::Custom)?;
            let origin = saved_custom_origin(&app, &state);
            return Ok(secrets::api_key_status_for_origin(
                state.secrets.as_ref(),
                origin.as_deref(),
            )?);
        }
        let settings = crate::debug::load_settings(&app, &state.db())?;
        let origin = custom_base_url_origin(&settings.transcription_base_url)
            .ok_or_else(|| CommandError(MSG_SAVE_CUSTOM_URL_FIRST.into()))?;
        secrets::set_custom_api_key(state.secrets.as_ref(), &origin, &value)?;
        return Ok(secrets::api_key_status_for_origin(
            state.secrets.as_ref(),
            Some(origin.as_str()),
        )?);
    }
    secrets::set_api_key(state.secrets.as_ref(), provider, &value)?;
    let origin = saved_custom_origin(&app, &state);
    Ok(secrets::api_key_status_for_origin(
        state.secrets.as_ref(),
        origin.as_deref(),
    )?)
}

// ---- 書き出し ----

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub markdown: String,
    /// 保存ダイアログの既定のファイル名
    pub file_name: String,
}

fn build_export(
    app: &AppHandle,
    state: &AppState,
    note_id: &str,
    options: ExportOptions,
) -> CmdResult<ExportResult> {
    let db = state.db();
    let note = db.get_note(note_id)?;
    let segments = db.list_segments(note_id)?;
    let settings = crate::debug::load_settings(app, &db)?;
    Ok(ExportResult {
        markdown: note_to_markdown(&note, &segments, options, &settings.my_name),
        file_name: suggested_file_name(&note),
    })
}

#[tauri::command]
pub fn export_markdown(
    app: AppHandle,
    state: State<'_, AppState>,
    note_id: String,
    options: ExportOptions,
) -> CmdResult<ExportResult> {
    build_export(&app, &state, &note_id, options)
}

/// 保存ダイアログで選ばれたパスに書き出す。誤って他の種類のファイルを上書きしないよう拡張子を制限する。
#[tauri::command(async)]
pub fn save_markdown(
    app: AppHandle,
    state: State<'_, AppState>,
    note_id: String,
    options: ExportOptions,
    path: String,
) -> CmdResult<()> {
    let path = std::path::PathBuf::from(path);
    let allowed = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown" | "txt"))
        .unwrap_or(false);
    if !allowed {
        return Err(CommandError(
            "保存できるのは .md / .markdown / .txt ファイルだけです".into(),
        ));
    }
    let export = build_export(&app, &state, &note_id, options)?;
    std::fs::write(&path, export.markdown)
        .map_err(|e| CommandError(format!("ファイルを保存できませんでした: {e}")))?;
    Ok(())
}
