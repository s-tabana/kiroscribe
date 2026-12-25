//! デバッグ用のログの書き出し: ログのファイル・会議の検出の記録・環境の情報を、1 つの ZIP にまとめる。
//!
//! 設定画面の「デバッグ用のログを保存…」から呼ぶ。「提出」から送るときも、[`build_bundle`] の結果をそのまま使う。
//!
//! ZIP の中身:
//! - `README.txt` … 中身の説明
//! - `environment.json` … アプリと OS のバージョン、秘密でない設定（[`Environment`]）
//! - `meeting-detection.json` … 会議の検出の記録（[`crate::meeting_record::MeetingRecord`]）
//! - `logs/kiroscribe-<年月日>.log` … デバッグ用のログ（[`crate::debug_log`]）。新形式（`v: 2`）は欄を検証し、旧形式（版なし）は検証できた欄だけを取り出す

use std::io::{Cursor, Write};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::db::Database;
use crate::debug_log::{
    extract_legacy_line, safe_language, validate_v2_line, BundleLineV2, SafeModelName,
};
use crate::meeting_record::MeetingRecord;
use crate::secrets::ApiKeyStatus;
use crate::settings::{Settings, TranscriptionProvider};

/// ZIP の中の名前。
pub const README: &str = "README.txt";
pub const ENVIRONMENT: &str = "environment.json";
pub const MEETING_RECORD: &str = "meeting-detection.json";
pub const LOG_DIR: &str = "logs";

/// 書き出す設定（秘密でないものだけ）。API キーは、設定済みかどうかだけ。
/// 自分の呼び名・マイクの ID（デバイスの名前を含む）・「その他」の接続先 URL は入れない。
/// 接続先・言語・文字起こしモデル・Claude モデルは既知の区分だけを残し、自由入力や既知外の値は `"other"` に置き換える。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeSettings {
    pub language: String,
    pub transcription_provider: TranscriptionProvider,
    pub transcription_model: String,
    pub claude_model: String,
    pub companion: bool,
    pub companion_model: String,
    /// マイクを選んであるか（`false` なら既定のマイク）
    pub input_device_selected: bool,
    pub capture_system_audio: bool,
    /// 議事録での自分の呼び名を決めてあるか
    pub my_name_set: bool,
    pub auto_record_meetings: bool,
    pub launch_at_login: bool,
    pub auto_update: bool,
    pub openai_key_configured: bool,
    pub openrouter_key_configured: bool,
    pub custom_key_configured: bool,
    pub anthropic_key_configured: bool,
}

impl SafeSettings {
    /// モデルの名前を、保存してある一覧に照らして残す。
    pub fn with_model_names(mut self, settings: &Settings, db: &Database) -> Self {
        self.transcription_model = db.transcription_model_name(settings).as_str().to_string();
        self.claude_model = db
            .claude_model_name(&settings.claude_model)
            .as_str()
            .to_string();
        self.companion_model = db
            .claude_model_name(&settings.companion_model)
            .as_str()
            .to_string();
        self
    }

    pub fn new(settings: &Settings, keys: Option<&ApiKeyStatus>) -> Self {
        Self {
            language: safe_language(&settings.language).to_string(),
            transcription_provider: settings.transcription_provider,
            transcription_model: SafeModelName::transcription(
                None,
                settings.transcription_provider,
                &settings.transcription_model,
            )
            .as_str()
            .to_string(),
            claude_model: SafeModelName::claude(None, &settings.claude_model)
                .as_str()
                .to_string(),
            companion: settings.companion,
            companion_model: SafeModelName::claude(None, &settings.companion_model)
                .as_str()
                .to_string(),
            input_device_selected: settings.input_device_id.is_some(),
            capture_system_audio: settings.capture_system_audio,
            my_name_set: !settings.my_name.is_empty(),
            auto_record_meetings: settings.auto_record_meetings,
            launch_at_login: settings.launch_at_login,
            auto_update: settings.auto_update,
            openai_key_configured: keys.is_some_and(|k| k.openai),
            openrouter_key_configured: keys.is_some_and(|k| k.openrouter),
            custom_key_configured: keys.is_some_and(|k| k.custom),
            anthropic_key_configured: keys.is_some_and(|k| k.anthropic),
        }
    }
}

/// 環境の情報（`environment.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub app_version: String,
    /// OS の名前とバージョン（[`os_description`]）
    pub os: String,
    /// Windows のビルド番号（[`windows_build`]。Windows 以外では `None`）
    pub os_build: Option<String>,
    /// CPU の種類（x86_64 など）
    pub arch: String,
    /// 書き出した時刻（RFC 3339）
    pub created_at: String,
    /// 「詳しい記録」の期限（RFC 3339）。オフなら `None`
    pub verbose_until: Option<String>,
    /// 設定（読めなかったら `None`）
    pub settings: Option<SafeSettings>,
}

/// まとめる材料。
pub struct BundleInput<'a> {
    /// ログのファイル（[`crate::debug_log::DebugLog::files`]）
    pub log_files: &'a [std::path::PathBuf],
    pub environment: &'a Environment,
    pub meeting_record: &'a MeetingRecord,
}

fn readme(environment: &Environment) -> String {
    format!(
        "Kiroscribe のデバッグ用のログ（{created}、Kiroscribe {version}）\n\
         \n\
         不具合の原因を調べるための記録です。中身は次のとおりです。\n\
         \n\
         - {ENVIRONMENT}: アプリと OS のバージョン、Windows のビルド番号、CPU の種類、ZIP を作った時刻、「詳しい記録を残す」の期限、設定（API キー・呼び名・マイクは設定済みかどうかだけ、会議の相棒・相手の声の取り込み・会議の自動検出・Windows の起動時の起動・自動更新はオン・オフ、接続先・言語・モデルは既知の区分。「その他」の URL とホスト名は含めない）\n\
         - {MEETING_RECORD}: 会議の検出の記録（マイク使用の開始・終了の時刻、録音セッションの状態、拡張機能の通知、Slack のログの状態、Zoom の会議の窓があるか、会議のサイトのホスト名、ブラウザのプロセス ID と起動時刻、および下の範囲のアプリ名。未知のブラウザ名は other、Zoom サブドメインは *.zoom.us）\n\
         - {LOG_DIR}/: アプリの動き（起動と終了、更新の確認、会議の検出の判断〔下の範囲のアプリ名を含む〕、録音、文字起こしと AI の処理の成否・時間・エラー分類コード、終了理由・Windows のセッション終了通知・前回終了記録の欠落・パニック時のアプリ内ソース位置・スレッド区分・進行中の処理区分、会議の相棒の判定・選択の成否と停止の理由、ノートごとの乱数の ID）。更新のインストール、録音と文字起こしの件数・時間・データの量、モデルの一覧の取得の成否と件数、画面のエラーと失敗した操作の分類、拡張機能との接続の準備の失敗、ログの提出の結果と提出の番号も入ります。相棒のウィンドウの状態と、相棒が読んだブラウザの履歴とブックマークの件数も入ります。会議の検出の判断には、会議のサイトのホスト名、ブラウザのプロセス ID と起動時刻、マイクの許可の状態も入ります。「詳しい記録を残す」をオンにした間は、文字起こしの 1 件ごとの話者・時刻・文字数・捨てた理由も入ります\n\
         \n\
         ログと {MEETING_RECORD} に残すアプリ名の範囲は次のとおりです（それ以外は other）。\n\
         - 既知の会議アプリ・ブラウザ・診断用の既知プロセス（update.exe・msedgewebview2.exe など）・Kiroscribe 自身の名前（置き場所を問わない。既知ストアアプリは正規化名）\n\
         - Windows の既定の Program Files・Program Files (x86)（通常は C: ドライブ）と、その中の WindowsApps 配下のアプリのうち、ASCII の英数字と . _ - だけで構成され、.exe で終わる実行ファイル名\n\
         - ストアアプリのパッケージ名のうち、ASCII の英数字と . _ - だけの名前（既知の発行元 ID 以外は固定の語 publisher に置換）\n\
         \n\
         API キー、録音した音声、文字起こし・メモ・議事録・AI チャットの本文は含まれません。\n\
         窓やタブの題、URL のパスとクエリ、ローカルのパス、利用者名、外部由来の自由記述エラー本文、パニックのメッセージ、文字起こしの「その他（OpenAI 互換）」で入力した URL・ホスト名・自由入力のモデル名は記録しません。\n\
         旧版で記録されたログの行については、検証できた項目だけを取り出し、自由記述のエラー本文や題の欄は ZIP に含めません。\n",
        created = environment.created_at,
        version = environment.app_version,
    )
}

/// ZIP の中身を作る（ファイルには書かない）。ZIP に入れた名前の一覧も返す。
pub fn build_bundle(input: &BundleInput<'_>) -> std::io::Result<(Vec<u8>, Vec<String>)> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut names = Vec::new();
    let mut add =
        |zip: &mut ZipWriter<Cursor<Vec<u8>>>, name: String, bytes: &[u8]| -> std::io::Result<()> {
            zip.start_file(name.as_str(), options)
                .map_err(std::io::Error::other)?;
            zip.write_all(bytes)?;
            names.push(name);
            Ok(())
        };
    add(
        &mut zip,
        README.into(),
        readme(input.environment).as_bytes(),
    )?;
    add(
        &mut zip,
        ENVIRONMENT.into(),
        &serde_json::to_vec_pretty(input.environment)?,
    )?;
    // 保存も提出も、ここを通る。許可対象のアプリ名・区分だけを残し、窓やタブの題・パスは入れない。
    add(
        &mut zip,
        MEETING_RECORD.into(),
        &serde_json::to_vec_pretty(&input.meeting_record.redacted())?,
    )?;
    for path in input.log_files {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        // 書いている途中のファイルでも、読めた分だけ入れる（読めなければ飛ばす）。
        // 原本は変えず、行ごとに新形式の検証または旧形式の安全欄抽出を行う。
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        add(
            &mut zip,
            format!("{LOG_DIR}/{name}"),
            &log_for_bundle(&bytes),
        )?;
    }
    let cursor = zip.finish().map_err(std::io::Error::other)?;
    Ok((cursor.into_inner(), names))
}

/// ZIP を `out` に保存する。ZIP に入れた名前の一覧を返す。
pub fn write_bundle(out: &Path, input: &BundleInput<'_>) -> std::io::Result<Vec<String>> {
    let (bytes, names) = build_bundle(input)?;
    std::fs::write(out, bytes)?;
    Ok(names)
}

