//! デバッグ用のログの書き出し: ログのファイル・会議の検出の記録・環境の情報を、1 つの zip にまとめる。
//!
//! 設定画面の「デバッグ用のログを保存…」から呼ぶ。後で「提出」から送るときも、[`build_bundle`] の結果をそのまま使う。
//!
//! zip の中身:
//! - `README.txt` … 中身の説明
//! - `environment.json` … アプリと OS のバージョン、秘密でない設定（[`Environment`]）
//! - `meeting-detection.json` … 会議の検出の記録（[`crate::meeting_record::MeetingRecord`]）
//! - `logs/kiroscribe-<年月日>.log` … デバッグ用のログ（[`crate::debug_log`]）。0.4.3 が書いた窓やタブの題は除く

use std::io::{Cursor, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::debug_log::{mask_logged_value, sanitize_text, Level, Source};
use crate::meeting_record::MeetingRecord;
use crate::secrets::ApiKeyStatus;
use crate::settings::Settings;

/// zip の中の名前。
pub const README: &str = "README.txt";
pub const ENVIRONMENT: &str = "environment.json";
pub const MEETING_RECORD: &str = "meeting-detection.json";
pub const LOG_DIR: &str = "logs";

/// 書き出す設定（秘密でないものだけ）。API キーは、設定済みかどうかだけ。
/// 自分の呼び名とマイクの ID（デバイスの名前を含む）は入れず、決めてあるかどうかだけを入れる。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeSettings {
    pub language: String,
    pub transcription_model: String,
    pub claude_model: String,
    /// マイクを選んであるか（`false` なら既定のマイク）
    pub input_device_selected: bool,
    pub capture_system_audio: bool,
    /// 議事録での自分の呼び名を決めてあるか
    pub my_name_set: bool,
    pub auto_record_meetings: bool,
    pub launch_at_login: bool,
    pub auto_update: bool,
    pub openai_key_configured: bool,
    pub anthropic_key_configured: bool,
}

