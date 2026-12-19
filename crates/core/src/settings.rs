//! アプリ設定（API キー以外）。SQLite の settings テーブルに JSON で保存する。

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::error::{CoreError, Result};

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-transcribe";
pub const DEFAULT_CLAUDE_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_LANGUAGE: &str = "ja";
/// 会議の相棒の判定と選択に使う Claude のモデルの初期値。
pub const DEFAULT_COMPANION_MODEL: &str = "claude-haiku-5-5";

const SETTINGS_KEY: &str = "app";

/// ユーザ設定。項目を増やしても古い保存データを読めるよう、欠けた項目は既定値で補う。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// 文字起こしの言語（ISO-639-1）。
    pub language: String,
    /// 文字起こしのモデル。使う値は [`DEFAULT_TRANSCRIPTION_MODEL`] だけ。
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: DEFAULT_LANGUAGE.to_string(),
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
        // 文字起こしのモデルは gpt-transcribe だけを使う。
        self.transcription_model = DEFAULT_TRANSCRIPTION_MODEL.to_string();
        fix(&mut self.claude_model, defaults.claude_model);
        fix(&mut self.companion_model, defaults.companion_model);
        self.my_name = self.my_name.trim().to_string();
        self.input_device_id = self
            .input_device_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty());
        self
    }
}