/// ZIP に入れるログ。原本は変えない。
///
/// - 新形式（`v: 2`）の行は、既知イベントの定義済み欄だけを検証して残し、値数の上限（1,024）は再適用しない
/// - 旧形式（`v` なし）の行は、既知イベントの確認できた欄だけを取り出し、自由記述の理由や題の欄を除く
/// - 未知の版・未知イベント・JSON として読めない行（書き込み途中を含む）は ZIP に入れない
fn log_for_bundle(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        let (line, newline, next) = match rest.iter().position(|byte| *byte == b'\n') {
            Some(at) => (&rest[..at], true, &rest[at + 1..]),
            None => (rest, false, &[][..]),
        };
        rest = next;
        let Some(prepared) = prepare_log_line(line) else {
            continue;
        };
        out.extend_from_slice(&prepared);
        if newline {
            out.push(b'\n');
        }
    }
    out
}

/// 1 行を ZIP に入れる形にする。除外する行や読めない行は `None`。
fn prepare_log_line(line: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    if text.is_empty() {
        return Some(Vec::new());
    }
    if let Ok(v2) = serde_json::from_str::<BundleLineV2>(text) {
        let validated = validate_v2_line(v2)?;
        return serde_json::to_vec(&validated).ok();
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let legacy = extract_legacy_line(value)?;
    serde_json::to_vec(&legacy).ok()
}

/// OS の名前とバージョン（例: 「Windows 11 Pro 24H2 (build 26100.2314)」「Ubuntu 24.04.1 LTS」）。
pub fn os_description() -> String {
    #[cfg(windows)]
    {
        windows_version().unwrap_or_else(|| "Windows".to_string())
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                    .map(|name| name.trim_matches('"').to_string())
            })
            .unwrap_or_else(|| "Linux".to_string())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        std::env::consts::OS.to_string()
    }
}

