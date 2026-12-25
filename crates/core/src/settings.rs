//! アプリ設定（API キー以外）。SQLite の settings テーブルに JSON で保存する。

use std::sync::atomic::Ordering;

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::error::{CoreError, Result, ServiceName};
use crate::search::browser::ProfileRef;
use crate::secrets::Provider;

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-transcribe";
/// OpenRouter 選択時の文字起こしモデルの初期値。
pub const DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL: &str = "openai/gpt-transcribe";
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-opus-5-6";
pub const DEFAULT_LANGUAGE: &str = "ja";
/// 会議の相棒の判定と選択に使う Claude のモデルの初期値。
pub const DEFAULT_COMPANION_MODEL: &str = "claude-haiku-5-5";
/// 「その他（OpenAI 互換）」の接続先 URL の最大文字数。
pub const CUSTOM_URL_MAX_LEN: usize = 2048;

pub const MSG_INVALID_CUSTOM_URL: &str =
    "接続先 URL は https:// で始まる有効な URL を入力してください（ユーザー名・パスワード・クエリ・フラグメントは含められません）";
pub const MSG_MISSING_CUSTOM_MODEL: &str = "文字起こしのモデル名を入力してください";

/// OpenAI の公式の廃止一覧に、終了の予定日が載っている文字起こしのモデル。
/// <https://developers.openai.com/api/docs/deprecations>（確かめた日: 2026-12-24）
/// 前の版で保存した名前だけがここに当たる（これらは一覧の選択に出さない）。
const RETIRING_OPENAI_TRANSCRIPTION_MODELS: [&str; 6] = [
    "whisper-1",
    "gpt-4o-transcribe",
    "gpt-4o-mini-transcribe",
    "gpt-4o-mini-transcribe-2025-12-15",
    "gpt-4o-mini-transcribe-2025-03-20",
    "gpt-4o-transcribe-diarize",
];

const SETTINGS_KEY: &str = "app";

/// 文字起こしの接続先。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptionProvider {
    /// OpenAI（`https://api.openai.com/v1`）
    #[default]
    OpenAi,
    /// OpenRouter（`https://openrouter.ai/api/v1`）
    OpenRouter,
    /// その他（OpenAI 互換 API）
    Custom,
}

impl TranscriptionProvider {
    pub const ALL: [TranscriptionProvider; 3] = [
        TranscriptionProvider::OpenAi,
        TranscriptionProvider::OpenRouter,
        TranscriptionProvider::Custom,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Custom => "custom",
        }
    }

    /// 画面のエラー文や API キー表示で使う接続先名。
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::OpenRouter => "OpenRouter",
            Self::Custom => "OpenAI 互換 API",
        }
    }

    /// 対応する API キーの保存先区分。
    pub fn secret_provider(self) -> Provider {
        match self {
            Self::OpenAi => Provider::OpenAi,
            Self::OpenRouter => Provider::OpenRouter,
            Self::Custom => Provider::Custom,
        }
    }

    /// デバッグ用のログに残す固定のサービス区分。
    pub fn service_name(self) -> ServiceName {
        match self {
            Self::OpenAi => ServiceName::Openai,
            Self::OpenRouter => ServiceName::Openrouter,
            Self::Custom => ServiceName::Custom,
        }
    }
}

/// 「その他（OpenAI 互換）」の接続先 URL を検証し、末尾の `/` と `/audio/transcriptions` を除いて返す。
///
/// `https://` のみ受け付け、ユーザー名・パスワード・クエリ・フラグメント・空白・制御文字・
/// 2048 文字超はエラーにする。
pub fn normalize_custom_base_url(raw: &str) -> Result<String> {
    let invalid = || CoreError::Other(MSG_INVALID_CUSTOM_URL.into());
    if raw
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return Err(invalid());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > CUSTOM_URL_MAX_LEN
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains(['?', '#'])
    {
        return Err(invalid());
    }
    if !trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return Err(invalid());
    }
    let authority = trimmed[8..].split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| invalid())?;
    let valid = url.scheme() == "https"
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !valid {
        return Err(invalid());
    }
    let mut normalized = url.as_str().trim_end_matches('/').to_string();
    if let Some(stripped) = normalized.strip_suffix("/audio/transcriptions") {
        normalized = stripped.trim_end_matches('/').to_string();
    }
    Ok(normalized)
}

/// 有効な「その他（OpenAI 互換）」接続先 URL から、オリジン（`https://<ホスト>[:<ポート>]`）を返す。
pub fn custom_base_url_origin(raw: &str) -> Option<String> {
    let normalized = normalize_custom_base_url(raw).ok()?;
    let url = reqwest::Url::parse(&normalized).ok()?;
    Some(url.origin().ascii_serialization())
}

/// ユーザ設定。項目を増やしても古い保存データを読めるよう、欠けた項目は既定値で補う。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// 文字起こしの言語（ISO-639-1）。
    pub language: String,
    /// 文字起こしの接続先（OpenAI・OpenRouter・その他）。
    pub transcription_provider: TranscriptionProvider,
    /// 「その他（OpenAI 互換）」の接続先ベース URL（`https://...`）。
    pub transcription_base_url: String,
    /// 文字起こしのモデル。OpenAI の初期値は [`DEFAULT_TRANSCRIPTION_MODEL`]、
    /// OpenRouter の初期値は [`DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL`]。
    pub transcription_model: String,
    /// 議事録生成・チャットに使う Claude のモデル。
    pub claude_model: String,
    /// 録音に使うマイクのデバイス ID。`None` なら OS の既定デバイス。
    pub input_device_id: Option<String>,
    /// システム音声（相手の声）も取り込むか。
    pub capture_system_audio: bool,
    /// 議事録の中で自分を指す名前（空なら「自分」）。
    pub my_name: String,
    /// 会議（Google Meet・Slack ハドルなど）を検出したら自動で録音する。
    pub auto_record_meetings: bool,
    /// Windows の起動時に起動し、タスクトレイに常駐する。
    pub launch_at_login: bool,
    /// 見つけた新しいバージョンを自動でインストールする（既定はオフで、知らせるだけ）。
    pub auto_update: bool,
    /// 会議の相棒（録音中に、聞かれたことに答える資料を探す）。
    pub companion: bool,
    /// 会議の相棒の判定と選択に使う Claude のモデル。
    pub companion_model: String,
    /// 会議の相棒が、Kiroscribe の過去のノートからも探す。
    pub companion_notes: bool,
    /// 会議の相棒が、Chrome と Edge の履歴とブックマークからも探す。
    pub companion_browser: bool,
    /// 履歴とブックマークを探すプロファイル。
    pub browser_profiles: Vec<ProfileRef>,
}