/// 保存された文字起こしのモデルが、前後の空白を除いて gpt-transcribe でないとき。
/// 項目が無いときと、文字列でないときは対象にしない（読み込み側が既定値にするか、エラーにする）。
fn stored_transcription_model_is_unsupported(json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return false;
    };
    match value.get("transcriptionModel") {
        Some(serde_json::Value::String(model)) => model.trim() != DEFAULT_TRANSCRIPTION_MODEL,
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
    /// 設定を読み込む。文字起こしモデルの移行書き込みに失敗したときは、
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

    /// 保存された文字起こしのモデルが gpt-transcribe でなければ、その項目だけを置き換えて保存する。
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

    pub fn save_settings(&self, settings: Settings) -> Result<Settings> {
        let settings = settings.normalized();
        let json = serde_json::to_string(&settings)?;
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SETTINGS_KEY, json],
        )?;
        Ok(settings)
    }

    /// settings テーブルの任意のキーの値（ヘルプのキャッシュなど、設定以外の小さなデータ用）。
    pub fn get_value(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| row.get(0))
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
        self.conn().execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(!db.load_settings().unwrap().auto_update, "何も保存していないとき");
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
        let saved = db.save_settings(Settings { auto_update: false, ..saved }).unwrap();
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
        assert_eq!((&json["companion"], &json["companionModel"]), (&serde_json::json!(true), &serde_json::json!("claude-haiku-5-5")));

        let db = Database::open_in_memory().unwrap();
        let saved = db
            .save_settings(Settings { companion: false, companion_model: " claude-sonnet-5-5 ".into(), ..Default::default() })
            .unwrap();
        assert!(!saved.companion);
        assert_eq!(saved.companion_model, "claude-sonnet-5-5");
        assert_eq!(db.load_settings().unwrap(), saved);
        // 一覧にないモデルも、そのまま保存する（SET-009 と同じ）。空なら初期値に戻す
        let saved = db.save_settings(Settings { companion_model: "claude-future-9".into(), ..Default::default() }).unwrap();
        assert_eq!(saved.companion_model, "claude-future-9");
        let saved = db.save_settings(Settings { companion_model: "  ".into(), ..Default::default() }).unwrap();
        assert_eq!(saved.companion_model, DEFAULT_COMPANION_MODEL);
    }

    /// 送り先は設定に持たない。設定に送り先を書いても使わず、ほかの値はそのまま読める
    // [SET-004][SET-019][SEC-015]
    #[test]
    fn log_intake_is_not_a_setting() {
        let json = serde_json::to_value(Settings::default()).unwrap();
        assert!(json.get("logIntakeUrl").is_none() && json.get("logIntakeToken").is_none(), "{json}");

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
        assert_eq!(intake.url(), "https://log-intake.seita-tabana.workers.dev/v1/logs/kiroscribe");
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
    // [SET-008]
    #[test]
    fn unsupported_transcription_models_move_to_gpt_transcribe() {
        for model in [
            " gpt-4o-transcribe ",
            "gpt-4o-mini-transcribe",
            "whisper-1",
            "my-transcriber",
        ] {
            let db = Database::open_in_memory().unwrap();
            let original = format!(
                r#"{{"transcriptionModel":"{model}","claudeModel":"claude-sonnet-5-5","myName":" 田花 ","companionModel":"claude-haiku-5-5","logIntakeUrl":"https://example.invalid"}}"#
            );
            db.set_value(SETTINGS_KEY, &original).unwrap();
            db.set_value("transcription_default_migrated", "gpt-4o-transcribe").unwrap();

            let loaded = db.load_settings().unwrap();
            assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL, "{model}");
            assert_eq!(loaded.claude_model, "claude-sonnet-5-5", "{model}");
            assert_eq!(loaded.my_name, "田花", "{model}");
            assert_eq!(loaded.companion_model, "claude-haiku-5-5", "{model}");

            let stored: serde_json::Value =
                serde_json::from_str(&db.get_value(SETTINGS_KEY).unwrap().unwrap()).unwrap();
            assert_eq!(stored["transcriptionModel"], DEFAULT_TRANSCRIPTION_MODEL, "{model}");
            assert_eq!(stored["claudeModel"], "claude-sonnet-5-5", "{model}");
            assert_eq!(stored["myName"], " 田花 ", "{model}");
            assert_eq!(stored["companionModel"], "claude-haiku-5-5", "{model}");
            assert_eq!(stored["logIntakeUrl"], "https://example.invalid", "{model}");
            assert_eq!(
                db.get_value("transcription_default_migrated").unwrap().as_deref(),
                Some("gpt-4o-transcribe"),
                "{model}"
            );

            let again = db.get_value(SETTINGS_KEY).unwrap();
            assert_eq!(db.load_settings().unwrap().transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
            assert_eq!(db.get_value(SETTINGS_KEY).unwrap(), again, "{model}");
        }
    }

    /// 何も保存していないときは gpt-transcribe を使い、設定の行は作らない。
    // [SET-001][SET-008]
    #[test]
    fn nothing_saved_uses_gpt_transcribe_without_writing() {
        let db = Database::open_in_memory().unwrap();
        db.set_value("help.guide", "v1").unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded, Settings::default());
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap(), None);
        assert_eq!(db.get_value("help.guide").unwrap().as_deref(), Some("v1"));
        assert_eq!(db.get_value("transcription_default_migrated").unwrap(), None);
    }

    /// 文字起こしのモデルの項目が無い保存値は、書き換えない。読み込み結果のモデルは gpt-transcribe。
    // [SET-008]
    #[test]
    fn missing_transcription_model_is_not_rewritten() {
        let db = Database::open_in_memory().unwrap();
        let original = r#"{"claudeModel":"claude-sonnet-5-5","myName":" 田花 ","logIntakeUrl":"https://example.invalid"}"#;
        db.set_value(SETTINGS_KEY, original).unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.claude_model, "claude-sonnet-5-5");
        assert_eq!(loaded.my_name, "田花");
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap().as_deref(), Some(original));
    }

    /// 移す書き込みに失敗しても、読み込んだ設定を返して起動を続ける。保存値は変えない。
    // [SET-008]
    #[test]
    fn failed_transcription_model_migration_still_returns_settings() {
        let db = Database::open_in_memory().unwrap();
        let original =
            r#"{"transcriptionModel":"whisper-1","claudeModel":"claude-sonnet-5-5","myName":"田花"}"#;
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
        assert!(db.conn().is_autocommit(), "移行書き込みの失敗後にトランザクションが戻っている");
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.claude_model, "claude-sonnet-5-5");
        assert_eq!(loaded.my_name, "田花");
        assert!(migration_error.is_some(), "移行書き込みの失敗が返る");
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap().as_deref(), Some(original));

        // 通常の load_settings も引き続き設定を返す
        let loaded = db.load_settings().unwrap();
        assert!(db.conn().is_autocommit(), "load_settings の直後もトランザクションが残らない");
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap().as_deref(), Some(original));

        db.conn().execute_batch("DROP TRIGGER settings_app_update_fails;").unwrap();
        db.save_settings(loaded).unwrap();
        let stored = db.get_value(SETTINGS_KEY).unwrap().unwrap();
        assert!(stored.contains(DEFAULT_TRANSCRIPTION_MODEL), "{stored}");
        assert!(!stored.contains("whisper-1"), "{stored}");
    }

    /// すでに gpt-transcribe のときは、保存してある JSON を書き換えない。
    // [SET-008]
    #[test]
    fn supported_transcription_model_is_left_unchanged() {
        let db = Database::open_in_memory().unwrap();
        let original = r#"{"transcriptionModel":"gpt-transcribe","myName":"田花","logIntakeUrl":"https://example.invalid"}"#;
        db.set_value(SETTINGS_KEY, original).unwrap();
        db.set_value("transcription_default_migrated", "gpt-4o-transcribe").unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.my_name, "田花");
        assert_eq!(db.get_value(SETTINGS_KEY).unwrap().as_deref(), Some(original));
    }

    /// 保存するときも、gpt-transcribe 以外は gpt-transcribe になる。Claude のモデルは変えない。
    // [SET-008]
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
        assert_eq!(db.load_settings().unwrap().transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(db.load_settings().unwrap().claude_model, "claude-sonnet-5-5");
        let stored = db.get_value(SETTINGS_KEY).unwrap().unwrap();
        assert!(!stored.contains("whisper-1"), "{stored}");
    }

    /// 壊れた JSON や型の合わない保存値は書き換えず、読み込みを失敗させる。
    // [SET-008]
    #[test]
    fn invalid_settings_json_fails_without_rewriting_stored_value() {
        for raw in [
            "{broken-json",
            r#"{"transcriptionModel":"whisper-1","autoUpdate":"yes"}"#,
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
}