/// Windows のビルド番号（例: 「26100.2314」）。Windows 以外と、ビルド番号を読めないときは `None`。
pub fn windows_build() -> Option<String> {
    #[cfg(windows)]
    {
        let key = windows_current_version()?;
        let build: String = key.get_value("CurrentBuild").ok()?;
        let ubr: u32 = key.get_value("UBR").unwrap_or(0);
        build_number(&build, ubr)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// ビルド番号の形にする。ビルド番号が空なら `None`（「.0」のような値を書かない）。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn build_number(build: &str, ubr: u32) -> Option<String> {
    let build = build.trim();
    (!build.is_empty()).then(|| format!("{build}.{ubr}"))
}

#[cfg(windows)]
fn windows_current_version() -> Option<winreg::RegKey> {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .ok()
}

#[cfg(windows)]
fn windows_version() -> Option<String> {
    let key = windows_current_version()?;
    let product: String = key
        .get_value("ProductName")
        .unwrap_or_else(|_| "Windows".into());
    let display: String = key.get_value("DisplayVersion").unwrap_or_default();
    let build: String = key.get_value("CurrentBuild").unwrap_or_default();
    let ubr: u32 = key.get_value("UBR").unwrap_or(0);
    // Windows 11 でも、ProductName は「Windows 10 …」のままのことがある（ビルド番号 22000 以上が 11）
    let product = if build.parse::<u32>().unwrap_or(0) >= 22_000 {
        product.replacen("Windows 10", "Windows 11", 1)
    } else {
        product
    };
    let display = if display.is_empty() {
        String::new()
    } else {
        format!(" {display}")
    };
    // ビルド番号を読めないときは、「(build .0)」のような値を書かない
    let build = build_number(&build, ubr)
        .map(|build| format!(" (build {build})"))
        .unwrap_or_default();
    Some(format!("{product}{display}{build}"))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;
    use crate::browser_signals::{
        BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView,
    };
    use crate::meeting_record::MeetingRecorder;
    use crate::meetings::{MicUser, Observation};

    // [LOG-026][LOG-073]
    #[test]
    fn extension_versions_survive_bundle_validation() {
        fn bundled_process(version: &str) -> Value {
            let line = serde_json::json!({
                "v": 2, "at": "2026-06-15T12:00:00.000Z", "level": "info",
                "source": "app", "event": "meeting.check",
                "fields": {"browser": {"processes": [{"helloVersion": version}]}}
            });
            let bytes = log_for_bundle(line.to_string().as_bytes());
            let bundled: Value = serde_json::from_slice(&bytes).unwrap();
            bundled["fields"]["browser"]["processes"][0].clone()
        }

        for len in std::iter::once(1).chain(33..=64) {
            let version = "1".repeat(len);
            assert_eq!(bundled_process(&version)["helloVersion"], version);
        }
        for invalid in [
            r"C:\Users\SampleUser\memo",
            "1 bad",
            &"1".repeat(65),
            "sk-test-abc",
        ] {
            let process = bundled_process(invalid);
            assert!(process.get("helloVersion").is_none(), "{process}");
        }
    }

    /// Windows のビルド番号を読めないとき（空のとき）は、空の文字列でなく「なし」にする。
    // [LOG-003]
    #[test]
    fn an_empty_windows_build_is_none() {
        assert_eq!(build_number("26100", 2314), Some("26100.2314".into()));
        assert_eq!(build_number("", 0), None);
        assert_eq!(build_number("  ", 5), None);
    }

    fn settings() -> Settings {
        Settings {
            my_name: "山田".into(),
            input_device_id: Some("{0.0.1.00000000}.{マイク (Realtek)}".into()),
            ..Settings::default()
        }
    }

    /// SafeSettings は既知外の言語・モデル名を "other" に置き換え、秘密・個人情報を入れない。
    // [LOG-069][SET-043]
    #[test]
    fn safe_settings_normalizes_unknown_language_and_models_to_other() {
        let raw = Settings {
            language: r"C:\Users\taro\lang".into(),
            transcription_model: "custom-model-secret".into(),
            claude_model: "sk-ant-custom-model".into(),
            companion: false,
            companion_model: "sk-ant-companion-model".into(),
            my_name: "山田 太郎".into(),
            input_device_id: Some("USB Mic (山田)".into()),
            ..Settings::default()
        };
        let safe = SafeSettings::new(&raw, None);
        assert_eq!(safe.language, "other");
        assert_eq!(safe.transcription_model, "other");
        assert_eq!(safe.claude_model, "other");
        assert!(!safe.companion);
        assert_eq!(safe.companion_model, "other");
        assert!(safe.my_name_set);
        assert!(safe.input_device_selected);

        let known = SafeSettings::new(&Settings::default(), None);
        assert_eq!(known.language, "ja");
        assert_eq!(known.transcription_model, "gpt-transcribe");
        assert_eq!(known.claude_model, "claude-opus-5-6");
        assert!(known.companion);
        assert_eq!(known.companion_model, "claude-haiku-5-5");
    }

    /// SafeSettings は、保存した一覧にあるモデル名を残し、手で入力した名前は "other" にする。
    // [LOG-014][LOG-069]
    #[test]
    fn safe_settings_keeps_names_that_are_in_the_saved_lists() {
        let db = Database::open_in_memory().unwrap();
        let list = crate::model_list::ModelList {
            provider: crate::secrets::Provider::Anthropic,
            base_url: None,
            models: vec![crate::model_list::ModelEntry {
                id: "claude-opus-9-9".into(),
                ..Default::default()
            }],
        };
        db.set_value(
            "model_list.anthropic",
            &serde_json::to_string(&list).unwrap(),
        )
        .unwrap();
        let settings = Settings {
            claude_model: "claude-opus-9-9".into(),
            companion_model: "claude-typed-by-hand".into(),
            ..Settings::default()
        };
        let safe = SafeSettings::new(&settings, None).with_model_names(&settings, &db);
        assert_eq!(safe.claude_model, "claude-opus-9-9");
        assert_eq!(safe.companion_model, "other");
    }

    /// README は、ZIP に入るものと入らないものを、確認の画面と同じ種類まで書く。
    // [LOG-071][SET-043]
    #[test]
    fn the_readme_names_every_kind_of_information() {
        let text = readme(&Environment {
            app_version: "0.5.19".into(),
            os: "Windows 11".into(),
            os_build: None,
            arch: "x86_64".into(),
            created_at: "2026-12-24T12:00:00+09:00".into(),
            verbose_until: None,
            settings: None,
        });
        for part in [
            "Windows のビルド番号、CPU の種類、ZIP を作った時刻、「詳しい記録を残す」の期限",
            "会議の相棒・相手の声の取り込み・会議の自動検出・Windows の起動時の起動・自動更新はオン・オフ",
            "会議のサイトのホスト名",
            "ノートごとの乱数の ID",
            "会議の相棒の判定・選択の成否と停止の理由",
            "更新のインストール",
            "録音と文字起こしの件数・時間・データの量",
            "モデルの一覧の取得の成否と件数",
            "画面のエラーと失敗した操作の分類",
            "拡張機能との接続の準備の失敗",
            "ログの提出の結果と提出の番号",
            "相棒のウィンドウの状態",
            "相棒が読んだブラウザの履歴とブックマークの件数",
            "ブラウザのプロセス ID と起動時刻",
            "マイクの許可の状態",
            "文字起こしの 1 件ごとの話者・時刻・文字数・捨てた理由",
            "URL のパスとクエリ",
            "文字起こしの「その他（OpenAI 互換）」で入力した URL・ホスト名・自由入力のモデル名",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    /// ZIP には、説明・環境の情報・会議の検出の記録・ログのファイルを入れる。
    /// 設定は秘密でないものだけで、API キーは設定済みかどうか、呼び名とマイクは決めてあるかどうかだけ。
    // [LOG-011][LOG-069][LOG-071][MTG-059][MTG-173]
    #[test]
    fn the_bundle_holds_logs_record_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        let log_a = dir.path().join("kiroscribe-20261126.log");
        let log_b = dir.path().join("kiroscribe-20261127.log");
        let v2_start = r#"{"v":2,"at":"2026-11-26T10:00:00.000+09:00","level":"info","source":"app","event":"app.started","fields":{"appVersion":"0.5.0","os":"Windows 11","osBuild":null,"arch":"x86_64","autostart":false}}"#;
        let v2_exit = r#"{"v":2,"at":"2026-11-27T10:00:00.000+09:00","level":"info","source":"app","event":"app.exit"}"#;
        std::fs::write(&log_a, format!("{v2_start}\n")).unwrap();
        std::fs::write(&log_b, format!("{v2_exit}\n")).unwrap();
        let keys = ApiKeyStatus {
            openai: true,
            openrouter: false,
            custom: false,
            anthropic: false,
            storage: String::new(),
        };
        let environment = Environment {
            app_version: "0.5.0".into(),
            os: os_description(),
            os_build: windows_build(),
            arch: std::env::consts::ARCH.into(),
            created_at: "2026-11-27T10:00:00+09:00".into(),
            verbose_until: None,
            settings: Some(SafeSettings::new(&settings(), Some(&keys))),
        };
        let mut recorder = MeetingRecorder::default();
        let meeting = Observation {
            mic_users: vec![MicUser {
                id: "chrome.exe".into(),
                in_use: true,
            }],
            browser: Some(BrowserView {
                processes: vec![BrowserProcessSnap {
                    exe: "chrome.exe".into(),
                    pid: 7,
                    started_at: "2026-11-29T00:00:00.000Z".into(),
                    ended: false,
                    hello_version: Some("0.5.0".into()),
                    tabs: vec![BrowserTabSnap {
                        tab_id: 3,
                        frames: vec![BrowserFrameSnap {
                            frame_id: 0,
                            host: "meet.google.com".into(),
                            mic_count: 1,
                            connection_count: 0,
                            notified_at_ms: 0,
                        }],
                    }],
                }],
            }),
            ..Observation::default()
        };
        recorder.record(0, &meeting, None);
        recorder.record(2_000, &meeting, None);
        recorder.record(192_000, &meeting, None);
        let record = recorder.export("0.5.0", None);
        let out = dir.path().join("debug.zip");
        let names = write_bundle(
            &out,
            &BundleInput {
                log_files: &[log_a, log_b, dir.path().join("消えたファイル.log")],
                environment: &environment,
                meeting_record: &record,
            },
        )
        .unwrap();
        assert_eq!(
            names,
            vec![
                "README.txt",
                "environment.json",
                "meeting-detection.json",
                "logs/kiroscribe-20261126.log",
                "logs/kiroscribe-20261127.log"
            ]
        );

        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut read = |name: &str| {
            let mut text = String::new();
            zip.by_name(name)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            text
        };
        let env: Value = serde_json::from_str(&read(ENVIRONMENT)).unwrap();
        assert_eq!(env["appVersion"], "0.5.0");
        assert_eq!(env["settings"]["openaiKeyConfigured"], true);
        assert_eq!(env["settings"]["anthropicKeyConfigured"], false);
        assert_eq!(env["settings"]["myNameSet"], true);
        assert_eq!(env["settings"]["inputDeviceSelected"], true);
        let env_text = env.to_string();
        assert!(
            !env_text.contains("山田") && !env_text.contains("Realtek"),
            "{env_text}"
        );
        let record: MeetingRecord = serde_json::from_str(&read(MEETING_RECORD)).unwrap();
        assert_eq!(
            record.format,
            crate::meeting_record::FORMAT,
            "回帰テストの材料と同じ形"
        );
        assert_eq!(record.entries.len(), 2);
        assert_eq!(record.entries[1].previous_at, Some(2_000));
        let stored = serde_json::to_string(&record).unwrap();
        assert!(!stored.contains("windowTitles"), "{stored}");
        assert!(stored.contains("meet.google.com"), "{stored}");
        assert_eq!(read("logs/kiroscribe-20261127.log"), format!("{v2_exit}\n"));
        let readme = read(README);
        assert!(
            readme.contains("API キー")
                && readme.contains("ローカルのパス")
                && readme.contains("旧版で記録されたログ"),
            "{readme}"
        );
    }

    /// 0.4.3 の meeting.check に残った窓やタブの題・未知イベント・未知欄・読めない行は ZIP に入れない。
    /// 新形式（v: 2）と旧形式（版なし）が混在したログも 1 行ごとに処理し、原本は変えない。
    // [LOG-073][SET-043][SEC-022][SEC-024]
    #[test]
    fn old_log_titles_and_unknown_events_stay_out_of_the_saved_and_submitted_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("kiroscribe-20261128.log");
        let old = r#"{"at":"2026-11-28T10:00:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"verdict":"noMeetingTab","why":"ブラウザはマイクを使っているが、会議のタブがない","browserTitles":["chrome.exe: yamada-title-sample"],"phase":"idle"}}"#;
        let current_v2 = r#"{"v":2,"at":"2026-11-28T10:01:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"verdict":"browserTab","browser":{"processes":[{"exe":"chrome.exe","pid":1,"startedAt":"2026-11-28T00:00:00.000Z","tabs":[{"tabId":1,"frames":[{"frameId":0,"host":"meet.google.com","micCount":1,"connectionCount":0,"notifiedAtMs":0}]}]}]}}}"#;
        let legacy_exit = r#"{"at":"2026-11-28T10:02:00.000+09:00","level":"info","source":"app","event":"app.exit","marker":"drop-unknown-top-level"}"#;
        let windows = r#"{"event":"meeting.check","fields":{"windowTitles":["window-title-sample"],"verdict":"noMicUse"}}"#;
        let unknown_event = r#"{"event":"unknown.custom","fields":{"tabTitles":["tab-title-sample"],"kept":"drop-unknown-event"}}"#;
        let partial =
            r#"{"event":"meeting.check","fields":{"browserTitles":["partial-title-sample""#;
        let original =
            format!("{old}\n{current_v2}\n{legacy_exit}\n{windows}\n{unknown_event}\n{partial}");
        std::fs::write(&log_path, &original).unwrap();
        let environment = Environment {
            app_version: "0.5.0".into(),
            os: "test".into(),
            os_build: None,
            arch: "x86_64".into(),
            created_at: "2026-11-29T12:00:00+09:00".into(),
            verbose_until: None,
            settings: None,
        };
        let record = MeetingRecorder::default().export("0.5.0", None);
        let input = BundleInput {
            log_files: std::slice::from_ref(&log_path),
            environment: &environment,
            meeting_record: &record,
        };
        // 提出は build_bundle のバイト列を送り、保存は write_bundle が同じバイト列を書く。
        let (submitted, _) = build_bundle(&input).unwrap();
        assert_eq!(
            std::fs::read(&log_path).unwrap(),
            original.as_bytes(),
            "原本は変えない"
        );
        let out = dir.path().join("debug.zip");
        write_bundle(&out, &input).unwrap();
        assert_eq!(
            std::fs::read(&log_path).unwrap(),
            original.as_bytes(),
            "保存のあとも原本は変えない"
        );
        assert_eq!(
            std::fs::read(&out).unwrap(),
            submitted,
            "保存と提出は同じ ZIP"
        );

        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut stored = String::new();
        for index in 0..zip.len() {
            let mut file = zip.by_index(index).unwrap();
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            stored.push_str(&text);
        }
        for marker in [
            "yamada-title-sample",
            "window-title-sample",
            "tab-title-sample",
            "partial-title-sample",
            "browserTitles",
            "windowTitles",
            "tabTitles",
            "drop-unknown-top-level",
            "drop-unknown-event",
            "unknown.custom",
        ] {
            assert!(
                !stored.contains(marker),
                "除外対象が ZIP に残っています: {stored}"
            );
        }
        let log = {
            let mut text = String::new();
            zip.by_name("logs/kiroscribe-20261128.log")
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            text
        };
        assert!(log.contains("\"verdict\":\"noMeetingTab\""), "{log}");
        assert!(log.contains("\"phase\":\"idle\""), "{log}");
        assert!(log.contains("\"v\":2"), "{log}");
        assert!(log.contains("meet.google.com"), "ホスト名は残す: {log}");
        assert!(log.contains("\"event\":\"app.exit\""), "{log}");
        assert!(log.contains("\"verdict\":\"noMicUse\""), "{log}");
    }

    /// 停止の理由は、ZIP の検証・旧形式抽出のあとも残る。
    // [LOG-073]
    #[test]
    fn a_stopping_reason_stays_in_the_bundle_when_titles_are_removed() {
        let note_id = "11111111-1111-4111-8111-111111111111";
        let with_title = format!(
            r#"{{"event":"recording.stopping","fields":{{"noteId":"{note_id}","auto":"googleMeet","elapsedMs":12000,"reason":"userMain","browserTitles":["secret-title"]}}}}"#
        );
        let kept = String::from_utf8(log_for_bundle(with_title.as_bytes())).unwrap();
        let value: Value = serde_json::from_str(kept.trim()).unwrap();
        assert_eq!(value["event"], "recording.stopping");
        assert_eq!(value["fields"]["reason"], "userMain");
        assert_eq!(value["fields"]["noteId"], note_id);
        assert_eq!(value["fields"]["elapsedMs"], 12000);
        assert!(value["fields"].get("browserTitles").is_none(), "{value}");
        assert!(!kept.contains("secret-title"), "{kept}");

        let plain = br#"{"event":"recording.stopping","fields":{"reason":"meetingEnded"}}"#;
        assert_eq!(log_for_bundle(plain), plain);
    }

    /// 旧版のログに残ったローカルパスや部分マスク済みの断片は
    /// 自由記述の欄ごと除外し、検証できた欄だけを取り出す。2 回通しても結果は変わらない。
    // [LOG-059][LOG-060][LOG-073][SEC-024]
    #[test]
    fn old_log_lines_with_raw_or_partial_masked_paths_omit_free_text_and_stay_idempotent() {
        let lines = [
            // 旧版の ui.command_failed（自由記述 message にパスを含む）
            r#"{"at":"2026-11-28T10:00:00.000+09:00","level":"error","source":"ui","event":"ui.command_failed","fields":{"command":"add_search_folder","message":"追加したフォルダ（D:\\顧客\\案件）と重なります。データベース（C:\\Users\\taro\\AppData\\kiroscribe.db）を開けませんでした"}}"#,
            // 部分マスクされた利用者名・ファイル名・フォルダ名が残った旧行
            r#"{"at":"2026-11-28T10:01:00.000+09:00","level":"error","source":"app","event":"app.start_failed","fields":{"reason":"C:\\Users\\<user>'brien\\Documents\\x を開けません"}}"#,
            r#"{"at":"2026-11-28T10:02:00.000+09:00","level":"error","source":"app","event":"ai.failed","fields":{"kind":"enhance","noteId":"11111111-1111-4111-8111-111111111111","ms":420,"reason":"D:\\<path> 見積書.xlsx）を開けません"}}"#,
            r#"{"at":"2026-11-28T10:03:00.000+09:00","level":"error","source":"app","event":"transcription.failed","fields":{"noteId":"11111111-1111-4111-8111-111111111111","ms":120,"bytes":8000,"reason":"D:\\<path> 商事 を開けません"}}"#,
            // 二重エスケープされたデバイス UNC パスや URL クエリを含む旧行
            r#"{"at":"2026-11-28T10:04:00.000+09:00","level":"error","source":"app","event":"update.download_failed","fields":{"current":"0.5.0","auto":true,"kind":"network","reason":"\\\\?\\UNC\\server\\share\\file https://dl.example.com/a?sig=secret"}}"#,
            // 旧版の meeting.check に未知アプリ名・Zoom サブドメインが残っている場合
            r#"{"at":"2026-11-28T10:05:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"micInUse":["corp-secret-tool.exe","zoom.exe"],"verdict":"desktopApp","browser":{"processes":[{"exe":"custom-browser.exe","pid":3,"startedAt":"2026-11-28T00:00:00.000Z","tabs":[{"tabId":1,"frames":[{"frameId":0,"host":"sakura-shoji.zoom.us","micCount":1,"connectionCount":0,"notifiedAtMs":10}]}]}]}}}"#,
            // 未知の版番号・壊れた JSON
            r#"{"v":99,"at":"2026-11-28T10:06:00.000+09:00","level":"info","source":"app","event":"app.exit"}"#,
            r#"{"event":"not-json"#,
        ]
        .join("\n");

        let bundled = String::from_utf8(log_for_bundle(lines.as_bytes())).unwrap();
        for forbidden in [
            "顧客",
            "案件",
            "taro",
            "kiroscribe.db",
            "'brien",
            "見積書",
            "商事",
            "server",
            "secret",
            "corp-secret-tool",
            "custom-browser",
            "sakura-shoji",
            "not-json",
            "\"v\":99",
            "?<query>",
        ] {
            assert!(
                !bundled.contains(forbidden),
                "旧行の危険な断片 {forbidden:?} が ZIP に残っています: {bundled}"
            );
        }

        // 確認できた安全な欄は残る。
        assert!(
            bundled.contains("\"command\":\"add_search_folder\""),
            "{bundled}"
        );
        assert!(bundled.contains("\"ms\":420"), "{bundled}");
        assert!(bundled.contains("\"bytes\":8000"), "{bundled}");
        assert!(bundled.contains("\"kind\":\"network\""), "{bundled}");
        assert!(bundled.contains("*.zoom.us"), "{bundled}");
        assert!(bundled.contains("\"other\""), "{bundled}");

        // 冪等性: ZIP 出力をもう一度通しても変わらない。
        let again = String::from_utf8(log_for_bundle(bundled.as_bytes())).unwrap();
        assert_eq!(again, bundled);
    }

    /// 新形式（v: 2）の行は、書いたときの欄の順（v・at・level・source・event・fields）のまま ZIP に入る。
    // [LOG-073]
    #[test]
    fn a_current_log_line_keeps_its_field_order_in_the_bundle() {
        let line = r#"{"v":2,"at":"2026-11-28T10:00:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"verdict":"noMicUse"}}"#;
        assert_eq!(log_for_bundle(line.as_bytes()), line.as_bytes());
    }

    /// 値の数が上限に近い新形式（v: 2）の行を ZIP に通しても、配列の要素の数は変わらない。
    // [LOG-073]
    #[test]
    fn a_line_near_the_value_cap_keeps_its_array_length_in_the_bundle() {
        for field_count in [1020usize, 1024] {
            // 書くときは fields だけを数える。fields オブジェクトと micInUse 配列で 2 個使うので、要素数は field_count - 2。
            let n = field_count - 2;
            let mut apps = Vec::with_capacity(n);
            apps.push(Value::String("slack.exe".into()));
            for _ in 1..n {
                apps.push(Value::String("zoom.exe".into()));
            }
            let line = serde_json::json!({
                "v": 2,
                "at": "2026-11-28T10:00:00.000+09:00",
                "level": "info",
                "source": "app",
                "event": "meeting.check",
                "fields": { "micInUse": apps },
            });
            let text = serde_json::to_string(&line).unwrap();
            let bundled = String::from_utf8(log_for_bundle(text.as_bytes())).unwrap();
            let parsed: Value = serde_json::from_str(bundled.trim()).unwrap();
            let kept = parsed["fields"]["micInUse"].as_array().unwrap();
            assert_eq!(kept.len(), n, "fields の値の数 {field_count}");
            assert_eq!(kept[0], "slack.exe");
            let again = String::from_utf8(log_for_bundle(bundled.as_bytes())).unwrap();
            assert_eq!(again, bundled);
        }
    }

    /// 録音前の確認と capture_only 会議・仕上げ中の保留に関する新形式（v: 2）のログ行は、
    /// 定義済みの欄だけを残して ZIP の検証を通り、未知の欄や不正な理由は除外される。
    // [LOG-044][LOG-045][LOG-046][LOG-047][LOG-073]
    #[test]
    fn capture_only_and_confirm_v2_events_survive_bundle_validation() {
        use crate::debug_log::{
            AutoRecordSkipReason, ConfirmIgnoreReason, ConfirmWithdrawReason, DebugLog,
            DeferCancelReason, LogEvent, LINE_VERSION,
        };
        use crate::meetings::MeetingApp;

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.record(LogEvent::MeetingStarted {
            app: MeetingApp::Discord,
            capture_only: true,
        });
        log.record(LogEvent::MeetingCaptureOnlyCleared {
            app: MeetingApp::Discord,
        });
        log.record(LogEvent::MeetingAutoRecordEnabled {
            current_meeting: Some(MeetingApp::Discord),
            capture_only: Some(true),
        });
        log.record(LogEvent::MeetingAutoRecordDeferred {
            app: MeetingApp::SlackHuddle,
        });
        log.record(LogEvent::MeetingAutoRecordDeferCancelled {
            app: MeetingApp::SlackHuddle,
            reason: DeferCancelReason::MeetingEnded,
        });
        log.record(LogEvent::MeetingAutoRecordConfirming {
            app: MeetingApp::Discord,
            request_id: 7,
        });
        log.record(LogEvent::MeetingAutoRecordConfirmWithdrawn {
            request_id: 7,
            reason: ConfirmWithdrawReason::MeetingEnded,
        });
        log.record(LogEvent::MeetingAutoRecordConfirmWithdrawn {
            request_id: 8,
            reason: ConfirmWithdrawReason::CaptureOnlyCleared,
        });
        log.record(LogEvent::MeetingAutoRecordConfirmWithdrawn {
            request_id: 9,
            reason: ConfirmWithdrawReason::Timeout,
        });
        log.record(LogEvent::MeetingAutoRecordConfirmIgnored {
            request_id: 7,
            reason: ConfirmIgnoreReason::StaleRequest,
        });
        log.record(LogEvent::MeetingAutoRecordSkipped {
            app: MeetingApp::Discord,
            reason: AutoRecordSkipReason::UserDeclined,
            diagnostic: None,
        });
        log.record(LogEvent::MeetingAutoRecordSkipped {
            app: MeetingApp::Teams,
            reason: AutoRecordSkipReason::AppQuit,
            diagnostic: None,
        });

        let raw = std::fs::read(&log.files()[0]).unwrap();
        let bundled = String::from_utf8(log_for_bundle(&raw)).unwrap();
        let parsed: Vec<Value> = bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parsed.len(), 12, "{bundled}");
        assert!(parsed.iter().all(|line| line["v"] == LINE_VERSION));
        assert_eq!(parsed[0]["event"], "meeting.started");
        assert_eq!(
            parsed[0]["fields"],
            serde_json::json!({ "app": "discord", "captureOnly": true })
        );
        assert_eq!(parsed[1]["event"], "meeting.capture_only_cleared");
        assert_eq!(parsed[1]["fields"], serde_json::json!({ "app": "discord" }));
        assert_eq!(parsed[2]["event"], "meeting.auto_record.enabled");
        assert_eq!(
            parsed[2]["fields"],
            serde_json::json!({ "currentMeeting": "discord", "captureOnly": true })
        );
        assert_eq!(parsed[3]["event"], "meeting.auto_record.deferred");
        assert_eq!(
            parsed[3]["fields"],
            serde_json::json!({ "app": "slackHuddle" })
        );
        assert_eq!(parsed[4]["event"], "meeting.auto_record.defer_cancelled");
        assert_eq!(
            parsed[4]["fields"],
            serde_json::json!({ "app": "slackHuddle", "reason": "meetingEnded" })
        );
        assert_eq!(parsed[5]["event"], "meeting.auto_record.confirming");
        assert_eq!(
            parsed[5]["fields"],
            serde_json::json!({ "app": "discord", "requestId": 7 })
        );
        assert_eq!(parsed[6]["event"], "meeting.auto_record.confirm_withdrawn");
        assert_eq!(
            parsed[6]["fields"],
            serde_json::json!({ "requestId": 7, "reason": "meetingEnded" })
        );
        assert_eq!(parsed[7]["event"], "meeting.auto_record.confirm_withdrawn");
        assert_eq!(
            parsed[7]["fields"],
            serde_json::json!({ "requestId": 8, "reason": "captureOnlyCleared" })
        );
        assert_eq!(parsed[8]["event"], "meeting.auto_record.confirm_withdrawn");
        assert_eq!(
            parsed[8]["fields"],
            serde_json::json!({ "requestId": 9, "reason": "timeout" })
        );
        assert_eq!(parsed[9]["event"], "meeting.auto_record.confirm_ignored");
        assert_eq!(
            parsed[9]["fields"],
            serde_json::json!({ "requestId": 7, "reason": "staleRequest" })
        );
        assert_eq!(parsed[10]["event"], "meeting.auto_record.skipped");
        assert_eq!(
            parsed[10]["fields"],
            serde_json::json!({ "app": "discord", "reason": "userDeclined" })
        );
        assert_eq!(parsed[11]["event"], "meeting.auto_record.skipped");
        assert_eq!(
            parsed[11]["fields"],
            serde_json::json!({ "app": "teams", "reason": "appQuit" })
        );

        let tampered = [
            r#"{"v":2,"at":"2026-12-06T12:00:00.000+09:00","level":"info","source":"app","event":"meeting.auto_record.confirm_withdrawn","fields":{"requestId":9,"reason":"windowClosed","detail":"C:\\Users\\taro\\secret.db"}}"#,
            r#"{"v":2,"at":"2026-12-06T12:00:01.000+09:00","level":"info","source":"app","event":"meeting.auto_record.confirm_ignored","fields":{"requestId":9,"reason":"freeTextReason"}}"#,
            r#"{"v":2,"at":"2026-12-06T12:00:02.000+09:00","level":"info","source":"app","event":"meeting.auto_record.skipped","fields":{"app":"discord","reason":"userDeclined","detail":"利用者が録音しないと答えた"}}"#,
            r#"{"v":2,"at":"2026-12-06T12:00:03.000+09:00","level":"info","source":"app","event":"meeting.auto_record.deferred","fields":{"app":"slackHuddle","detail":"C:\\Users\\taro\\title"}}"#,
            r#"{"v":2,"at":"2026-12-06T12:00:04.000+09:00","level":"info","source":"app","event":"meeting.auto_record.defer_cancelled","fields":{"app":"slackHuddle","reason":"freeTextCancel","extra":"secret"}}"#,
        ]
        .join("\n");
        let checked = String::from_utf8(log_for_bundle(tampered.as_bytes())).unwrap();
        assert!(
            !checked.contains("taro") && !checked.contains("secret.db"),
            "{checked}"
        );
        assert!(
            !checked.contains("freeTextReason")
                && !checked.contains("freeTextCancel")
                && !checked.contains("利用者が"),
            "{checked}"
        );
        let checked_lines: Vec<Value> = checked
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(checked_lines.len(), 5, "{checked}");
        assert_eq!(
            checked_lines[0]["fields"],
            serde_json::json!({ "requestId": 9, "reason": "windowClosed" })
        );
        assert_eq!(
            checked_lines[1]["fields"],
            serde_json::json!({ "requestId": 9 })
        );
        assert_eq!(
            checked_lines[2]["fields"],
            serde_json::json!({ "app": "discord", "reason": "userDeclined" })
        );
        assert_eq!(
            checked_lines[3]["fields"],
            serde_json::json!({ "app": "slackHuddle" })
        );
        assert_eq!(
            checked_lines[4]["fields"],
            serde_json::json!({ "app": "slackHuddle" })
        );
    }

    // [LOG-048][LOG-049][LOG-073]
    #[test]
    fn slack_fallback_reasons_survive_bundle_validation_and_replay() {
        use crate::meeting_record::{load_record, replay};
        use crate::slack_log::{SlackFallbackReason, SlackView};

        for reason in [
            SlackFallbackReason::NotFound,
            SlackFallbackReason::StartUnavailable,
        ] {
            let line = serde_json::json!({
                "v": 2, "at": "2026-12-06T12:00:03.000+09:00", "level": "info",
                "source": "app", "event": "meeting.slack.switched",
                "fields": {"mode": "microphone", "reason": reason.name()}
            });
            let cleaned: Value =
                serde_json::from_slice(&log_for_bundle(line.to_string().as_bytes())).unwrap();
            assert_eq!(cleaned["fields"], line["fields"]);

            let mut recorder = MeetingRecorder::default();
            recorder.record(
                0,
                &Observation {
                    slack: Some(SlackView::microphone(reason)),
                    ..Observation::default()
                },
                None,
            );
            let record = recorder.export("0.5.11", None).redacted();
            let loaded = load_record(&serde_json::to_string(&record).unwrap()).unwrap();
            assert_eq!(
                loaded.entries[0]
                    .signals
                    .slack
                    .as_ref()
                    .unwrap()
                    .reason
                    .as_deref(),
                Some(reason.name())
            );
            assert!(replay(&loaded).unwrap().is_empty());
        }
    }

    /// 切り替え先の種類だけを記録し、ZIP にも同じ値を残す。
    // [LOG-050][LOG-051][LOG-060][LOG-073][MTG-049][MTG-093]
    #[test]
    fn slack_log_switches_survive_zip_without_paths_or_user_names() {
        use crate::debug_log::{DebugLog, LogEvent};
        use crate::slack_log::{SlackProcess, SlackWatcher, SEARCH_INTERVAL_MS};
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("ExampleSlackUser");
        let local = profile.join("AppData").join("Local");
        let roaming = profile.join("AppData").join("Roaming");
        let slack_log = "Slack/logs/default/webapp-console.log";
        let packaged = |family| {
            local
                .join("Packages")
                .join(family)
                .join("LocalCache/Roaming")
                .join(slack_log)
        };
        let regular = roaming.join(slack_log);
        let store = packaged("91750D7E.Slack_abcd012345678");
        let msix = packaged("com.tinyspeck.slackdesktop_fedc765432109");
        let write_log = |path: &Path, seconds| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "info: ready\n").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        };

        let mut slack = SlackWatcher::with_roots(local, roaming);
        let log = DebugLog::open(dir.path()).unwrap();
        write_log(&regular, 1);
        assert_eq!(
            slack
                .poll_with_processes(0, false, &[], false)
                .switched_log_location,
            None
        );
        // 判定の様子に出すログの場所が変わった回に記録する。
        let exes = [
            r"C:\Program Files\WindowsApps\91750D7E.Slack_5.0.0.0_x64__abcd012345678\app\Slack.exe",
            r"C:\Program Files\WindowsApps\com.tinyspeck.slackdesktop_5.0.0.0_x64__fedc765432109\app\Slack.exe",
            r"C:\Program Files\Slack\slack.exe",
        ];
        for (index, path) in [&store, &msix, &regular].into_iter().enumerate() {
            write_log(path, index as u64 + 2);
            std::fs::write(
                path,
                "[11/28/26, 13:00:00:000] [HUDDLES] huddleState STARTED,\n\
                 [11/28/26, 13:00:01:000] [HUDDLES] sh_room_join,\n",
            )
            .unwrap();
            let now_ms = (index as i64 + 1) * SEARCH_INTERVAL_MS;
            let running = [SlackProcess::from_image_path(Some(exes[index]), Some(0))];
            let update = slack.poll_with_processes(now_ms, false, &running, false);
            log.record(LogEvent::MeetingSlackLogSwitched {
                location: update.switched_log_location.unwrap(),
            });
        }

        let log_files = log.files();
        let raw = std::fs::read_to_string(&log_files[0]).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        for (line, location) in lines.iter().zip(["store", "msix", "regular"]) {
            assert_eq!(line["event"], "meeting.slack.log_switched");
            assert_eq!(line["fields"], serde_json::json!({"location": location}));
        }
        assert!(!raw.contains("ExampleSlackUser"));

        let environment = Environment {
            app_version: "0.5.11".into(),
            os: "test".into(),
            os_build: None,
            arch: "x86_64".into(),
            created_at: "2025-04-17T20:08:30+09:00".into(),
            verbose_until: None,
            settings: None,
        };
        let (zip_bytes, names) = build_bundle(&BundleInput {
            log_files: &log_files,
            environment: &environment,
            meeting_record: &MeetingRecorder::default().export("0.5.11", None),
        })
        .unwrap();
        let log_entry = names.iter().find(|name| name.starts_with("logs/")).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut zipped = String::new();
        archive
            .by_name(log_entry)
            .unwrap()
            .read_to_string(&mut zipped)
            .unwrap();
        assert_eq!(raw, zipped);

        let mut modified = lines[0].clone();
        modified["fields"]["path"] = serde_json::json!(store);
        modified["fields"]["userName"] = serde_json::json!("ExampleSlackUser");
        let cleaned: Value =
            serde_json::from_slice(&log_for_bundle(modified.to_string().as_bytes())).unwrap();
        assert_eq!(cleaned, lines[0]);
        modified["fields"]["location"] = serde_json::json!(profile);
        let cleaned: Value =
            serde_json::from_slice(&log_for_bundle(modified.to_string().as_bytes())).unwrap();
        assert!(cleaned.get("fields").is_none());
    }

    /// インストール先の `.exe` で終わる ASCII 名とストアアプリのパッケージ名は、デバッグ用ログ（v: 2）と
    /// ZIP（logs/*.log・meeting-detection.json）の両方に残り、フルパス・利用者名・対象外のアプリ名は残らない。
    /// v: 2 の micStore で利用者フォルダに書かれた未知アプリ名や、旧版の未知アプリ名は ZIP で `other` になる。
    // [LOG-025][LOG-029][LOG-034][LOG-037][LOG-060][LOG-073][MTG-155][MTG-160][MTG-172]
    #[test]
    fn installed_app_names_survive_v2_log_and_bundle_without_leaking_user_paths() {
        use crate::debug_log::{DebugLog, LogEvent, MeetingCheckFields};
        use crate::meetings::{diagnose, CaptureSignal, PhaseName};
        use crate::mic_store::{capture_report, CaptureSample, MicChanges, MicEntry, MicStore};

        let store = MicStore {
            opened: true,
            entries: vec![
                MicEntry {
                    id: r"C:\Program Files\NewMeet\NewMeet.exe".into(),
                    last_start: 100,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: r"C:#Program Files (x86)#TeamsNext#teams-next.exe".into(),
                    last_start: 110,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g".into(),
                    last_start: 120,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: "DevSample.MeetApp_9x8y7z6w5v4u3".into(),
                    last_start: 125,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: r"D:\Program Files\Vendor\second-drive.exe".into(),
                    last_start: 126,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: r"C:\WindowsApps\x\root-winapps.exe".into(),
                    last_start: 127,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: r"C:\Users\山田 太郎\Tools\secret-tool.exe".into(),
                    last_start: 130,
                    last_stop: Some(0),
                },
                MicEntry {
                    id: r"C:\Program Files\Vendor\会議 アプリ.exe".into(),
                    last_start: 140,
                    last_stop: Some(0),
                },
            ],
        };
        let mut changes = MicChanges::default();
        changes.observe(&MicStore {
            opened: true,
            entries: vec![],
        });
        changes.observe(&store);
        let (changed_total, changed) = changes.changed_entries(&store);

        let samples = vec![
            CaptureSample {
                process: r"C:\Program Files\WindowsApps\Vendor.NewMeet_1.0.0.0_x64__8wekyb3d8bbwe\app\WinMeet.exe".into(),
                pid: Some(41),
                state: 1,
            },
            CaptureSample {
                process: r"C:\Users\山田 太郎\Tools\secret-capture.exe".into(),
                pid: Some(42),
                state: 1,
            },
            CaptureSample {
                process: r"D:\Program Files\Vendor\second-drive-capture.exe".into(),
                pid: Some(43),
                state: 1,
            },
            CaptureSample {
                process: r"C:\WindowsApps\x\root-winapps-capture.exe".into(),
                pid: Some(44),
                state: 1,
            },
        ];
        let capture = capture_report(&samples, false, false);
        let obs = Observation {
            mic_users: store
                .entries
                .iter()
                .map(|entry| MicUser {
                    id: entry.id.clone(),
                    in_use: entry.in_use(),
                })
                .collect(),
            capture: Some(CaptureSignal::from_samples(&samples, false)),
            ..Observation::default()
        };
        let diag = diagnose(&obs, None);
        let payload = MeetingCheckFields {
            mic_in_use: diag.mic_in_use,
            verdict: diag.verdict,
            app: diag.app,
            phase: PhaseName::Idle,
            phase_app: None,
            confirming_ms: None,
            store: Some(&store),
            now_ms: None,
            changed_mics: &changed,
            changed_total,
            consent: None,
            capture: Some(&capture),
            browser: None,
            slack: None,
            changed: true,
        }
        .prepare();

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.record(LogEvent::MeetingCheck(payload));
        let log_path = log.files()[0].clone();

        let mut recorder = MeetingRecorder::default();
        recorder.record_with_store(1_000, &obs, None, Some(&store));
        let record = recorder.export("0.5.7", Some(r"C:\Program Files\Kiroscribe\kiroscribe.exe"));
        let environment = Environment {
            app_version: "0.5.7".into(),
            os: "test".into(),
            os_build: None,
            arch: "x86_64".into(),
            created_at: "2026-12-06T12:00:00+09:00".into(),
            verbose_until: None,
            settings: None,
        };
        let (zip_bytes, names) = build_bundle(&BundleInput {
            log_files: std::slice::from_ref(&log_path),
            environment: &environment,
            meeting_record: &record,
        })
        .unwrap();

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let log_entry_name = names
            .iter()
            .find(|name| name.starts_with(&format!("{LOG_DIR}/")))
            .unwrap();
        let mut zipped_log = String::new();
        archive
            .by_name(log_entry_name)
            .unwrap()
            .read_to_string(&mut zipped_log)
            .unwrap();
        let mut record_text = String::new();
        archive
            .by_name(MEETING_RECORD)
            .unwrap()
            .read_to_string(&mut record_text)
            .unwrap();
        let mut readme_text = String::new();
        archive
            .by_name(README)
            .unwrap()
            .read_to_string(&mut readme_text)
            .unwrap();

        // README にアプリ名の範囲と logs/ の記載がある
        assert!(
            readme_text.contains("Windows の既定の Program Files・Program Files (x86)（通常は C: ドライブ）と、その中の WindowsApps 配下のアプリ")
                && readme_text.contains("publisher")
                && readme_text.contains("update.exe")
                && readme_text.contains("logs/: アプリの動き（起動と終了、更新の確認、会議の検出の判断〔下の範囲のアプリ名を含む〕"),
            "{readme_text}"
        );

        let line: Value = serde_json::from_str(zipped_log.lines().next().unwrap()).unwrap();
        assert_eq!(
            line["fields"]["micInUse"],
            serde_json::json!([
                "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
                "devsample.meetapp_publisher",
                "newmeet.exe",
                "other",
                "teams-next.exe",
            ])
        );
        let changed_names: Vec<&str> = line["fields"]["micStore"]["changed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            changed_names,
            vec![
                "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
                "devsample.meetapp_publisher",
                "newmeet.exe",
                "other",
                "other",
                "other",
                "other",
                "teams-next.exe",
            ]
        );
        let session_names: Vec<&str> = line["fields"]["captureSessions"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect();
        assert_eq!(session_names, vec!["other", "winmeet.exe"]);

        let stored: Value = serde_json::from_str(&record_text).unwrap();
        let record_users: Vec<&str> = stored["entries"][0]["signals"]["microphone"]["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["app"].as_str().unwrap())
            .collect();
        // 再生に使う会議記録では、マイクを使用したアプリの観測順を保つ。
        assert_eq!(
            record_users,
            vec![
                "newmeet.exe",
                "teams-next.exe",
                "com.tinyspeck.slackdesktopbeta_8yrtsj140pw4g",
                "devsample.meetapp_publisher",
                "other",
                "other",
                "other",
                "other",
            ]
        );
        let record_sessions: Vec<&str> = stored["entries"][0]["signals"]["captureSessions"]
            ["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(record_sessions, vec!["other", "winmeet.exe"]);

        // フルパス・利用者名・対象外アプリ名・自己署名 MSIX の発行元 ID はログにも meeting-detection.json にも入らない
        let combined = format!("{zipped_log}\n{record_text}");
        for forbidden in [
            "山田",
            "secret-tool",
            "secret-capture",
            "second-drive",
            "root-winapps",
            "9x8y7z6w5v4u3",
            "会議 アプリ",
            "Program Files",
            "WindowsApps",
            r"C:\",
            "C:#",
        ] {
            assert!(
                !combined.contains(forbidden),
                "{forbidden} が残っています: {combined}"
            );
        }

        // 冪等性と、改ざんされた v: 2 行（UserFolder に未知アプリ名・フルパス混入・自己署名の発行元 ID）の除外
        assert_eq!(
            String::from_utf8(log_for_bundle(zipped_log.as_bytes())).unwrap(),
            zipped_log
        );
        let tampered_v2 = r#"{"v":2,"at":"2026-12-06T12:00:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"micInUse":["C:\\Users\\taro\\secret.exe","日本語.exe","newmeet.exe","DevSample.MeetApp_9x8y7z6w5v4u3"],"micStore":{"opened":true,"total":3,"entryCount":0,"changed":[{"name":"secret-user-app.exe","location":"UserFolder","start":"1","stop":"0"},{"name":"ok-app.exe","location":"ProgramFiles","start":"2","stop":"0"},{"name":"DevSample.MeetApp_9x8y7z6w5v4u3","location":"package","start":"3","stop":"0"}]},"captureSessions":{"opened":true,"total":1,"sessions":[{"name":"C:\\Users\\taro\\secret.exe","state":"active","count":1}]}}}"#;
        let sanitized_v2 = String::from_utf8(log_for_bundle(tampered_v2.as_bytes())).unwrap();
        let parsed: Value = serde_json::from_str(sanitized_v2.trim()).unwrap();
        assert_eq!(
            parsed["fields"]["micInUse"],
            serde_json::json!([
                "other",
                "other",
                "newmeet.exe",
                "devsample.meetapp_publisher"
            ])
        );
        assert_eq!(parsed["fields"]["micStore"]["changed"][0]["name"], "other");
        assert_eq!(
            parsed["fields"]["micStore"]["changed"][1]["name"],
            "ok-app.exe"
        );
        assert_eq!(
            parsed["fields"]["micStore"]["changed"][2]["name"],
            "devsample.meetapp_publisher"
        );
        assert_eq!(
            parsed["fields"]["captureSessions"]["sessions"][0]["name"],
            "other"
        );
        assert!(
            !sanitized_v2.contains("taro")
                && !sanitized_v2.contains("secret-user-app")
                && !sanitized_v2.contains("9x8y7z6w5v4u3")
                && !sanitized_v2.contains("日本語"),
            "{sanitized_v2}"
        );
    }

    /// 録音の操作欄にパスが入った行は、その欄を捨て、番号は残す。正しい操作名はそのまま残す。
    // [LOG-053][LOG-060][LOG-073]
    #[test]
    fn an_audio_op_that_is_a_path_is_dropped() {
        let tampered = concat!(
            r#"{"v":2,"at":"2026-12-06T12:00:00.000+09:00","level":"error","source":"app","event":"recording.error","fields":{"noteId":"invalid","kind":"micLost","cause":"audio","audioOp":"C:\\Users\\taro\\mic","osError":5}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-06T12:00:01.000+09:00","level":"error","source":"app","event":"recording.start_failed","fields":{"noteId":"invalid","op":"loadNote","kind":"audio","audioOp":"openMic","osError":5}}"#,
            "\n",
        );
        let bundled = String::from_utf8(log_for_bundle(tampered.as_bytes())).unwrap();
        assert!(!bundled.contains("taro"), "{bundled}");
        assert!(!bundled.contains("Users"), "{bundled}");
        let lines: Vec<serde_json::Value> = bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines[0]["fields"].get("audioOp").is_none(), "{bundled}");
        assert_eq!(lines[0]["fields"]["osError"], 5);
        assert_eq!(lines[1]["fields"]["audioOp"], "openMic");
        assert_eq!(lines[1]["fields"]["osError"], 5);
    }

    /// cpal の種類欄にパスや自由な文が入った行は、その欄を捨てる。固定の種類はそのまま残す。
    // [LOG-053][LOG-060][LOG-073]
    #[test]
    fn an_audio_error_kind_that_is_not_an_enum_is_dropped() {
        let tampered = concat!(
            r#"{"v":2,"at":"2026-12-06T12:00:00.000+09:00","level":"error","source":"app","event":"recording.error","fields":{"noteId":"invalid","kind":"micLost","cause":"audio","audioErrorKind":"C:\\Users\\taro\\mic","osError":-2004287478}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-06T12:00:01.000+09:00","level":"error","source":"app","event":"recording.start_failed","fields":{"noteId":"invalid","op":"startSession","kind":"audio","audioOp":"openMic","audioErrorKind":"deviceBusy","osError":-2004287478}}"#,
            "\n",
        );
        let bundled = String::from_utf8(log_for_bundle(tampered.as_bytes())).unwrap();
        assert!(!bundled.contains("taro"), "{bundled}");
        assert!(!bundled.contains("Users"), "{bundled}");
        let lines: Vec<serde_json::Value> = bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            lines[0]["fields"].get("audioErrorKind").is_none(),
            "{bundled}"
        );
        assert_eq!(lines[0]["fields"]["osError"], -2004287478);
        assert_eq!(lines[1]["fields"]["audioErrorKind"], "deviceBusy");
        assert_eq!(lines[1]["fields"]["osError"], -2004287478);
    }

    /// ストリーム作り直しの種類欄にパスが入った行は、その欄を捨てる。固定の種類と番号は残す。
    // [LOG-052][LOG-060][LOG-073]
    #[test]
    fn a_stream_rebuild_kind_that_is_not_an_enum_is_dropped() {
        let tampered = concat!(
            r#"{"v":2,"at":"2026-12-06T12:00:00.000+09:00","level":"error","source":"app","event":"recording.stream_rebuilt","fields":{"noteId":"invalid","speaker":"me","reason":"streamError","ok":false,"audioErrorKind":"C:\\Users\\taro\\mic","osError":-2004287478}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-06T12:00:01.000+09:00","level":"info","source":"app","event":"recording.stream_rebuilt","fields":{"noteId":"invalid","speaker":"them","reason":"defaultDeviceChanged","ok":true,"audioErrorKind":"deviceBusy","osError":-2004287478}}"#,
            "\n",
        );
        let bundled = String::from_utf8(log_for_bundle(tampered.as_bytes())).unwrap();
        assert!(!bundled.contains("taro"), "{bundled}");
        assert!(!bundled.contains("Users"), "{bundled}");
        let lines: Vec<serde_json::Value> = bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            lines[0]["fields"].get("audioErrorKind").is_none(),
            "{bundled}"
        );
        assert_eq!(lines[0]["fields"]["osError"], -2004287478);
        assert_eq!(lines[0]["fields"]["reason"], "streamError");
        assert_eq!(lines[1]["fields"]["audioErrorKind"], "deviceBusy");
        assert_eq!(lines[1]["fields"]["osError"], -2004287478);
    }

    /// ライフサイクル関連イベント（終了理由・セッション終了・パニック・前回終了欠落）の ZIP 検証と README の説明を確かめる。
    // [LOG-072][LOG-073][LOG-081][LOG-083]
    #[test]
    fn bundle_validates_lifecycle_events_and_documents_panic_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("kiroscribe-20261210.log");
        let raw = concat!(
            r#"{"v":2,"at":"2026-12-10T15:00:00.000+09:00","level":"info","source":"app","event":"app.session_ending","fields":{"phase":"query","kind":"shutdown","logoff":false,"closeApp":false,"critical":false,"extra":"drop"}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-10T15:00:01.000+09:00","level":"error","source":"app","event":"app.panic","fields":{"origin":"app","file":"C:\\Users\\alice\\.cargo\\panic.rs","line":99,"col":4,"thread":"tokioWorker","activeWork":["enhance"],"message":"secret sk-ant-999999"}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-10T15:00:02.000+09:00","level":"error","source":"app","event":"app.previous_exit_missing","fields":{"prevStartedAt":"2026-12-10T07:43:00.000+09:00","lastEvent":"ai.started","lastEventAt":"2026-12-10T15:00:01.000+09:00","activeWork":["enhance"],"osRebooted":false,"hadPanic":true,"hadSessionEnding":false,"noteTitle":"極秘"}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-10T15:00:03.000+09:00","level":"error","source":"app","event":"app.previous_exit_missing","fields":{"osRebooted":null,"hadPanic":false}}"#,
            "\n",
            r#"{"v":2,"at":"2026-12-10T15:00:04.000+09:00","level":"info","source":"app","event":"app.exit","fields":{"reason":"trayQuit"}}"#,
            "\n",
        );
        std::fs::write(&log_path, raw).unwrap();

        let environment = Environment {
            app_version: "0.5.9".into(),
            os: "Windows 11".into(),
            os_build: Some("26100.1".into()),
            arch: "x86_64".into(),
            created_at: "2026-12-10T15:10:00+09:00".into(),
            verbose_until: None,
            settings: Some(SafeSettings::new(&settings(), None)),
        };
        let record = MeetingRecorder::default().export("0.5.9", None);
        let (bytes, _) = build_bundle(&BundleInput {
            log_files: &[log_path],
            environment: &environment,
            meeting_record: &record,
        })
        .unwrap();

        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut readme_text = String::new();
        archive
            .by_name(README)
            .unwrap()
            .read_to_string(&mut readme_text)
            .unwrap();
        assert!(
            readme_text.contains("パニックのメッセージ")
                && readme_text.contains("終了理由")
                && readme_text.contains("Windows のセッション終了通知")
                && readme_text.contains("前回終了記録の欠落")
                && readme_text
                    .contains("パニック時のアプリ内ソース位置・スレッド区分・進行中の処理区分"),
            "{readme_text}"
        );

        let mut bundled = String::new();
        archive
            .by_name("logs/kiroscribe-20261210.log")
            .unwrap()
            .read_to_string(&mut bundled)
            .unwrap();
        for forbidden in ["alice", "sk-ant-", "secret", "極秘"] {
            assert!(!bundled.contains(forbidden), "{forbidden}: {bundled}");
        }
        let lines: Vec<Value> = bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 5, "{bundled}");
        assert_eq!(lines[0]["event"], "app.session_ending");
        assert!(lines[0]["fields"].get("extra").is_none());
        assert_eq!(lines[1]["event"], "app.panic");
        assert_eq!(lines[1]["fields"]["origin"], "external");
        assert!(lines[1]["fields"].get("file").is_none());
        assert!(lines[1]["fields"].get("message").is_none());
        assert_eq!(lines[2]["event"], "app.previous_exit_missing");
        assert_eq!(lines[2]["fields"]["lastEvent"], "ai.started");
        assert_eq!(lines[2]["fields"]["osRebooted"], false);
        assert_eq!(lines[3]["event"], "app.previous_exit_missing");
        assert_eq!(lines[3]["fields"].get("osRebooted"), None);
        assert_eq!(lines[3]["fields"]["hadPanic"], false);
        assert_eq!(lines[4]["event"], "app.exit");
        assert_eq!(lines[4]["fields"]["reason"], "trayQuit");
    }

    /// `transcription.result` の `dropped` は、保存した場合（`null`）と `TranscriptDrop` の全種別について
    /// 記録から ZIP 出力まで同じ値で保持され、許可外の値や未定義の欄は除外される。
    // [LOG-010][LOG-073]
    #[test]
    fn transcription_result_dropped_survives_bundle_and_rejects_disallowed_values() {
        use crate::debug_log::{DebugLog, LogEvent, SafeNoteId, LINE_VERSION, VERBOSE_MS};
        use crate::transcribe::TranscriptDrop;
        use crate::transcript::Speaker;

        fn expected_drop_str(reason: TranscriptDrop) -> &'static str {
            match reason {
                TranscriptDrop::Empty => "empty",
                TranscriptDrop::Symbols => "symbols",
                TranscriptDrop::Hallucination => "hallucination",
                TranscriptDrop::UnexpectedScript => "unexpectedScript",
                TranscriptDrop::RepeatedShort => "repeatedShort",
            }
        }

        let cases: Vec<(Option<TranscriptDrop>, Value)> = std::iter::once((None, Value::Null))
            .chain(TranscriptDrop::ALL.into_iter().map(|reason| {
                let expected = expected_drop_str(reason);
                assert_eq!(reason.as_str(), expected);
                (Some(reason), Value::String(expected.to_string()))
            }))
            .collect();

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:00:00+09:00").unwrap();
        log.set_verbose_until(Some(at.timestamp_millis() + VERBOSE_MS));
        let note_id = "11111111-1111-4111-8111-111111111111";

        for (index, (dropped, _)) in cases.iter().enumerate() {
            let offset_ms = (index as i64) * 1_000;
            log.record_at(
                at + chrono::Duration::seconds(index as i64),
                LogEvent::TranscriptionResult {
                    note_id: SafeNoteId::from_raw(note_id),
                    speaker: Speaker::Me,
                    started_at: 10_000 + offset_ms,
                    ended_at: 11_500 + offset_ms,
                    chars: index,
                    prompt_chars: 12,
                    dropped: *dropped,
                },
            );
        }

        let log_path = log.files()[0].clone();
        let raw_text = std::fs::read_to_string(&log_path).unwrap();
        let raw_lines: Vec<Value> = raw_text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(raw_lines.len(), cases.len(), "{raw_text}");
        for (line, (_, expected)) in raw_lines.iter().zip(&cases) {
            assert_eq!(line["v"], LINE_VERSION);
            assert_eq!(line["event"], "transcription.result");
            assert_eq!(line["fields"].get("dropped"), Some(expected), "{line}");
        }

        let environment = Environment {
            app_version: "0.5.10".into(),
            os: "test".into(),
            os_build: None,
            arch: "x86_64".into(),
            created_at: "2026-12-01T10:10:00+09:00".into(),
            verbose_until: None,
            settings: None,
        };
        let record = MeetingRecorder::default().export("0.5.10", None);
        let (zip_bytes, names) = build_bundle(&BundleInput {
            log_files: std::slice::from_ref(&log_path),
            environment: &environment,
            meeting_record: &record,
        })
        .unwrap();

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let log_entry = names
            .iter()
            .find(|name| name.starts_with(&format!("{LOG_DIR}/")))
            .unwrap();
        let mut zipped = String::new();
        archive
            .by_name(log_entry)
            .unwrap()
            .read_to_string(&mut zipped)
            .unwrap();
        let zipped_lines: Vec<Value> = zipped
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(zipped_lines.len(), cases.len(), "{zipped}");
        for ((zipped_line, raw_line), (_, expected)) in
            zipped_lines.iter().zip(&raw_lines).zip(&cases)
        {
            assert_eq!(zipped_line["v"], LINE_VERSION);
            assert_eq!(zipped_line["event"], "transcription.result");
            assert_eq!(
                zipped_line["fields"].get("dropped"),
                Some(expected),
                "ZIP 出力で dropped が失われました: {zipped_line}"
            );
            assert_eq!(
                zipped_line["fields"], raw_line["fields"],
                "記録値と ZIP 出力の fields が一致しません"
            );
        }
        assert_eq!(
            String::from_utf8(log_for_bundle(zipped.as_bytes())).unwrap(),
            zipped
        );

        // 旧形式（版なし）の行でも全種別と null が保持される
        let legacy_lines: String = cases
            .iter()
            .map(|(_, expected)| {
                serde_json::json!({
                    "at": "2026-12-01T10:00:00.000+09:00",
                    "level": "detail",
                    "source": "app",
                    "event": "transcription.result",
                    "fields": {
                        "noteId": note_id,
                        "speaker": "them",
                        "startedAt": 1000,
                        "endedAt": 2000,
                        "chars": 5,
                        "promptChars": 0,
                        "dropped": expected,
                    }
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let legacy_bundled = String::from_utf8(log_for_bundle(legacy_lines.as_bytes())).unwrap();
        let legacy_parsed: Vec<Value> = legacy_bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(legacy_parsed.len(), cases.len(), "{legacy_bundled}");
        for (line, (_, expected)) in legacy_parsed.iter().zip(&cases) {
            assert_eq!(line["fields"].get("dropped"), Some(expected), "{line}");
        }

        // 許可されていない値と未定義の欄は取り除かれ、他の正常な欄は残る
        let disallowed: [Value; 8] = [
            serde_json::json!("punctuation"),
            serde_json::json!("repeat"),
            serde_json::json!("unknownReason"),
            serde_json::json!(r"C:\Users\example\secret"),
            serde_json::json!("sk-test-secret-123456"),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!(["empty"]),
        ];
        let tampered: String = disallowed
            .iter()
            .map(|bad| {
                serde_json::json!({
                    "v": LINE_VERSION,
                    "at": "2026-12-01T10:00:00.000+09:00",
                    "level": "detail",
                    "source": "app",
                    "event": "transcription.result",
                    "fields": {
                        "noteId": note_id,
                        "speaker": "me",
                        "startedAt": 1000,
                        "endedAt": 2000,
                        "chars": 8,
                        "promptChars": 4,
                        "dropped": bad,
                        "text": "発言の本文",
                        "prompt": "直前の発話",
                    }
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let sanitized = String::from_utf8(log_for_bundle(tampered.as_bytes())).unwrap();
        for forbidden in [
            "punctuation",
            "repeat",
            "unknownReason",
            "example",
            "sk-test-secret",
            "発言の本文",
            "直前の発話",
        ] {
            assert!(
                !sanitized.contains(forbidden),
                "許可外の値 {forbidden:?} が ZIP 出力に残っています: {sanitized}"
            );
        }
        let sanitized_lines: Vec<Value> = sanitized
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(sanitized_lines.len(), disallowed.len(), "{sanitized}");
        for line in &sanitized_lines {
            assert!(line["fields"].get("dropped").is_none(), "{line}");
            assert!(line["fields"].get("text").is_none(), "{line}");
            assert!(line["fields"].get("prompt").is_none(), "{line}");
            assert_eq!(line["fields"]["noteId"], note_id);
            assert_eq!(line["fields"]["speaker"], "me");
            assert_eq!(line["fields"]["startedAt"], 1000);
            assert_eq!(line["fields"]["endedAt"], 2000);
            assert_eq!(line["fields"]["chars"], 8);
            assert_eq!(line["fields"]["promptChars"], 4);
        }

        // 旧形式（版なし）の行でも許可外の値は取り除かれる
        let legacy_tampered = serde_json::json!({
            "at": "2026-12-01T10:00:00.000+09:00",
            "level": "detail",
            "source": "app",
            "event": "transcription.result",
            "fields": {
                "noteId": note_id,
                "speaker": "them",
                "startedAt": 1000,
                "endedAt": 2000,
                "chars": 3,
                "promptChars": 0,
                "dropped": "punctuation",
                "text": "発言の本文",
            }
        })
        .to_string();
        let legacy_sanitized =
            String::from_utf8(log_for_bundle(legacy_tampered.as_bytes())).unwrap();
        let legacy_line: Value = serde_json::from_str(legacy_sanitized.trim()).unwrap();
        assert!(
            legacy_line["fields"].get("dropped").is_none(),
            "{legacy_line}"
        );
        assert!(legacy_line["fields"].get("text").is_none(), "{legacy_line}");
        assert_eq!(legacy_line["fields"]["speaker"], "them");
    }

    /// 文字起こしの再試行・回復・停止時統計の行は ZIP の検証を通過し、未知欄や本文は除外される。
    // [LOG-007][LOG-009][LOG-056][LOG-073]
    #[test]
    fn transcription_retry_and_recovery_events_survive_bundle_validation() {
        use crate::debug_log::{DebugLog, LogEvent, SafeNoteId, LINE_VERSION};
        use crate::error::{ErrorDiagnostic, ErrorKind, ServiceName};

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let note_id = SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111");
        log.record(LogEvent::TranscriptionFailed {
            note_id: note_id.clone(),
            ms: 120,
            bytes: 8000,
            attempt: 1,
            max_attempts: 4,
            will_retry: true,
            diagnostic: ErrorDiagnostic {
                service: Some(ServiceName::Openai),
                status: Some(503),
                ..ErrorDiagnostic::new(ErrorKind::Api)
            },
        });
        log.record(LogEvent::TranscriptionRecovered {
            note_id: note_id.clone(),
            attempt: 2,
            ms: 200,
            bytes: 8000,
        });
        log.record(LogEvent::RecordingStopped {
            note_id,
            finish_ms: 150,
            transcribed: 10,
            transcription_failed: 0,
            transcription_retried: 1,
            transcription_total_ms: 2400,
            transcription_max_ms: 500,
        });

        let raw = std::fs::read(&log.files()[0]).unwrap();
        let bundled = String::from_utf8(log_for_bundle(&raw)).unwrap();
        let parsed: Vec<Value> = bundled
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parsed.len(), 3, "{bundled}");
        assert!(parsed.iter().all(|line| line["v"] == LINE_VERSION));
        assert_eq!(parsed[0]["event"], "transcription.failed");
        assert_eq!(parsed[0]["level"], "error");
        assert_eq!(parsed[0]["fields"]["attempt"], 1);
        assert_eq!(parsed[0]["fields"]["maxAttempts"], 4);
        assert_eq!(parsed[0]["fields"]["willRetry"], true);
        assert_eq!(parsed[0]["fields"]["status"], 503);
        assert_eq!(parsed[1]["event"], "transcription.recovered");
        assert_eq!(parsed[1]["level"], "info");
        assert_eq!(parsed[1]["fields"]["attempt"], 2);
        assert_eq!(parsed[1]["fields"]["ms"], 200);
        assert_eq!(parsed[1]["fields"]["bytes"], 8000);
        assert_eq!(parsed[2]["event"], "recording.stopped");
        assert_eq!(parsed[2]["fields"]["transcribed"], 10);
        assert_eq!(parsed[2]["fields"]["transcriptionFailed"], 0);
        assert_eq!(parsed[2]["fields"]["transcriptionRetried"], 1);

        // 冪等性と、旧 v2 行（新欄なし）・許可外欄の除去
        assert_eq!(
            String::from_utf8(log_for_bundle(bundled.as_bytes())).unwrap(),
            bundled
        );
        let mixed = [
            r#"{"v":2,"at":"2026-01-01T00:00:00.000+09:00","level":"error","source":"app","event":"transcription.failed","fields":{"bytes":8000,"kind":"api","ms":120,"noteId":"11111111-1111-4111-8111-111111111111","service":"openai","status":503}}"#,
            r#"{"v":2,"at":"2026-01-01T00:00:01.000+09:00","level":"info","source":"app","event":"transcription.recovered","fields":{"attempt":2,"bytes":8000,"ms":200,"noteId":"11111111-1111-4111-8111-111111111111","text":"秘密の会話","apiKey":"sk-secret1234"}}"#,
        ]
        .join("\n");
        let checked = String::from_utf8(log_for_bundle(mixed.as_bytes())).unwrap();
        for forbidden in ["秘密の会話", "sk-secret1234", "apiKey"] {
            assert!(!checked.contains(forbidden), "{checked}");
        }
        let rows: Vec<Value> = checked
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["fields"]["status"], 503);
        assert!(rows[0]["fields"].get("attempt").is_none());
        assert_eq!(rows[1]["fields"]["attempt"], 2);
        assert!(rows[1]["fields"].get("text").is_none());
    }

    /// 接続先の区分（openai・openrouter・custom）だけを残し、
    /// 「その他」の URL・ホスト名・モデルの自由入力は環境情報にもログにも残さない。
    // [LOG-006][LOG-061][LOG-069][LOG-073][SET-043]
    #[test]
    fn transcription_endpoint_logs_keep_only_provider_category_without_custom_url_or_free_model() {
        use crate::debug_log::{DebugLog, LogEvent, SafeNoteId};
        use crate::transcript::Speaker;

        let custom_settings = Settings {
            transcription_provider: TranscriptionProvider::Custom,
            transcription_base_url: "https://stt-secret.corp.example.com/v1".into(),
            transcription_model: "corp-private-stt-v9".into(),
            ..Default::default()
        };
        let keys = ApiKeyStatus {
            openai: false,
            openrouter: true,
            custom: true,
            anthropic: false,
            storage: String::new(),
        };
        let safe = SafeSettings::new(&custom_settings, Some(&keys));
        assert_eq!(safe.transcription_provider, TranscriptionProvider::Custom);
        assert_eq!(safe.transcription_model, "other");
        assert!(safe.openrouter_key_configured);
        assert!(safe.custom_key_configured);
        let safe_json = serde_json::to_string(&safe).unwrap();
        for forbidden in [
            "stt-secret",
            "corp.example.com",
            "corp-private-stt-v9",
            "transcriptionBaseUrl",
        ] {
            assert!(!safe_json.contains(forbidden), "{safe_json}");
        }

        // OpenRouter は既定モデルのみ既知区分として残し、編集したモデルは other にする
        let or_default = SafeSettings::new(
            &Settings {
                transcription_provider: TranscriptionProvider::OpenRouter,
                transcription_model: "openai/gpt-transcribe".into(),
                ..Default::default()
            },
            None,
        );
        assert_eq!(
            or_default.transcription_provider,
            TranscriptionProvider::OpenRouter
        );
        assert_eq!(or_default.transcription_model, "openai/gpt-transcribe");
        let or_edited = SafeSettings::new(
            &Settings {
                transcription_provider: TranscriptionProvider::OpenRouter,
                transcription_model: "private-vendor/stt-secret".into(),
                ..Default::default()
            },
            None,
        );
        assert_eq!(or_edited.transcription_model, "other");

        // Custom では既定モデルと同名の文字列でも自由入力として other にする
        let custom_same_name = SafeSettings::new(
            &Settings {
                transcription_provider: TranscriptionProvider::Custom,
                transcription_base_url: "https://stt-secret.corp.example.com/v1".into(),
                transcription_model: "gpt-transcribe".into(),
                ..Default::default()
            },
            None,
        );
        assert_eq!(custom_same_name.transcription_model, "other");

        // ログ行と ZIP の検証でも、接続先の区分だけを残し URL や自由入力のモデルを除去する
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.record(LogEvent::RecordingStarted {
            note_id: SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111"),
            auto: None,
            mic_selected: false,
            system_audio: true,
            sources: vec![Speaker::Me],
            transcription_provider: TranscriptionProvider::Custom,
            transcription_model: "other".into(),
            language: "ja",
        });
        let raw = std::fs::read(&log.files()[0]).unwrap();
        let bundled = String::from_utf8(log_for_bundle(&raw)).unwrap();
        let line: Value = serde_json::from_str(bundled.trim()).unwrap();
        assert_eq!(line["fields"]["transcriptionProvider"], "custom");
        assert_eq!(line["fields"]["transcriptionModel"], "other");

        let tampered = r#"{"v":2,"at":"2026-12-19T10:00:00.000+09:00","level":"info","source":"app","event":"recording.started","fields":{"noteId":"11111111-1111-4111-8111-111111111111","auto":null,"micSelected":false,"systemAudio":true,"sources":["me"],"transcriptionProvider":"custom","transcriptionBaseUrl":"https://stt-secret.corp.example.com/v1","transcriptionModel":"corp-private-stt-v9","language":"ja"}}"#;
        let checked = String::from_utf8(log_for_bundle(tampered.as_bytes())).unwrap();
        for forbidden in [
            "stt-secret",
            "corp.example.com",
            "corp-private-stt-v9",
            "transcriptionBaseUrl",
        ] {
            assert!(!checked.contains(forbidden), "{checked}");
        }
        let parsed: Value = serde_json::from_str(checked.trim()).unwrap();
        assert_eq!(parsed["fields"]["transcriptionProvider"], "custom");
        assert_eq!(parsed["fields"]["transcriptionModel"], "other");
    }

    #[test]
    fn os_description_is_not_empty() {
        assert!(!os_description().trim().is_empty());
        // Windows ではビルド番号（「26100.2314」の形）、それ以外ではなし
        match windows_build() {
            Some(build) => assert!(
                build.split('.').all(|part| part.parse::<u32>().is_ok()),
                "{build}"
            ),
            None => assert!(!cfg!(windows)),
        }
    }
}