/// 設定と、自動録音の保存値の通し番号の組。
/// 設定の読み取りの応答・設定の保存の応答・`settings-changed` の通知は、すべてこの形で画面に渡す。
/// 画面は、持っている番号より新しい値だけを使う。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisedSettings {
    #[serde(flatten)]
    pub settings: Settings,
    /// 自動録音の保存値が変わるたびと、トレイで保存するたびに 1 つ進む番号。
    /// 起動の間だけ有効で、起動のたびに 0 から始まる。
    pub auto_record_revision: u64,
}

impl std::ops::Deref for RevisedSettings {
    type Target = Settings;

    fn deref(&self) -> &Settings {
        &self.settings
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: DEFAULT_LANGUAGE.to_string(),
            transcription_provider: TranscriptionProvider::OpenAi,
            transcription_base_url: String::new(),
            transcription_model: DEFAULT_TRANSCRIPTION_MODEL.to_string(),
            claude_model: DEFAULT_CLAUDE_MODEL.to_string(),
            input_device_id: None,
            capture_system_audio: true,
            my_name: String::new(),
            auto_record_meetings: true,
            launch_at_login: true,
            auto_update: false,
            companion: true,
            companion_model: DEFAULT_COMPANION_MODEL.to_string(),
            companion_notes: true,
            companion_browser: false,
            browser_profiles: Vec::new(),
        }
    }
}

impl Settings {
    /// 前後の空白を除き、空の必須項目を既定値に戻す。
    pub fn normalized(mut self) -> Self {
        let defaults = Settings::default();
        let fix = |value: &mut String, default: String| {
            let trimmed = value.trim().to_string();
            *value = if trimmed.is_empty() { default } else { trimmed };
        };
        fix(&mut self.language, defaults.language);
        match self.transcription_provider {
            TranscriptionProvider::OpenAi => {
                fix(
                    &mut self.transcription_model,
                    DEFAULT_TRANSCRIPTION_MODEL.to_string(),
                );
                if RETIRING_OPENAI_TRANSCRIPTION_MODELS.contains(&self.transcription_model.as_str())
                {
                    self.transcription_model = DEFAULT_TRANSCRIPTION_MODEL.to_string();
                }
            }
            TranscriptionProvider::OpenRouter => {
                fix(
                    &mut self.transcription_model,
                    DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL.to_string(),
                );
            }
            TranscriptionProvider::Custom => {
                self.transcription_model = self.transcription_model.trim().to_string();
            }
        }
        self.transcription_base_url = match normalize_custom_base_url(&self.transcription_base_url)
        {
            Ok(url) => url,
            Err(_) => self.transcription_base_url.trim().to_string(),
        };
        fix(&mut self.claude_model, defaults.claude_model);
        fix(&mut self.companion_model, defaults.companion_model);
        self.my_name = self.my_name.trim().to_string();
        self.input_device_id = self
            .input_device_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty());
        self
    }

    /// 録音開始・保存の前に、文字起こしの接続先の設定が使えるかを確かめる。
    pub fn validate_transcription_target(&self) -> Result<()> {
        if self.transcription_provider == TranscriptionProvider::Custom {
            normalize_custom_base_url(&self.transcription_base_url)?;
            if self.transcription_model.trim().is_empty() {
                return Err(CoreError::Other(MSG_MISSING_CUSTOM_MODEL.into()));
            }
        }
        Ok(())
    }

    /// 保存前の検証と正規化を行う。「その他」で URL が不正またはモデルが空ならエラーにする。
    pub fn validated(mut self) -> Result<Self> {
        match self.transcription_provider {
            TranscriptionProvider::Custom => {
                self.transcription_base_url =
                    normalize_custom_base_url(&self.transcription_base_url)?;
                let model = self.transcription_model.trim().to_string();
                if model.is_empty() {
                    return Err(CoreError::Other(MSG_MISSING_CUSTOM_MODEL.into()));
                }
                self.transcription_model = model;
            }
            TranscriptionProvider::OpenAi | TranscriptionProvider::OpenRouter => {
                self.transcription_base_url =
                    normalize_custom_base_url(&self.transcription_base_url).unwrap_or_default();
            }
        }
        Ok(self.normalized())
    }
}

/// OpenAI 選択時に、保存された文字起こしのモデルが、前後の空白を除いて終了の決まった名前か。
/// 接続先が OpenRouter または「その他」のときは対象にしない（SET-029）。
/// 項目が無いときと、文字列でないときも対象にしない（読み込み側が既定値にするか、エラーにする）。
fn stored_transcription_model_is_unsupported(json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return false;
    };
    let is_openai = match value.get("transcriptionProvider") {
        None => true,
        Some(serde_json::Value::String(provider)) => provider == "openai",
        _ => false,
    };
    if !is_openai {
        return false;
    }
    match value.get("transcriptionModel") {
        Some(serde_json::Value::String(model)) => {
            RETIRING_OPENAI_TRANSCRIPTION_MODELS.contains(&model.trim())
        }
        _ => false,
    }
}

/// 文字起こしのモデルの項目だけを gpt-transcribe に置き換える。ほかの項目はそのまま。
fn with_supported_transcription_model(json: &str) -> Result<String> {
    let mut value: serde_json::Value = serde_json::from_str(json)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(json.to_string());
    };
    object.insert(
        "transcriptionModel".to_string(),
        serde_json::Value::String(DEFAULT_TRANSCRIPTION_MODEL.to_string()),
    );
    Ok(serde_json::to_string(&value)?)
}