impl SafeSettings {
    pub fn new(settings: &Settings, keys: Option<&ApiKeyStatus>) -> Self {
        Self {
            language: settings.language.clone(),
            transcription_model: settings.transcription_model.clone(),
            claude_model: settings.claude_model.clone(),
            input_device_selected: settings.input_device_id.is_some(),
            capture_system_audio: settings.capture_system_audio,
            my_name_set: !settings.my_name.is_empty(),
            auto_record_meetings: settings.auto_record_meetings,
            launch_at_login: settings.launch_at_login,
            auto_update: settings.auto_update,
            openai_key_configured: keys.is_some_and(|k| k.openai),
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
         - {ENVIRONMENT}: アプリと OS のバージョン、設定（API キーは設定済みかどうかだけ）\n\
         - {MEETING_RECORD}: 会議の検出の記録（マイクを使ったアプリの名前と使用の開始・終了の時刻、拡張機能の通知、Slack のログの状態、Zoom の会議の窓があるか）\n\
         - {LOG_DIR}/: アプリの動き（起動と終了、更新の確認、会議の検出の判断、録音、文字起こしと AI の処理の成否と時間、エラー）\n\
         \n\
         API キー、録音した音声、文字起こし・メモ・議事録・AI チャットの本文は入っていません。\n\
         会議の検出の記録に、窓やタブの題とフルパスは入っていません。\n\
         ログの行のローカルのパスは、「<user>」と「<path>」に伏せてあります。\n",
        created = environment.created_at,
        version = environment.app_version,
    )
}

/// zip の中身を作る（ファイルには書かない）。zip に入れた名前の一覧も返す。
pub fn build_bundle(input: &BundleInput<'_>) -> std::io::Result<(Vec<u8>, Vec<String>)> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut names = Vec::new();
    let mut add = |zip: &mut ZipWriter<Cursor<Vec<u8>>>, name: String, bytes: &[u8]| -> std::io::Result<()> {
        zip.start_file(name.as_str(), options).map_err(std::io::Error::other)?;
        zip.write_all(bytes)?;
        names.push(name);
        Ok(())
    };
    add(&mut zip, README.into(), readme(input.environment).as_bytes())?;
    add(&mut zip, ENVIRONMENT.into(), &serde_json::to_vec_pretty(input.environment)?)?;
    // 保存も提出も、ここを通る。記録には窓やタブの題を入れない。
    add(&mut zip, MEETING_RECORD.into(), &serde_json::to_vec_pretty(&input.meeting_record.redacted())?)?;
    for path in input.log_files {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        // 書いている途中のファイルでも、読めた分だけ入れる（読めなければ飛ばす）。
        // 保存も提出もここを通る。原本は変えず、0.4.3 が残した窓やタブの題は zip に入れない。
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        add(&mut zip, format!("{LOG_DIR}/{name}"), &log_for_bundle(&bytes))?;
    }
    let cursor = zip.finish().map_err(std::io::Error::other)?;
    Ok((cursor.into_inner(), names))
}

/// zip を `out` に保存する。zip に入れた名前の一覧を返す。
pub fn write_bundle(out: &Path, input: &BundleInput<'_>) -> std::io::Result<Vec<String>> {
    let (bytes, names) = build_bundle(input)?;
    std::fs::write(out, bytes)?;
    Ok(names)
}

/// 窓やタブの題を書く欄。0.4.3 の `meeting.check` は `browserTitles`。同種の欄も同じように除く。
const TITLE_FIELDS: &[&str] = &["browserTitles", "windowTitles", "tabTitles"];

/// zip に入れるログ。原本は変えない。
///
/// 0.4.3 は、詳しい記録の `meeting.check` の `fields.browserTitles` に窓やタブの題を書いた。
/// いまの形式は題を書かない。保存と提出はどちらも [`build_bundle`] を通るので、どちらの行からも題の欄を除く。
/// 行の文字列は、ログに書くときと同じ伏せをもう一度通す（この版より前の行に残ったパスも含む）。
/// 値の数は、書くときに合わせたものを、ここでは削らない。
/// JSON として読めない行（書き込みの途中を読んだ行を含む）は、zip に入れない。
fn log_for_bundle(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        let (line, newline, next) = match rest.iter().position(|byte| *byte == b'\n') {
            Some(at) => (&rest[..at], true, &rest[at + 1..]),
            None => (rest, false, &[][..]),
        };
        rest = next;
        let Some(redacted) = prepare_log_line(line) else {
            continue;
        };
        out.extend_from_slice(&redacted);
        if newline {
            out.push(b'\n');
        }
    }
    out
}

/// いまのログの 1 行。欄の順は、書いたときと同じ（時刻、重さ、起きた場所、出来事、値）。
/// 知らない欄がある行は、この形では読まず、JSON の値として扱う。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleLine {
    at: String,
    level: Level,
    source: Source,
    event: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    fields: Map<String, Value>,
}

/// 1 行を zip に入れる形にする。読めない行は `None`。
/// 文字列の伏せだけを当て、値の数は削らない（書くときに合わせた個数を、zip でさらに落とさない）。
fn prepare_log_line(line: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    if text.is_empty() {
        return Some(Vec::new());
    }
    if let Ok(mut line) = serde_json::from_str::<BundleLine>(text) {
        line.at = sanitize_text(&line.at);
        line.event = sanitize_text(&line.event);
        strip_title_fields_map(&mut line.fields);
        line.fields = masked_fields(line.fields);
        return serde_json::to_vec(&line).ok();
    }
    let mut value: Value = serde_json::from_str(text).ok()?;
    strip_title_fields(&mut value);
    serde_json::to_vec(&mask_logged_value(value)).ok()
}

