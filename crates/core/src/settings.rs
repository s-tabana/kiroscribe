//! アプリ設定（API キー以外）。SQLite の settings テーブルに JSON で保存する。

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::error::Result;

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-transcribe";
/// 以前の文字起こしモデルの既定値。保存値がこれと一致し、まだ移していなければ、いまの既定値へ移す。
const PREVIOUS_DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-4o-transcribe";
/// 以前の既定値からの移行を、1 回だけ行ったことの印。設定の JSON には入れない。
const TRANSCRIPTION_DEFAULT_MIGRATED_KEY: &str = "transcription_default_migrated";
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
    /// OpenAI の文字起こしモデル。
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
        fix(&mut self.transcription_model, defaults.transcription_model);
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

impl Database {
    pub fn load_settings(&self) -> Result<Settings> {
        let raw: Option<String> = self
            .conn()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [SETTINGS_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let mut settings = match &raw {
            Some(json) => serde_json::from_str::<Settings>(json)?.normalized(),
            None => Settings::default(),
        };
        if self.get_value(TRANSCRIPTION_DEFAULT_MIGRATED_KEY)?.is_none() {
            self.migrate_previous_transcription_default(&mut settings, raw.is_some())?;
        }
        Ok(settings)
    }

    /// 保存値が以前の既定値なら、いまの既定値へ移してから印を付ける。設定の書き込みが先で、印はそのあと。
    fn migrate_previous_transcription_default(
        &self,
        settings: &mut Settings,
        had_row: bool,
    ) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        let already: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [TRANSCRIPTION_DEFAULT_MIGRATED_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if already.is_some() {
            tx.commit()?;
            return Ok(());
        }
        if had_row && settings.transcription_model == PREVIOUS_DEFAULT_TRANSCRIPTION_MODEL {
            settings.transcription_model = DEFAULT_TRANSCRIPTION_MODEL.to_string();
            let json = serde_json::to_string(&*settings)?;
            tx.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![SETTINGS_KEY, json],
            )?;
        }
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                TRANSCRIPTION_DEFAULT_MIGRATED_KEY,
                PREVIOUS_DEFAULT_TRANSCRIPTION_MODEL
            ],
        )?;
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
    use rusqlite::params;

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

    /// 保存値が以前の既定値なら、最初の読み込みでいまの既定値へ移す。移したあとの選び直しは残す。
    // [SET-008]
    #[test]
    fn previous_default_transcription_model_moves_once() {
        let db = Database::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app', ?1)",
                params![
                    r#"{"transcriptionModel":" gpt-4o-transcribe ","claudeModel":"claude-sonnet-5-5","myName":"田花"}"#
                ],
            )
            .unwrap();

        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(loaded.claude_model, "claude-sonnet-5-5");
        assert_eq!(loaded.my_name, "田花");
        let stored = db.get_value("app").unwrap().unwrap();
        assert!(stored.contains("gpt-transcribe"), "{stored}");
        assert!(!stored.contains("gpt-4o-transcribe"), "{stored}");
        assert_eq!(
            db.load_settings().unwrap().transcription_model,
            DEFAULT_TRANSCRIPTION_MODEL
        );

        let saved = db
            .save_settings(Settings {
                transcription_model: PREVIOUS_DEFAULT_TRANSCRIPTION_MODEL.into(),
                ..loaded
            })
            .unwrap();
        assert_eq!(
            saved.transcription_model,
            PREVIOUS_DEFAULT_TRANSCRIPTION_MODEL
        );
        assert_eq!(
            db.load_settings().unwrap().transcription_model,
            PREVIOUS_DEFAULT_TRANSCRIPTION_MODEL
        );
    }

    /// 以前の既定値以外は移さない。何も保存していない状態で以前の既定値を選んでも、次の読み込みで戻さない。
    // [SET-008]
    #[test]
    fn other_transcription_models_stay_and_the_previous_default_can_be_chosen() {
        let db = Database::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app', ?1)",
                params![
                    r#"{"transcriptionModel":"whisper-1","companionModel":"claude-sonnet-5-5"}"#
                ],
            )
            .unwrap();
        let loaded = db.load_settings().unwrap();
        assert_eq!(loaded.transcription_model, "whisper-1");
        assert_eq!(loaded.companion_model, "claude-sonnet-5-5");
        let saved = db
            .save_settings(Settings {
                transcription_model: "gpt-4o-transcribe".into(),
                ..loaded
            })
            .unwrap();
        assert_eq!(saved.transcription_model, "gpt-4o-transcribe");
        assert_eq!(
            db.load_settings().unwrap().transcription_model,
            "gpt-4o-transcribe"
        );

        let fresh = Database::open_in_memory().unwrap();
        assert_eq!(
            fresh.load_settings().unwrap().transcription_model,
            DEFAULT_TRANSCRIPTION_MODEL
        );
        let chosen = fresh
            .save_settings(Settings {
                transcription_model: "gpt-4o-mini-transcribe".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(chosen.transcription_model, "gpt-4o-mini-transcribe");
        let chosen = fresh
            .save_settings(Settings {
                transcription_model: "gpt-4o-transcribe".into(),
                ..chosen
            })
            .unwrap();
        assert_eq!(
            fresh.load_settings().unwrap().transcription_model,
            "gpt-4o-transcribe"
        );
        assert_eq!(chosen.claude_model, DEFAULT_CLAUDE_MODEL);
    }
}