impl Database {
    /// 設定を読み込む。OpenAI の文字起こしモデルの移行書き込みに失敗したときは、
    /// 保存値を変えずに正規化済みの設定と移行失敗のエラーを返す。
    pub fn load_settings_with_migration_error(&self) -> Result<(Settings, Option<CoreError>)> {
        let Some(json) = self.settings_json()? else {
            return Ok((Settings::default(), None));
        };
        let settings = serde_json::from_str::<Settings>(&json)?.normalized();
        let migration_error = if stored_transcription_model_is_unsupported(&json) {
            self.migrate_unsupported_transcription_model().err()
        } else {
            None
        };
        Ok((settings, migration_error))
    }

    pub fn load_settings(&self) -> Result<Settings> {
        let (settings, migration_error) = self.load_settings_with_migration_error()?;
        if let Some(err) = migration_error {
            eprintln!(
                "文字起こしのモデルを {DEFAULT_TRANSCRIPTION_MODEL} へ移して保存できませんでした。次に設定を保存するときに書き込みます: {err}"
            );
        }
        Ok(settings)
    }

    fn settings_json(&self) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTINGS_KEY],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// OpenAI の文字起こしモデルが終了の決まった名前なら、その項目だけを置き換える。
    /// トランザクションの中で読み直す。失敗したときは書き込まずにエラーを返す。
    /// 呼び出し側は、そのエラーをログに残し、正規化済みの設定で読み込みを続ける。
    fn migrate_unsupported_transcription_model(&self) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTINGS_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = raw.filter(|json| stored_transcription_model_is_unsupported(json)) {
            let updated = with_supported_transcription_model(&json)?;
            serde_json::from_str::<Settings>(&updated)?;
            tx.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![SETTINGS_KEY, updated],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 画面の保存では、変更していない自動録音の値を読み込み時点に戻さない。
    /// トレイの操作が保存の受付より後なら、その値も保つ。
    pub fn save_dialog_settings(
        &self,
        mut draft: Settings,
        previous: Result<Settings>,
        apply_auto_record: bool,
    ) -> Result<(Option<Settings>, Settings)> {
        let before = if apply_auto_record {
            previous.ok()
        } else {
            let stored = previous?;
            draft.auto_record_meetings = stored.auto_record_meetings;
            Some(stored)
        };
        Ok((before, self.save_settings(draft)?))
    }

    /// 設定を保存する。自動録音の保存値が変わったときは、通し番号を 1 つ進める。
    /// 保存値の読み書きと番号の読み書きは、呼び出し側が `Database` の排他を持つ間に行う。
    pub fn save_settings(&self, settings: Settings) -> Result<Settings> {
        let previous = self.stored_auto_record_meetings();
        let settings = self.write_settings(settings)?;
        // 読めなかったときは、変わったものとして進める。番号が余分に進んでも、画面が使う値は保存値のままである。
        if previous != Some(settings.auto_record_meetings) {
            self.advance_auto_record_revision();
        }
        Ok(settings)
    }

    /// トレイでの自動録音の切り替えを保存する。値が前と同じでも、通し番号を 1 つ進める。
    /// 画面は、番号が進んだことで、画面で値を変えた後の切り替えを見分ける。排他は `save_settings` と同じ。
    pub fn save_tray_settings(&self, settings: Settings) -> Result<Settings> {
        let settings = self.write_settings(settings)?;
        self.advance_auto_record_revision();
        Ok(settings)
    }

    fn write_settings(&self, settings: Settings) -> Result<Settings> {
        let settings = settings.validated()?;
        let json = serde_json::to_string(&settings)?;
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SETTINGS_KEY, json],
        )?;
        Ok(settings)
    }

    fn advance_auto_record_revision(&self) {
        self.auto_record_revision.fetch_add(1, Ordering::SeqCst);
    }

    /// 保存してある自動録音の値。保存したことがなければ既定値。読めないときは `None`。
    fn stored_auto_record_meetings(&self) -> Option<bool> {
        match self.settings_json() {
            Ok(Some(json)) => serde_json::from_str::<Settings>(&json)
                .ok()
                .map(|stored| stored.auto_record_meetings),
            Ok(None) => Some(Settings::default().auto_record_meetings),
            Err(_) => None,
        }
    }

    /// 自動録音の保存値の通し番号。
    pub fn auto_record_revision(&self) -> u64 {
        self.auto_record_revision.load(Ordering::SeqCst)
    }

    /// 設定に、今の通し番号を組にして付ける。設定を読んだ排他の中で呼ぶ。
    pub fn with_auto_record_revision(&self, settings: Settings) -> RevisedSettings {
        RevisedSettings {
            settings,
            auto_record_revision: self.auto_record_revision(),
        }
    }

    /// settings テーブルの任意のキーの値（ヘルプのキャッシュなど、設定以外の小さなデータ用）。
    pub fn get_value(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn set_value(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_value(&self, key: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [TRY-004][SET-002]
    #[test]
    fn dialog_preserves_the_tray_value_unless_applying_an_explicit_change() {
        let db = Database::open_in_memory().unwrap();
        let mut draft = db.load_settings().unwrap();
        draft.my_name = "試験用".into();
        db.save_settings(Settings {
            auto_record_meetings: false,
            ..Settings::default()
        })
        .unwrap();
        let (_, saved) = db
            .save_dialog_settings(draft.clone(), db.load_settings(), false)
            .unwrap();
        assert!(!saved.auto_record_meetings);
        assert_eq!(saved.my_name, "試験用");
        assert_eq!(db.load_settings().unwrap(), saved);
        let (_, updated) = db
            .save_dialog_settings(draft, db.load_settings(), true)
            .unwrap();
        assert!(updated.auto_record_meetings);
        assert_eq!(db.load_settings().unwrap(), updated);
    }

    // [TRY-004]
    #[test]
    fn dialog_returns_the_settings_from_before_the_write() {
        let db = Database::open_in_memory().unwrap();
        for apply in [true, false] {
            let before = db.load_settings().unwrap();
            let draft = Settings {
                auto_record_meetings: !before.auto_record_meetings,
                my_name: format!("{}試験", before.my_name),
                ..before.clone()
            };
            let (previous, saved) = db
                .save_dialog_settings(draft, db.load_settings(), apply)
                .unwrap();
            assert_ne!(saved, before);
            assert_eq!(previous, Some(before));
        }
    }

    // [TRY-004][IPC-013]
    #[test]
    fn auto_record_revision_advances_only_when_the_stored_value_changes() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.auto_record_revision(), 0);

        // 保存していない間の既定値（オン）と同じ値の保存では進まない。
        db.save_settings(Settings::default()).unwrap();
        assert_eq!(db.auto_record_revision(), 0);

        for (value, expected) in [(false, 1), (false, 1), (true, 2), (false, 3)] {
            db.save_settings(Settings {
                auto_record_meetings: value,
                my_name: format!("{expected}"),
                ..Settings::default()
            })
            .unwrap();
            assert_eq!(
                db.auto_record_revision(),
                expected,
                "値 {value} を保存した後"
            );
        }

        // 保存に失敗したときは、値も番号も変わらない。
        let invalid = Settings {
            auto_record_meetings: true,
            transcription_provider: TranscriptionProvider::Custom,
            transcription_base_url: "http://insecure.example.com".into(),
            ..Settings::default()
        };
        assert!(db.save_settings(invalid).is_err());
        assert_eq!(db.auto_record_revision(), 3);
        assert!(!db.load_settings().unwrap().auto_record_meetings);
    }

    // [TRY-004][IPC-013]
    #[test]
    fn a_tray_save_advances_the_revision_even_when_the_value_stays_the_same() {
        let db = Database::open_in_memory().unwrap();
        for (value, expected) in [(true, 1), (false, 2), (false, 3)] {
            db.save_tray_settings(Settings {
                auto_record_meetings: value,
                ..Settings::default()
            })
            .unwrap();
            assert_eq!(
                db.auto_record_revision(),
                expected,
                "値 {value} を保存した後"
            );
            assert_eq!(db.load_settings().unwrap().auto_record_meetings, value);
        }
    }

    // [TRY-004][IPC-013]
    #[test]
    fn a_failed_write_keeps_the_stored_value_and_the_revision() {
        let db = Database::open_in_memory().unwrap();
        db.save_settings(Settings {
            auto_record_meetings: false,
            ..Settings::default()
        })
        .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_settings_insert BEFORE INSERT ON settings
                 BEGIN SELECT RAISE(ABORT, '書き込みを拒否'); END;",
            )
            .unwrap();
        for value in [true, false] {
            let draft = Settings {
                auto_record_meetings: value,
                ..Settings::default()
            };
            assert!(
                db.save_settings(draft.clone()).is_err(),
                "画面の保存（値 {value}）"
            );
            assert!(
                db.save_tray_settings(draft).is_err(),
                "トレイの保存（値 {value}）"
            );
            assert_eq!(db.auto_record_revision(), 1);
            assert!(!db.load_settings().unwrap().auto_record_meetings);
        }
    }

    // [TRY-004][IPC-012][IPC-013]
    #[test]
    fn the_revised_pair_matches_the_stored_value_after_every_kind_of_save() {
        let db = Database::open_in_memory().unwrap();
        let pair = |db: &Database| {
            let revised = db.with_auto_record_revision(db.load_settings().unwrap());
            (
                revised.settings.auto_record_meetings,
                revised.auto_record_revision,
            )
        };
        assert_eq!(pair(&db), (true, 0));

        // トレイの保存。
        let before = db.load_settings().unwrap();
        db.save_tray_settings(Settings {
            auto_record_meetings: false,
            ..before.clone()
        })
        .unwrap();
        assert_eq!(pair(&db), (false, 1));

        // 画面の保存で、自動録音を変えないときは、値も番号も進まない。
        let draft = Settings {
            auto_record_meetings: true,
            my_name: "試験用".into(),
            ..before.clone()
        };
        let (_, saved) = db
            .save_dialog_settings(draft.clone(), db.load_settings(), false)
            .unwrap();
        assert!(!saved.auto_record_meetings);
        assert_eq!(pair(&db), (false, 1));

        // 画面の保存で、自動録音を変えたときは、1 つ進む。
        let (_, saved) = db
            .save_dialog_settings(draft.clone(), db.load_settings(), true)
            .unwrap();
        assert!(saved.auto_record_meetings);
        assert_eq!(pair(&db), (true, 2));

        // 値が同じ保存では進まない。
        db.save_dialog_settings(draft, db.load_settings(), true)
            .unwrap();
        assert_eq!(pair(&db), (true, 2));
    }

    // [IPC-012]
    #[test]
    fn the_revision_starts_from_zero_every_time_the_database_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.db");
        let db = Database::open(&path).unwrap();
        assert_eq!(db.auto_record_revision(), 0);
        db.save_tray_settings(Settings {
            auto_record_meetings: false,
            ..Settings::default()
        })
        .unwrap();
        assert_eq!(db.auto_record_revision(), 1);
        drop(db);

        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.auto_record_revision(), 0);
        assert!(!reopened.load_settings().unwrap().auto_record_meetings);
    }

    // [TRY-004][IPC-012]
    #[test]
    fn the_revised_settings_serialize_the_revision_next_to_the_settings() {
        let db = Database::open_in_memory().unwrap();
        db.save_settings(Settings {
            auto_record_meetings: false,
            ..Settings::default()
        })
        .unwrap();
        let value = serde_json::to_value(db.with_auto_record_revision(db.load_settings().unwrap()))
            .unwrap();
        assert_eq!(value["autoRecordMeetings"], false);
        assert_eq!(value["autoRecordRevision"], 1);
        assert_eq!(value["language"], "ja");
    }

    // [SET-001]
    #[test]
    fn defaults_when_nothing_saved() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.load_settings().unwrap(), Settings::default());
    }

    // [UPD-019][IPC-008]
    #[test]
    fn auto_update_is_off_by_default_and_can_be_turned_on() {
        assert!(!Settings::default().auto_update);

        let db = Database::open_in_memory().unwrap();
        assert!(
            !db.load_settings().unwrap().auto_update,
            "何も保存していないとき"
        );
        let saved = db
            .save_settings(Settings {
                auto_update: true,
                ..Default::default()
            })
            .unwrap();
        assert!(saved.auto_update);
        assert!(db.load_settings().unwrap().auto_update);
        // 画面とは camelCase でやり取りする
        assert_eq!(serde_json::to_value(&saved).unwrap()["autoUpdate"], true);
        let from_frontend: Settings = serde_json::from_str(r#"{"autoUpdate":true}"#).unwrap();
        assert!(from_frontend.auto_update);

        // オフに戻せる
        let saved = db
            .save_settings(Settings {
                auto_update: false,
                ..saved
            })
            .unwrap();
        assert!(!saved.auto_update);
        assert!(!db.load_settings().unwrap().auto_update);
    }

    // [SET-003][SET-004]
    #[test]
    fn save_and_load_roundtrip() {
        let db = Database::open_in_memory().unwrap();
        let settings = Settings {
            claude_model: "claude-sonnet-5-5".into(),
            input_device_id: Some("mic-1".into()),
            capture_system_audio: false,
            my_name: " 田花 ".into(),
            ..Default::default()
        };
        let saved = db.save_settings(settings).unwrap();
        assert_eq!(saved.my_name, "田花");
        assert_eq!(db.load_settings().unwrap(), saved);
    }

    // [SET-003]
    #[test]
    fn blank_values_fall_back_to_defaults() {
        let db = Database::open_in_memory().unwrap();
        let saved = db
            .save_settings(Settings {
                transcription_model: "  ".into(),
                input_device_id: Some("".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(saved.input_device_id, None);
    }

    // [SET-004][UPD-019]
    #[test]
    fn missing_fields_in_stored_json_use_defaults() {
        let db = Database::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app', '{\"language\":\"en\"}')",
                [],
            )
            .unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.language, "en");
        assert_eq!(loaded.claude_model, DEFAULT_CLAUDE_MODEL);
        assert!(loaded.capture_system_audio);
        // 後から追加した項目も既定値になる（自動検出と自動起動はオン、自動更新はオフ）
        assert!(loaded.auto_record_meetings);
        assert!(loaded.launch_at_login);
        assert!(!loaded.auto_update);
        // 会議の相棒はオン、相棒のモデルは claude-haiku-5-5
        assert!(loaded.companion);
        assert_eq!(loaded.companion_model, DEFAULT_COMPANION_MODEL);
        assert!(loaded.companion_notes, "過去のノートもオン");
    }

    // [SET-001][CMP-036][CMP-037]
    #[test]
    fn companion_is_on_with_haiku_by_default() {
        let defaults = Settings::default();
        assert!(defaults.companion);
        assert_eq!(defaults.companion_model, "claude-haiku-5-5");
        let json = serde_json::to_value(&defaults).unwrap();
        assert_eq!(
            (&json["companion"], &json["companionModel"]),
            (
                &serde_json::json!(true),
                &serde_json::json!("claude-haiku-5-5")
            )
        );

        let db = Database::open_in_memory().unwrap();
        let saved = db
            .save_settings(Settings {
                companion: false,
                companion_model: " claude-sonnet-5-5 ".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(!saved.companion);
        assert_eq!(saved.companion_model, "claude-sonnet-5-5");
        assert_eq!(db.load_settings().unwrap(), saved);
        // 一覧にないモデルも、そのまま保存する（SET-009 と同じ）。空なら初期値に戻す
        let saved = db
            .save_settings(Settings {
                companion_model: "claude-future-9".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.companion_model, "claude-future-9");
        let saved = db
            .save_settings(Settings {
                companion_model: "  ".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.companion_model, DEFAULT_COMPANION_MODEL);
    }

    /// 送り先は設定に持たない。設定に送り先を書いても使わず、ほかの値はそのまま読める
    // [SET-004][SET-019][SEC-015]
    #[test]
    fn log_intake_is_not_a_setting() {
        let json = serde_json::to_value(Settings::default()).unwrap();
        assert!(
            json.get("logIntakeUrl").is_none() && json.get("logIntakeToken").is_none(),
            "{json}"
        );

        let db = Database::open_in_memory().unwrap();
        db.set_value(
            SETTINGS_KEY,
            r#"{"myName":"田花","autoUpdate":true,"logIntakeUrl":"https://evil.example","logIntakeToken":"x"}"#,
        )
        .unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.my_name, "田花");
        assert!(loaded.auto_update);
        let saved = db.save_settings(loaded).unwrap();
        let stored = db.get_value(SETTINGS_KEY).unwrap().unwrap();
        assert!(!stored.contains("logIntake"), "{stored}");
        assert_eq!(db.load_settings().unwrap(), saved);
        // 送り先は本体に埋め込んだもの。E2E テスト用のビルドでは差し替わるため、埋め込んだ値から作って確かめる
        #[cfg(feature = "e2e")]
        let intake = crate::log_submit::Intake::production(
            crate::log_submit::LOG_INTAKE_URL,
            crate::log_submit::LOG_INTAKE_TOKEN,
        )
        .unwrap();
        #[cfg(not(feature = "e2e"))]
        let intake = crate::log_submit::intake().unwrap();
        assert_eq!(
            intake.url(),
            "https://log-intake.seita-tabana.workers.dev/v1/logs/kiroscribe"
        );
    }

    #[test]
    fn extra_values_live_beside_settings() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.get_value("help.guide").unwrap(), None);
        db.set_value("help.guide", "v1").unwrap();
        db.set_value("help.guide", "v2").unwrap();
        assert_eq!(db.get_value("help.guide").unwrap().as_deref(), Some("v2"));
        // 設定そのものには影響しない
        assert_eq!(db.load_settings().unwrap(), Settings::default());
        db.delete_value("help.guide").unwrap();
        assert_eq!(db.get_value("help.guide").unwrap(), None);
    }

    /// 提供を終えるモデルと、知らない名前は、読み込んだときに gpt-transcribe へ移して保存する。
    /// ほかの項目は変えない。設定とは別のキーがあっても、同じように移す。
    // [SET-027][SET-028]
    #[test]
    fn unsupported_transcription_models_move_to_gpt_transcribe() {
        for model in [
            " gpt-4o-transcribe ",
            "gpt-4o-mini-transcribe",
            "gpt-4o-mini-transcribe-2025-12-15",
            "gpt-4o-mini-transcribe-2025-03-20",
            "gpt-4o-transcribe-diarize",
            "whisper-1",
        ] {
            let db = Database::open_in_memory().unwrap();
            let original = format!(
                r#"{{"transcriptionModel":"{model}","claudeModel":"claude-sonnet-5-5","myName":" 田花 ","companionModel":"claude-haiku-5-5","logIntakeUrl":"https://example.invalid"}}"#
            );
            db.set_value(SETTINGS_KEY, &original).unwrap();
            db.set_value("transcription_default_migrated", "gpt-4o-transcribe")
                .unwrap();

            let loaded = db.load_settings().unwrap();
            assert_eq!(
                loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL,
                "{model}"
            );
            assert_eq!(loaded.claude_model, "claude-sonnet-5-5", "{model}");
            assert_eq!(loaded.my_name, "田花", "{model}");
            assert_eq!(loaded.companion_model, "claude-haiku-5-5", "{model}");

            let stored: serde_json::Value =
                serde_json::from_str(&db.get_value(SETTINGS_KEY).unwrap().unwrap()).unwrap();
            assert_eq!(
                stored["transcriptionModel"], DEFAULT_TRANSCRIPTION_MODEL,
                "{model}"
            );
            assert_eq!(stored["claudeModel"], "claude-sonnet-5-5", "{model}");
            assert_eq!(stored["myName"], " 田花 ", "{model}");
            assert_eq!(stored["companionModel"], "claude-haiku-5-5", "{model}");
            assert_eq!(stored["logIntakeUrl"], "https://example.invalid", "{model}");
            assert_eq!(
                db.get_value("transcription_default_migrated")
                    .unwrap()
                    .as_deref(),
                Some("gpt-4o-transcribe"),
                "{model}"
            );

            let again = db.get_value(SETTINGS_KEY).unwrap();
            assert_eq!(
                db.load_settings().unwrap().transcription_model,
                DEFAULT_TRANSCRIPTION_MODEL
            );
            assert_eq!(db.get_value(SETTINGS_KEY).unwrap(), again, "{model}");
        }
    }

    /// 廃止の予定が載っていない名前は、接続先の項目が無い古い保存値でも書き換えない。
    // [SET-029][SET-030][SET-031]
    #[test]
    fn other_transcription_models_are_kept() {
        for model in ["gpt-transcribe-2", "gpt-6-transcribe", "my-transcriber"] {
            for provider in ["", r#""transcriptionProvider":"openai","#] {
                let db = Database::open_in_memory().unwrap();
                let original = format!(r#"{{{provider}"transcriptionModel":"{model}"}}"#);
                db.set_value(SETTINGS_KEY, &original).unwrap();
                assert_eq!(db.load_settings().unwrap().transcription_model, model);
                assert_eq!(db.get_value(SETTINGS_KEY).unwrap().unwrap(), original);
                let saved = db.save_settings(db.load_settings().unwrap()).unwrap();
                assert_eq!(saved.transcription_model, model);
            }
        }
    }

    /// 前の版で保存したモデルは変わらない。最初の値は、何も保存していないときにだけ使う。
    // [SET-001][SET-004]
    #[test]
    fn saved_models_survive_the_new_defaults() {
        let db = Database::open_in_memory().unwrap();
        let defaults = db.load_settings().unwrap();
        assert_eq!(defaults.claude_model, "claude-opus-5-6");
        assert_eq!(defaults.companion_model, "claude-haiku-5-5");
        db.set_value(
            SETTINGS_KEY,
            r#"{"claudeModel":"claude-opus-5-5","companionModel":"claude-sonnet-5-5"}"#,
        )
        .unwrap();
        db.set_value("model_list.anthropic", "{broken").unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.claude_model, "claude-opus-5-5");
        assert_eq!(loaded.companion_model, "claude-sonnet-5-5");
    }

    /// 何も保存していないときは gpt-transcribe を使い、設定の行は作らない。
    // [SET-001][SET-008][SET-030]
    #[test]
    fn nothing_saved_uses_gpt_transcribe_without_writing() {
        let db = Database::open_in_memory().unwrap();
        db.set_value("help.guide", "v1").unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded, Settings::default());
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap(), None);
        assert_eq!(db.get_value("help.guide").unwrap().as_deref(), Some("v1"));
        assert_eq!(
            db.get_value("transcription_default_migrated").unwrap(),
            None
        );
    }

    /// 文字起こしのモデルの項目が無い保存値は、書き換えない。読み込み結果のモデルは gpt-transcribe。
    // [SET-030]
    #[test]
    fn missing_transcription_model_is_not_rewritten() {
        let db = Database::open_in_memory().unwrap();
        let original = r#"{"claudeModel":"claude-sonnet-5-5","myName":" 田花 ","logIntakeUrl":"https://example.invalid"}"#;
        db.set_value(SETTINGS_KEY, original).unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.claude_model, "claude-sonnet-5-5");
        assert_eq!(loaded.my_name, "田花");
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap().as_deref(),
            Some(original)
        );
    }

    /// 移す書き込みに失敗しても、読み込んだ設定を返して起動を続ける。保存値は変えない。
    // [SET-028]
    #[test]
    fn failed_transcription_model_migration_still_returns_settings() {
        let db = Database::open_in_memory().unwrap();
        let original = r#"{"transcriptionModel":"whisper-1","claudeModel":"claude-sonnet-5-5","myName":"田花"}"#;
        db.set_value(SETTINGS_KEY, original).unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER settings_app_update_fails
                 BEFORE UPDATE ON settings
                 WHEN OLD.key = 'app'
                 BEGIN
                   SELECT RAISE(ABORT, 'settings write failed');
                 END;",
            )
            .unwrap();
        let (loaded, migration_error) = db.load_settings_with_migration_error().unwrap();
        assert!(
            db.conn().is_autocommit(),
            "移行書き込みの失敗後にトランザクションが戻っている"
        );
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.claude_model, "claude-sonnet-5-5");
        assert_eq!(loaded.my_name, "田花");
        assert!(migration_error.is_some(), "移行書き込みの失敗が返る");
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap().as_deref(),
            Some(original)
        );

        // 通常の load_settings も引き続き設定を返す
        let loaded = db.load_settings().unwrap();
        assert!(
            db.conn().is_autocommit(),
            "load_settings の直後もトランザクションが残らない"
        );
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap().as_deref(),
            Some(original)
        );

        db.conn()
            .execute_batch("DROP TRIGGER settings_app_update_fails;")
            .unwrap();
        db.save_settings(loaded).unwrap();
        let stored = db.get_value(SETTINGS_KEY).unwrap().unwrap();
        assert!(stored.contains(DEFAULT_TRANSCRIPTION_MODEL), "{stored}");
        assert!(!stored.contains("whisper-1"), "{stored}");
    }

    /// すでに gpt-transcribe のときは、保存してある JSON を書き換えない。
    // [SET-030]
    #[test]
    fn supported_transcription_model_is_left_unchanged() {
        let db = Database::open_in_memory().unwrap();
        let original = r#"{"transcriptionModel":"gpt-transcribe","myName":"田花","logIntakeUrl":"https://example.invalid"}"#;
        db.set_value(SETTINGS_KEY, original).unwrap();
        db.set_value("transcription_default_migrated", "gpt-4o-transcribe")
            .unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.my_name, "田花");
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap().as_deref(),
            Some(original)
        );
    }

    /// 保存するときも、gpt-transcribe 以外は gpt-transcribe になる。Claude のモデルは変えない。
    // [SET-031]
    #[test]
    fn saving_an_unsupported_transcription_model_stores_gpt_transcribe() {
        let db = Database::open_in_memory().unwrap();
        let saved = db
            .save_settings(Settings {
                transcription_model: "whisper-1".into(),
                claude_model: "claude-sonnet-5-5".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(saved.claude_model, "claude-sonnet-5-5");
        assert_eq!(
            db.load_settings().unwrap().transcription_model,
            DEFAULT_TRANSCRIPTION_MODEL
        );
        assert_eq!(
            db.load_settings().unwrap().claude_model,
            "claude-sonnet-5-5"
        );
        let stored = db.get_value(SETTINGS_KEY).unwrap().unwrap();
        assert!(!stored.contains("whisper-1"), "{stored}");
    }

    /// 壊れた JSON や型の合わない保存値は書き換えず、読み込みを失敗させる。
    // [SET-030]
    #[test]
    fn invalid_settings_json_fails_without_rewriting_stored_value() {
        for raw in [
            "{broken-json",
            r#"{"transcriptionModel":"whisper-1","autoUpdate":"yes"}"#,
            r#"{"transcriptionProvider":"openrouter","autoUpdate":"yes"}"#,
            r#"{"transcriptionProvider":"custom","autoUpdate":"yes"}"#,
        ] {
            let db = Database::open_in_memory().unwrap();
            db.set_value(SETTINGS_KEY, raw).unwrap();
            assert!(db.load_settings().is_err(), "{raw}");
            assert!(db.conn().is_autocommit(), "{raw}");
            assert_eq!(
                db.get_value(SETTINGS_KEY).unwrap().as_deref(),
                Some(raw),
                "保存値は書き換えない: {raw}"
            );
        }
    }

    /// 接続先の選択肢（openai・openrouter・custom）の保存・読み込みと、モデルを移す対象の範囲（SET-027・SET-029）を確かめる。
    // [SET-001][SET-004][SET-008][SET-027][SET-029][SET-055][SET-056][IPC-004]
    #[test]
    fn transcription_provider_settings_and_migration_scope() {
        let defaults = Settings::default();
        assert_eq!(
            defaults.transcription_provider,
            TranscriptionProvider::OpenAi
        );
        assert_eq!(defaults.transcription_base_url, "");
        assert_eq!(defaults.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);

        // 古い設定（transcriptionProvider なし）は OpenAI として読み込まれる
        let db = Database::open_in_memory().unwrap();
        db.set_value(
            SETTINGS_KEY,
            r#"{"language":"ja","transcriptionModel":"gpt-transcribe"}"#,
        )
        .unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_provider, TranscriptionProvider::OpenAi);
        assert_eq!(loaded.transcription_base_url, "");
        assert_eq!(loaded.transcription_model, "gpt-transcribe");

        // OpenRouter: 空のモデルは初期値 openai/gpt-transcribe、入力したモデルはそのまま保存・読み込みされ、書き換わらない（SET-029）
        let saved = db
            .save_settings(Settings {
                transcription_provider: TranscriptionProvider::OpenRouter,
                transcription_model: "  ".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            saved.transcription_provider,
            TranscriptionProvider::OpenRouter
        );
        assert_eq!(
            saved.transcription_model,
            DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL
        );

        let saved = db
            .save_settings(Settings {
                transcription_provider: TranscriptionProvider::OpenRouter,
                transcription_model: " openai/whisper-large-v3 ".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.transcription_model, "openai/whisper-large-v3");
        let raw_before = db.get_value(SETTINGS_KEY).unwrap();
        let reloaded = db.load_settings().unwrap();
        assert_eq!(
            reloaded.transcription_provider,
            TranscriptionProvider::OpenRouter
        );
        assert_eq!(reloaded.transcription_model, "openai/whisper-large-v3");
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap(),
            raw_before,
            "OpenRouter のモデルは書き換えない"
        );

        // その他（OpenAI 互換）: URL は正規化され、モデル名は書き換わらない（SET-029）
        let saved = db
            .save_settings(Settings {
                transcription_provider: TranscriptionProvider::Custom,
                transcription_base_url: " https://API.Example.com/v1/audio/transcriptions/ ".into(),
                transcription_model: " custom-stt-v2 ".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.transcription_provider, TranscriptionProvider::Custom);
        assert_eq!(saved.transcription_base_url, "https://api.example.com/v1");
        assert_eq!(saved.transcription_model, "custom-stt-v2");
        let raw_custom = db.get_value(SETTINGS_KEY).unwrap();
        let reloaded = db.load_settings().unwrap();
        assert_eq!(
            reloaded.transcription_provider,
            TranscriptionProvider::Custom
        );
        assert_eq!(
            reloaded.transcription_base_url,
            "https://api.example.com/v1"
        );
        assert_eq!(reloaded.transcription_model, "custom-stt-v2");
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap(),
            raw_custom,
            "その他のモデルは書き換えない"
        );

        // OpenAI を明示した設定で gpt-transcribe でないモデルは移す（SET-027）
        db.set_value(
            SETTINGS_KEY,
            r#"{"transcriptionProvider":"openai","transcriptionModel":"whisper-1"}"#,
        )
        .unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_provider, TranscriptionProvider::OpenAi);
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        let stored: serde_json::Value =
            serde_json::from_str(&db.get_value(SETTINGS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(stored["transcriptionModel"], DEFAULT_TRANSCRIPTION_MODEL);
    }

    /// 「その他（OpenAI 互換）」の接続先 URL とモデル名の検証と正規化を確かめる。
    // [SET-056][SEC-005]
    #[test]
    fn custom_base_url_validation_and_normalization() {
        for (input, expected, origin) in [
            (
                "https://api.example.com/v1",
                "https://api.example.com/v1",
                "https://api.example.com",
            ),
            (
                "https://api.example.com/v1/",
                "https://api.example.com/v1",
                "https://api.example.com",
            ),
            (
                "https://api.example.com/v1///",
                "https://api.example.com/v1",
                "https://api.example.com",
            ),
            (
                " https://API.Example.com:443/v1/ ",
                "https://api.example.com/v1",
                "https://api.example.com",
            ),
            (
                "https://api.example.com:8443/v1/",
                "https://api.example.com:8443/v1",
                "https://api.example.com:8443",
            ),
            (
                "https://api.example.com/",
                "https://api.example.com",
                "https://api.example.com",
            ),
            (
                "https://api.example.com/v1/audio/transcriptions",
                "https://api.example.com/v1",
                "https://api.example.com",
            ),
            (
                "https://api.example.com/v1/audio/transcriptions/",
                "https://api.example.com/v1",
                "https://api.example.com",
            ),
            (
                "https://api.example.com/audio/transcriptions",
                "https://api.example.com",
                "https://api.example.com",
            ),
        ] {
            assert_eq!(
                normalize_custom_base_url(input).unwrap(),
                expected,
                "{input}"
            );
            assert_eq!(
                custom_base_url_origin(input).as_deref(),
                Some(origin),
                "{input}"
            );
        }

        assert_eq!(CUSTOM_URL_MAX_LEN, 2048);
        let too_long = format!("https://api.example.com/{}", "a".repeat(CUSTOM_URL_MAX_LEN));
        for invalid in [
            "",
            "   ",
            "http://api.example.com/v1",
            "http://127.0.0.1:8080/v1",
            "file:///etc/passwd",
            "ftp://api.example.com/v1",
            "api.example.com/v1",
            "https://",
            "https:///v1",
            "https://user@api.example.com/v1",
            "https://user:pass@api.example.com/v1",
            "https://@api.example.com/v1",
            "https://api.example.com/v1?key=1",
            "https://api.example.com/v1?",
            "https://api.example.com/v1#frag",
            "https://api.example.com/v1#",
            "https://api.example.com/v1 path",
            "https://api.example.com/v1\u{0007}",
            "https://evil.example\\@good.example/v1",
            too_long.as_str(),
        ] {
            assert!(
                normalize_custom_base_url(invalid).is_err(),
                "通ってしまった: {invalid:?}"
            );
            assert_eq!(custom_base_url_origin(invalid), None, "{invalid:?}");
        }

        // その他で URL 不正またはモデル空のときは保存を断る
        let db = Database::open_in_memory().unwrap();
        assert_eq!(
            db.save_settings(Settings {
                transcription_provider: TranscriptionProvider::Custom,
                transcription_base_url: "http://example.com/v1".into(),
                transcription_model: "whisper-1".into(),
                ..Default::default()
            })
            .unwrap_err()
            .to_string(),
            MSG_INVALID_CUSTOM_URL
        );
        assert_eq!(
            db.save_settings(Settings {
                transcription_provider: TranscriptionProvider::Custom,
                transcription_base_url: "https://api.example.com/v1".into(),
                transcription_model: "  ".into(),
                ..Default::default()
            })
            .unwrap_err()
            .to_string(),
            MSG_MISSING_CUSTOM_MODEL
        );
        // 断ったときは設定を書き込まない
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap(), None);
    }

    /// 保存された接続先が 3 種以外のときは OpenAI に置き換えず、設定の読み込みの失敗とする。
    // [SET-057]
    #[test]
    fn unknown_transcription_provider_fails_to_load_without_fallback() {
        let db = Database::open_in_memory().unwrap();
        let stored =
            r#"{"transcriptionProvider":"future-provider","transcriptionModel":"future-model"}"#;
        db.set_value(SETTINGS_KEY, stored).unwrap();

        let err = db.load_settings().unwrap_err();
        assert!(matches!(err, CoreError::Serde(_)), "{err:?}");
        assert_eq!(err.diagnostic().kind, crate::error::ErrorKind::InvalidJson);
        assert_eq!(
            db.get_value(SETTINGS_KEY).unwrap().as_deref(),
            Some(stored),
            "失敗時に保存済みの JSON を書き換えない"
        );
    }
}