fn masked_fields(fields: Map<String, Value>) -> Map<String, Value> {
    match mask_logged_value(Value::Object(fields)) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn strip_title_fields_map(map: &mut Map<String, Value>) {
    for key in TITLE_FIELDS {
        map.remove(*key);
    }
    for child in map.values_mut() {
        strip_title_fields(child);
    }
}

/// オブジェクトのどこにあっても、題の欄を除く。除いた欄があれば `true`。
fn strip_title_fields(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => {
            let mut removed = false;
            for item in items {
                removed |= strip_title_fields(item);
            }
            removed
        }
        Value::Object(map) => {
            let mut removed = false;
            for key in TITLE_FIELDS {
                removed |= map.remove(*key).is_some();
            }
            for child in map.values_mut() {
                removed |= strip_title_fields(child);
            }
            removed
        }
        _ => false,
    }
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
    let product: String = key.get_value("ProductName").unwrap_or_else(|_| "Windows".into());
    let display: String = key.get_value("DisplayVersion").unwrap_or_default();
    let build: String = key.get_value("CurrentBuild").unwrap_or_default();
    let ubr: u32 = key.get_value("UBR").unwrap_or(0);
    // Windows 11 でも、ProductName は「Windows 10 …」のままのことがある（ビルド番号 22000 以上が 11）
    let product = if build.parse::<u32>().unwrap_or(0) >= 22_000 {
        product.replacen("Windows 10", "Windows 11", 1)
    } else {
        product
    };
    let display = if display.is_empty() { String::new() } else { format!(" {display}") };
    // ビルド番号を読めないときは、「(build .0)」のような値を書かない
    let build = build_number(&build, ubr).map(|build| format!(" (build {build})")).unwrap_or_default();
    Some(format!("{product}{display}{build}"))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// Windows のビルド番号を読めないとき（空のとき）は、空の文字列でなく「なし」にする。
    // [LOG-003]
    #[test]
    fn an_empty_windows_build_is_none() {
        assert_eq!(build_number("26100", 2314), Some("26100.2314".into()));
        assert_eq!(build_number("", 0), None);
        assert_eq!(build_number("  ", 5), None);
    }
    use crate::meeting_record::MeetingRecorder;
    use crate::browser_signals::{BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView};
    use crate::meetings::{MicUser, Observation};

    fn settings() -> Settings {
        Settings {
            my_name: "山田".into(),
            input_device_id: Some("{0.0.1.00000000}.{マイク (Realtek)}".into()),
            ..Settings::default()
        }
    }

    /// zip には、説明・環境の情報・会議の検出の記録・ログのファイルを入れる。
    /// 設定は秘密でないものだけで、API キーは設定済みかどうか、呼び名とマイクは決めてあるかどうかだけ。
    // [LOG-011][MTG-059]
    #[test]
    fn the_bundle_holds_logs_record_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        let log_a = dir.path().join("kiroscribe-20261126.log");
        let log_b = dir.path().join("kiroscribe-20261127.log");
        std::fs::write(&log_a, "{\"event\":\"app.started\"}\n").unwrap();
        std::fs::write(&log_b, "{\"event\":\"app.exit\"}\n").unwrap();
        let keys = ApiKeyStatus {
            openai: true,
            anthropic: false,
            storage: String::new(),
        };
        let environment = Environment {
            app_version: "0.4.1".into(),
            os: os_description(),
            os_build: windows_build(),
            arch: std::env::consts::ARCH.into(),
            created_at: "2026-11-27T10:00:00+09:00".into(),
            verbose_until: None,
            settings: Some(SafeSettings::new(&settings(), Some(&keys))),
        };
        let mut recorder = MeetingRecorder::default();
        let meeting = Observation {
            mic_users: vec![MicUser { id: "chrome.exe".into(), in_use: true }],
            browser: Some(BrowserView {
                processes: vec![BrowserProcessSnap {
                    exe: "chrome.exe".into(),
                    pid: 7,
                    started_at: "2026-11-29T00:00:00.000Z".into(),
                    ended: false,
                    hello_version: Some("0.4.3".into()),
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
        let record = recorder.export("0.4.1", None);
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
            zip.by_name(name).unwrap().read_to_string(&mut text).unwrap();
            text
        };
        let env: serde_json::Value = serde_json::from_str(&read(ENVIRONMENT)).unwrap();
        assert_eq!(env["appVersion"], "0.4.1");
        assert_eq!(env["settings"]["openaiKeyConfigured"], true);
        assert_eq!(env["settings"]["anthropicKeyConfigured"], false);
        assert_eq!(env["settings"]["myNameSet"], true);
        assert_eq!(env["settings"]["inputDeviceSelected"], true);
        let env_text = env.to_string();
        assert!(!env_text.contains("山田") && !env_text.contains("Realtek"), "{env_text}");
        let record: MeetingRecord = serde_json::from_str(&read(MEETING_RECORD)).unwrap();
        assert_eq!(record.format, crate::meeting_record::FORMAT, "回帰テストの材料と同じ形");
        let stored = serde_json::to_string(&record).unwrap();
        assert!(!stored.contains("windowTitles"), "{stored}");
        assert!(stored.contains("meet.google.com"), "{stored}");
        assert_eq!(read("logs/kiroscribe-20261127.log"), "{\"event\":\"app.exit\"}\n");
        let readme = read(README);
        assert!(readme.contains("API キー") && readme.contains("窓やタブの題とフルパスは入っていません"), "{readme}");
        assert!(readme.contains("「<user>」") && readme.contains("「<path>」"), "{readme}");
    }

    /// 0.4.3 の meeting.check に残った窓やタブの題は、保存と提出の zip に入れない。
    /// いまの形式の行と、題の欄が無い行は中身を残す。ログの原本は変えない。
    /// 題の欄があるのに読めない行は、zip に入れない。
    // [LOG-011][SEC-015]
    #[test]
    fn old_log_titles_stay_out_of_the_saved_and_submitted_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("kiroscribe-20261128.log");
        let old = r#"{"at":"2026-11-28T10:00:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"verdict":"noMeetingTab","why":"old-why","browserTitles":["chrome.exe: yamada-title-sample"],"phase":"idle"}}"#;
        let current = r#"{"event":"meeting.check","fields":{"verdict":"current-verdict","browser":{"processes":[{"host":"meet.google.com"}]}}}"#;
        let exact = r#"{"event":"app.exit","marker":"keep-exact"}"#;
        let windows = r#"{"event":"meeting.check","fields":{"windowTitles":["window-title-sample"],"verdict":"window-verdict"}}"#;
        let tabs = r#"{"event":"note","fields":{"extra":{"tabTitles":["tab-title-sample"]},"kept":"tab-kept"}}"#;
        let partial = r#"{"event":"meeting.check","fields":{"browserTitles":["partial-title-sample""#;
        let original = format!("{old}\n{current}\n{exact}\n{windows}\n{tabs}\n{partial}");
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
        assert_eq!(std::fs::read(&log_path).unwrap(), original.as_bytes(), "原本は変えない");
        let out = dir.path().join("debug.zip");
        write_bundle(&out, &input).unwrap();
        assert_eq!(std::fs::read(&log_path).unwrap(), original.as_bytes(), "保存のあとも原本は変えない");
        assert_eq!(std::fs::read(&out).unwrap(), submitted, "保存と提出は同じ zip");

        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut stored = String::new();
        for index in 0..zip.len() {
            let mut file = zip.by_index(index).unwrap();
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            stored.push_str(&text);
        }
        for marker in ["yamada-title-sample", "window-title-sample", "tab-title-sample", "partial-title-sample", "browserTitles", "windowTitles", "tabTitles"] {
            assert!(!stored.contains(marker), "題が zip に残っています: {stored}");
        }
        let log = {
            let mut text = String::new();
            zip.by_name("logs/kiroscribe-20261128.log").unwrap().read_to_string(&mut text).unwrap();
            text
        };
        let current_value: Value = serde_json::from_str(current).unwrap();
        let kept_current = log.lines().any(|line| serde_json::from_str::<Value>(line).ok().as_ref() == Some(&current_value));
        assert!(kept_current, "いまの形式の行の中身が残っていません: {log}");
        assert!(log.contains(exact), "題の欄が無い行の中身が残っていません: {log}");
        assert!(log.contains("old-why") && log.contains("window-verdict") && log.contains("tab-kept"), "{log}");
        assert!(log.contains("meet.google.com"), "ホスト名は残す: {log}");
        assert!(!log.contains("partial-title-sample"), "{log}");
    }

    /// 題の欄を除く処理は、保存と提出のどちらも通る。停止の理由は、その処理のあとも残る。
    // [LOG-006]
    #[test]
    fn a_stopping_reason_stays_in_the_bundle_when_titles_are_removed() {
        let with_title = br#"{"event":"recording.stopping","fields":{"noteId":"n1","auto":"googleMeet","elapsedMs":12000,"reason":"userMain","browserTitles":["secret-title"]}}"#;
        let kept = String::from_utf8(log_for_bundle(with_title)).unwrap();
        let value: Value = serde_json::from_str(kept.trim()).unwrap();
        assert_eq!(value["event"], "recording.stopping");
        assert_eq!(value["fields"]["reason"], "userMain");
        assert_eq!(value["fields"]["noteId"], "n1");
        assert_eq!(value["fields"]["elapsedMs"], 12000);
        assert!(value["fields"].get("browserTitles").is_none(), "{value}");
        assert!(!kept.contains("secret-title"), "{kept}");

        let plain = br#"{"event":"recording.stopping","fields":{"reason":"meetingEnded"}}"#;
        assert_eq!(log_for_bundle(plain), plain);
    }

    /// この版より前の行に残ったローカルのパスは、zip に入れるときに伏せる。原本は変えない。
    // [LOG-009][LOG-011][SEC-015]
    #[test]
    fn an_old_log_line_with_a_local_path_is_masked_in_the_bundle() {
        let line = concat!(
            r#"{"event":"ui.command_failed","fields":{"command":"add_search_folder","message":"追加したフォルダ（D:\\顧客\\案件）と重なります。データベース（C:\\Users\\taro\\AppData\\kiroscribe.db）を開けませんでした"}}"#,
            "\n",
            r#"{"event":"not-json"#,
        );
        let masked = String::from_utf8(log_for_bundle(line.as_bytes())).unwrap();
        assert!(!masked.contains("顧客") && !masked.contains("案件"), "{masked}");
        assert!(!masked.contains("taro") && !masked.contains("kiroscribe.db"), "{masked}");
        assert!(masked.contains("<user>") && masked.contains("<path>"), "{masked}");
        assert!(masked.contains("add_search_folder"), "{masked}");
        assert!(!masked.contains("not-json"), "{masked}");
        let again = String::from_utf8(log_for_bundle(masked.as_bytes())).unwrap();
        assert_eq!(again, masked);
    }

    /// いまの形の行は、書いたときの欄の順のまま zip に入る。
    // [LOG-011]
    #[test]
    fn a_current_log_line_keeps_its_field_order_in_the_bundle() {
        let line = r#"{"at":"2026-11-28T10:00:00.000+09:00","level":"info","source":"app","event":"meeting.check","fields":{"verdict":"noMicUse"}}"#;
        assert_eq!(log_for_bundle(line.as_bytes()), line.as_bytes());
    }

    /// 値の数が上限に近い行を zip に通しても、配列の要素の数は変わらない。パスの文字列は伏せる。
    // [LOG-009][LOG-011]
    #[test]
    fn a_line_near_the_value_cap_keeps_its_array_length_in_the_bundle() {
        for field_count in [1020usize, 1024] {
            // 書くときは fields だけを数える。オブジェクトと配列で 2 個使うので、要素数は field_count - 2。
            let n = field_count - 2;
            let mut entries = Vec::with_capacity(n);
            entries.push(Value::String(r"D:\顧客\a.docx".into()));
            for i in 1..n {
                entries.push(Value::from(i));
            }
            let line = serde_json::json!({
                "at": "2026-11-28T10:00:00.000+09:00",
                "level": "info",
                "source": "app",
                "event": "meeting.check",
                "fields": { "entries": entries },
            });
            let text = serde_json::to_string(&line).unwrap();
            let masked = String::from_utf8(log_for_bundle(text.as_bytes())).unwrap();
            let parsed: Value = serde_json::from_str(masked.trim()).unwrap();
            let kept = parsed["fields"]["entries"].as_array().unwrap();
            assert_eq!(kept.len(), n, "fields の値の数 {field_count}");
            assert_eq!(kept[0], "D:\\<path>");
            assert!(!masked.contains("顧客"), "{masked}");
            let again = String::from_utf8(log_for_bundle(masked.as_bytes())).unwrap();
            assert_eq!(again, masked);
        }
    }

    #[test]
    fn os_description_is_not_empty() {
        assert!(!os_description().trim().is_empty());
        // Windows ではビルド番号（「26100.2314」の形）、それ以外ではなし
        match windows_build() {
            Some(build) => assert!(build.split('.').all(|part| part.parse::<u32>().is_ok()), "{build}"),
            None => assert!(!cfg!(windows)),
        }
    }
}
