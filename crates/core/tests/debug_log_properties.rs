//! デバッグ用のログに残す範囲とマスク処理に関する性質のテスト（property-based testing）。
//!
//! - CI で毎回同じ結果になるよう、既定では乱数の種と件数を固定する。
//! - 手元で件数や種を変えて探索する場合は、`PROPTEST_CASES`・`PROPTEST_RNG_SEED` で上書きする。
//! - 失敗時の再現用ファイル（`*.proptest-regressions`）はリポジトリに含めて管理する運用とし、
//!   テストファイルと同じ場所に書き出す設定（`FileFailurePersistence::WithSource`）を使う。

use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Read};

use chrono::{TimeZone, Utc};
use kiroscribe_core::browser_signals::{
    safe_browser_exe, safe_host, BrowserFrameSnap, BrowserProcessSnap, BrowserTabSnap, BrowserView,
};
use kiroscribe_core::companion::limits::AiOperation;
use kiroscribe_core::debug_bundle::{
    build_bundle, BundleInput, Environment, SafeSettings, ENVIRONMENT, MEETING_RECORD, README,
};
use kiroscribe_core::debug_log::{
    is_safe_bundle_asset, sanitize_app_source_file, sanitize_os_description, sanitize_text,
    stable_fields, ActiveWorkKind, AiTaskKind, AppFixedFile, AutoDecisionReason,
    AutoRecordSkipReason, AutoStopSkipReason, CompanionOutcome, CompanionStopReason,
    CompanionWindowFailureKind, CompanionWindowStateKind, CompanionWindowTrigger,
    ConfirmIgnoreReason, ConfirmWithdrawReason, ContentProtectionStatus, DebugLog,
    DeferCancelReason, DeferredHostEntry, ExitReason, HostFailureKind, HostOp, IndexFileOp,
    IndexSource, Level, LogEvent, MeetingCheckFields, PanicOrigin, PanicThreadKind,
    RecordingCheckAction, RecordingStartOp, RestartKind, SafeNoteId, SessionEndKind,
    SessionEndPhase, SlackLogFields, StartupOp, StartupTarget, StopReasonKind, StreamRebuildReason,
    UiCommandErrorKind, UiErrorKind, UiView, UpdateFailureCause, UpdateFailureKind,
    UpdatePostponeReason, KNOWN_UI_COMMANDS, LINE_VERSION, MAX_TEXT_CHARS,
};
use kiroscribe_core::error::{
    api_error_message, redact_api_keys, AudioErrorKind, AudioOp, CoreError, ErrorDiagnostic,
    ErrorKind, IoErrorKind, ServiceName, REDACTED_API_KEY,
};
use kiroscribe_core::log_submit::SubmitFailureKind;
use kiroscribe_core::meeting_record::{
    MeetingRecord, RecordEntry, RecordedCandidate, RecordedCapture, RecordedCaptureSession,
    RecordedMicUser, RecordedMicrophone, RecordedSignals, RecordedSlack, FORMAT,
};
use kiroscribe_core::meetings::{
    safe_app_name, safe_recorded_app_name, MeetingApp, PhaseName, Verdict,
};
use kiroscribe_core::mic_store::{
    capture_report, location, safe_capture_name, safe_recorded_capture_name, CaptureSample,
    ChangedMic, LocationKind, MicEntry, MicStore,
};
use kiroscribe_core::recorder::{RecordingErrorKind, RecordingErrorReport};
use kiroscribe_core::secrets::ApiKeyStatus;
use kiroscribe_core::secrets::Provider;
use kiroscribe_core::settings::{Settings, TranscriptionProvider};
use kiroscribe_core::slack_log::{SlackFallbackReason, SlackLogLocation, SlackMode};
use kiroscribe_core::transcribe::TranscriptDrop;
use kiroscribe_core::transcript::Speaker;
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};
use serde_json::{json, Value};
use zip::ZipArchive;

/// CI 既定の実行件数（メモリ内の純粋ロジック）。
const PURE_CASES: u32 = 256;
/// CI 既定の実行件数（ZIP / 一時ファイル I/O を伴う性質）。
const IO_CASES: u32 = 64;
/// `LOG-063` が定める 1 イベントあたりの値数上限。
const VALUE_BUDGET: usize = 1024;
/// `LOG-062` が定める文字列の長さ上限（300 文字）。
const SPEC_MAX_TEXT_CHARS: usize = 300;
/// `LOG-001` が定める現行ログ行の書式の版（2）。
const SPEC_LINE_VERSION: u8 = 2;

/// 乱数の種と件数を固定した設定を返す。環境変数での上書きを許す。
fn prop_config(default_cases: u32, default_seed: u64) -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = default_cases;
    }
    if config.rng_seed == RngSeed::Random {
        config.rng_seed = RngSeed::Fixed(default_seed);
    }
    if config.failure_persistence.is_some() {
        config.failure_persistence = Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        )));
    }
    config
}

fn count_json_values(value: &Value) -> usize {
    1 + match value {
        Value::Array(items) => items.iter().map(count_json_values).sum(),
        Value::Object(map) => map.values().map(count_json_values).sum(),
        _ => 0,
    }
}

fn read_zip_entries(bytes: &[u8]) -> Vec<(String, String)> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).expect("有効な ZIP");
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("ZIP エントリ取得");
        let name = entry.name().expect("UTF-8 エントリ名").into_owned();
        let mut text = String::new();
        entry.read_to_string(&mut text).expect("UTF-8 読込");
        out.push((name, text));
    }
    out
}

fn extract_top_level_key_order(json_line: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let bytes = json_line.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    let mut expecting_key = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'{' => {
                depth += 1;
                if depth == 1 {
                    expecting_key = true;
                }
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 1 => {
                expecting_key = true;
                i += 1;
            }
            b'"' if depth == 1 && expecting_key => {
                let start = i + 1;
                i += 1;
                let mut esc = false;
                while i < bytes.len() {
                    if esc {
                        esc = false;
                    } else if bytes[i] == b'\\' {
                        esc = true;
                    } else if bytes[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                keys.push(json_line[start..i].to_string());
                expecting_key = false;
                i += 1;
            }
            b'"' => {
                in_string = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    keys
}

fn arb_meeting_app() -> impl Strategy<Value = MeetingApp> {
    prop_oneof![
        Just(MeetingApp::GoogleMeet),
        Just(MeetingApp::SlackHuddle),
        Just(MeetingApp::Zoom),
        Just(MeetingApp::Teams),
        Just(MeetingApp::Discord),
    ]
}

fn arb_api_key_token() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9_-]{4,24}".prop_map(|s| format!("sk-proj-{s}")),
        "[a-zA-Z0-9_-]{4,24}".prop_map(|s| format!("sk-ant-api03-{s}")),
        "[a-zA-Z0-9]{4,8}".prop_map(|s| format!("sk-...{s}")),
        "[a-zA-Z0-9]{4,8}".prop_map(|s| format!("sk-****{s}")),
        ("[a-zA-Z0-9]{2,4}", "[a-zA-Z0-9]{2,6}").prop_map(|(a, b)| format!("sk-{a}…{b}")),
        "[a-zA-Z0-9]{4,8}".prop_map(|s| format!("sk-•••{s}")),
    ]
}

fn arb_non_alnum_prefix() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("key=".to_string()),
        Just("Incorrect API key provided: ".to_string()),
        Just("「".to_string()),
        Just("(".to_string()),
        Just("エラー: ".to_string()),
        Just("prefix_".to_string()),
        Just("line1\n".to_string()),
        // 300 文字境界をまたぐケースを含める。
        (285usize..305).prop_map(|n| format!("{} ", "x".repeat(n))),
    ]
}

fn arb_suffix() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just(".".to_string()),
        Just(" is invalid.".to_string()),
        Just("」は使えません".to_string()),
        Just(")\nnext".to_string()),
        Just("?foo=bar".to_string()),
        Just("!".to_string()),
        "[^a-zA-Z0-9_.*…•-]{0,10}",
    ]
}

fn arb_username() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("SampleUser99".to_string()),
        Just("山田 太郎".to_string()),
        Just("alice.example".to_string()),
        Just("corp_user_42".to_string()),
    ]
}

fn arb_private_exe() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("PrivateApp99.exe".to_string()),
        Just("SecretTool.exe".to_string()),
        Just("社内ツール.exe".to_string()),
        Just("My Custom App.exe".to_string()),
    ]
}

fn arb_unknown_pub_id() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("abcdefghijklm".to_string()),
        Just("z9y8x7w6v5u4t".to_string()),
        Just("q1w2e3r4t5y6u".to_string()),
    ]
}

// =============================================================================
// 1. API キーのマスク処理の完全性・冪等性・長さ制限前の適用（SEC-014・LOG-062）
// =============================================================================

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0201))]

    // [SEC-014][LOG-062]
    // 仕様: docs/spec/sec.md SEC-014、docs/spec/log.md LOG-062（API キーの除去・redact_api_keys の冪等性・長さ制限前の適用）
    #[test]
    fn redact_api_keys_and_sanitize_text_key_removal(
        prefix in arb_non_alnum_prefix(),
        key in arb_api_key_token(),
        suffix in arb_suffix(),
        raw_text in prop_oneof![
            ".{0,120}",
            // 100 文字・300 文字の切り詰め境界に「sk-」が掛かる入力を混ぜる。
            (94usize..102).prop_map(|n| format!("{} sk- extra", "x".repeat(n))),
            (294usize..302).prop_map(|n| format!("{} sk- extra", " ".repeat(n))),
            Just(format!("{}sk- end", " ".repeat(SPEC_MAX_TEXT_CHARS - 3))),
        ],
        status in prop_oneof![Just(401u16), Just(403u16), Just(429u16), Just(500u16)],
    ) {
        // LOG-062: 文字列の長さ上限（300 文字）が仕様値と一致することを確かめる。
        prop_assert_eq!(MAX_TEXT_CHARS, SPEC_MAX_TEXT_CHARS);

        let combined = format!("{prefix}{key}{suffix}");
        let expected_redacted = format!("{prefix}{REDACTED_API_KEY}{suffix}");

        // 1. redact_api_keys: 前後の文字によらず、キー全体を置換文に置き換える（SEC-014）。
        let redacted = redact_api_keys(&combined);
        prop_assert_eq!(
            &redacted,
            &expected_redacted,
            "マスク結果が一致しない: combined={:?}",
            combined
        );

        // 切り詰め記号の前にあるキーの断片も置換する。
        prop_assert_eq!(redact_api_keys(&format!("{prefix}{key}…")), format!("{prefix}{REDACTED_API_KEY}…"));

        // 2. マスク処理を再適用しても文は変わらない。
        prop_assert_eq!(redact_api_keys(&redacted), redacted);
        let raw_redacted = redact_api_keys(&raw_text);
        prop_assert_eq!(redact_api_keys(&raw_redacted), raw_redacted);

        let raw_sanitized = sanitize_text(&raw_text);
        prop_assert_eq!(sanitize_text(&raw_sanitized), raw_sanitized);
        let raw_os = sanitize_os_description(&raw_text);
        prop_assert_eq!(sanitize_os_description(&raw_os), raw_os);

        // 3. sanitize_text: 長さ制限の前にマスク処理し、上限を守る（SEC-014・LOG-062）。
        let sanitized = sanitize_text(&combined);
        prop_assert_eq!(sanitize_text(&sanitized), sanitized.as_str());
        prop_assert!(
            sanitized.chars().count() <= SPEC_MAX_TEXT_CHARS + 1,
            "文字数上限超過: {}",
            sanitized.chars().count()
        );
        if expected_redacted.chars().count() <= SPEC_MAX_TEXT_CHARS {
            prop_assert_eq!(&sanitized, &expected_redacted);
        } else {
            let expected_cut: String = expected_redacted.chars().take(SPEC_MAX_TEXT_CHARS).collect();
            prop_assert_eq!(&sanitized, &format!("{expected_cut}…"));
        }

        // 4. api_error_message と CoreError::Api 表示でもキーの全体・一部が残らない（SEC-014）。
        let json_body = json!({ "error": { "message": combined } }).to_string();
        let from_json = api_error_message(&json_body, "");
        prop_assert_eq!(&from_json, &expected_redacted);
        let from_raw = api_error_message(&combined, "");
        let expected_raw: String = expected_redacted
            .trim()
            .chars()
            .take(SPEC_MAX_TEXT_CHARS)
            .collect();
        prop_assert_eq!(&from_raw, &expected_raw);
        prop_assert!(from_raw.chars().count() <= SPEC_MAX_TEXT_CHARS);

        let display = CoreError::Api {
            service: "OpenAI",
            status,
            message: combined,
        }
        .to_string();
        let expected_display = CoreError::Api {
            service: "OpenAI",
            status,
            message: expected_redacted,
        }
        .to_string();
        prop_assert_eq!(&display, &expected_display);

        // 5. 単語の途中の sk-（task-1 など）は誤って置換しない。
        prop_assert_eq!(redact_api_keys("task-1 ask-me"), "task-1 ask-me");
    }
}

// =============================================================================
// 2. アプリ名・ホスト名・録音セッション名・URL の許可範囲と冪等性
// =============================================================================

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0202))]

    // [LOG-025][LOG-026][LOG-029][LOG-060][LOG-061][MTG-155][MTG-157][MTG-160][MTG-172][SEC-023][SEC-024]
    // 仕様: docs/spec/log.md LOG-025・LOG-026・LOG-029・LOG-060・LOG-061、docs/spec/mtg.md MTG-155・MTG-157・MTG-160・MTG-172、docs/spec/sec.md SEC-023・SEC-024
    #[test]
    fn app_name_host_capture_and_url_scope_and_idempotency(
        username in arb_username(),
        private_exe in arb_private_exe(),
        unknown_pub in arb_unknown_pub_id(),
        safe_installed_exe in "[a-zA-Z0-9][a-zA-Z0-9._-]{1,18}\\.exe",
        pkg_name in "[A-Za-z][A-Za-z0-9.-]{1,14}[A-Za-z0-9]",
        zoom_sub in "[a-z0-9]{2,10}",
        arbitrary_input in prop_oneof![
            ".{0,60}",
            Just(r"C:\Program Files\Vendor\Tool.exe".to_string()),
            Just(r"C:\Program Files\Vendor\MyApp_abcdefghijklm".to_string()),
            Just(r"C:\Program Files\Vendor\91750D7E.Slack_foo".to_string()),
            Just(r"C:\Program Files\Vendor\system".to_string()),
            Just(r"C:\Program Files\Vendor\.exe".to_string()),
            "[a-zA-Z0-9._-]{1,30}".prop_map(|name| format!(r"C:\Program Files\Vendor\{name}")),
            Just(r"C:\Users\SampleUser99\Desktop\PrivateApp.exe".to_string()),
            Just("Contoso.SampleApp_abcdefghijklm".to_string()),
            Just("MSTeams_8wekyb3d8bbwe".to_string()),
            Just("discord.exe".to_string()),
        ],
    ) {
        // 1. 利用者フォルダ・別ドライブ・親参照・UNC・ドライブ直下 WindowsApps の非既知アプリは必ず "other"。
        let disallowed_paths = [
            format!(r"C:\Users\{username}\AppData\Local\Vendor\{private_exe}"),
            format!(r"C:\Users\{username}\Desktop\{private_exe}"),
            format!(r"C:#Users#{username}#Desktop#{private_exe}"),
            format!(r"/Users/{username}/Apps/{private_exe}"),
            format!(r"/home/{username}/bin/{private_exe}"),
            format!(r"D:\Program Files\Vendor\{private_exe}"),
            format!(r"C:\Program Files\..\Users\{username}\{private_exe}"),
            format!(r"C:\Program Files\.\Vendor\{private_exe}"),
            format!(r"\\fileserver\share\Program Files\Vendor\{private_exe}"),
            format!(r"C:\WindowsApps\Vendor\{private_exe}"),
        ];
        for path in &disallowed_paths {
            let app = safe_app_name(path);
            let cap = safe_capture_name(path);
            let loc = location(path).as_str();
            prop_assert_eq!(&app, "other", "対象外パスが許可された: {} -> {}", path, app);
            prop_assert_eq!(&cap, "other", "対象外パスが録音セッションで許可された: {} -> {}", path, cap);
            prop_assert!(!loc.contains(&username) && !loc.contains('\\') && !loc.contains('/'));
        }

        // 2. システムドライブ Program Files / (x86) / WindowsApps 配下の `.exe` で終わる ASCII の実行ファイル名は小文字のみ残る。
        let installed_paths = [
            format!(r"C:\Program Files\Vendor\{safe_installed_exe}"),
            format!(r"C:\Program Files (x86)\Vendor\{safe_installed_exe}"),
            format!(r"C:\Program Files\WindowsApps\Vendor\{safe_installed_exe}"),
        ];
        for path in &installed_paths {
            let app = safe_app_name(path);
            prop_assert_eq!(&app, &safe_installed_exe.to_ascii_lowercase());
            prop_assert!(!app.contains('\\') && !app.contains('/') && !app.contains(':'));
            prop_assert_eq!(safe_recorded_app_name(&app), app);
        }

        // 3. 既知アプリは利用者パス内にあっても正規名を残し、利用者名やパスを含めない。
        let known_in_user = format!(r"C:\Users\{username}\AppData\Local\Discord\Discord.exe");
        prop_assert_eq!(safe_app_name(&known_in_user), "discord.exe");

        // 4. ストアアプリの未知発行元 ID は "publisher" へ置換し、2 回かけても変わらない。
        let family = format!("{pkg_name}_{unknown_pub}");
        let normalized_family = safe_app_name(&family);
        if normalized_family != "other" {
            prop_assert!(
                !normalized_family.contains(&unknown_pub),
                "未知の発行元 ID が残った: {family} -> {normalized_family}"
            );
            prop_assert!(normalized_family.ends_with("_publisher"));
            prop_assert_eq!(safe_app_name(&normalized_family), normalized_family);
        }

        // 5. 記録時の名前を再検証しても変化せず、再検証を繰り返しても結果が一致する。
        let once_app = safe_app_name(&arbitrary_input);
        prop_assert_eq!(safe_recorded_app_name(&once_app), once_app);
        let once_cap = safe_capture_name(&arbitrary_input);
        prop_assert_eq!(safe_recorded_capture_name(&once_cap), once_cap);
        let rec_app = safe_recorded_app_name(&arbitrary_input);
        prop_assert_eq!(safe_recorded_app_name(&rec_app), rec_app);
        let rec_cap = safe_recorded_capture_name(&arbitrary_input);
        prop_assert_eq!(safe_recorded_capture_name(&rec_cap), rec_cap);

        let zoom_host = format!("{zoom_sub}.zoom.us");
        prop_assert_eq!(safe_host(&zoom_host), "*.zoom.us");
        prop_assert_eq!(safe_host(safe_host(&arbitrary_input)), safe_host(&arbitrary_input));
        prop_assert_eq!(
            safe_browser_exe(safe_browser_exe(&arbitrary_input)),
            safe_browser_exe(&arbitrary_input)
        );

        // 6. ホスト名の欄に URL 全体が混入した場合は、認証情報などを残さない。
        let secret_url = format!(
            "https://{username}:secretpass@{zoom_sub}.zoom.us:8443/j/12345?pwd=sk-secret999#frag"
        );
        prop_assert_eq!(safe_host(&secret_url), "other");
        let file_url = format!("file:///C:/Users/{username}/secret.txt");
        prop_assert_eq!(safe_host(&file_url), "other");
        prop_assert_eq!(safe_host("javascript:alert(1)"), "other");
    }
}

// =============================================================================
// 3. MeetingRecord::redacted() の冪等性と機密除外（MTG-161・MTG-172・SEC-023・SEC-024）
// =============================================================================

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0203))]

    // [MTG-161][MTG-172][SEC-023][SEC-024]
    // 仕様: docs/spec/mtg.md MTG-161・MTG-172、docs/spec/sec.md SEC-023・SEC-024（会議検出記録の伏せ字の冪等性と機密除外）
    #[test]
    fn meeting_record_redacted_idempotency_and_leak_prevention(
        username in arb_username(),
        private_exe in arb_private_exe(),
        unknown_pub in arb_unknown_pub_id(),
        api_key in arb_api_key_token(),
        zoom_sub in "[a-z]{3,10}",
        app in arb_meeting_app(),
    ) {
        let user_path = format!(r"C:\Users\{username}\Desktop\{private_exe}");
        let window_title = "SyntheticSecretWindowTitle99";
        let secret_org_host = format!("{zoom_sub}corp.zoom.us");
        let unknown_pkg = format!("SampleOrg.PrivateTool_{unknown_pub}");

        let record = MeetingRecord {
            format: "wrong-format".to_string(),
            app_version: format!("bad-{api_key}"),
            own_exe: Some(format!(r"C:\Users\{username}\AppData\Local\Kiroscribe\kiroscribe.exe")),
            entries: vec![RecordEntry {
                at: 2_000,
                previous_at: None,
                signals: RecordedSignals {
                    microphone: Some(RecordedMicrophone {
                        users: vec![
                            RecordedMicUser {
                                app: user_path.clone(),
                                in_use: true,
                                start: Some(format!("bad-{username}")),
                                stop: Some("0".to_string()),
                            },
                            RecordedMicUser {
                                app: unknown_pkg.clone(),
                                in_use: false,
                                start: Some("133000000000000000".to_string()),
                                stop: Some("133000000000000001".to_string()),
                            },
                            RecordedMicUser {
                                app: format!(r"C:\Users\{username}\AppData\Local\Discord\Discord.exe"),
                                in_use: true,
                                start: Some("133000000000000000".to_string()),
                                stop: Some("0".to_string()),
                            },
                        ],
                    }),
                    browser: Some(BrowserView {
                        processes: vec![BrowserProcessSnap {
                            exe: format!(r"C:\Users\{username}\CustomBrowser\mybrowser.exe"),
                            pid: 12,
                            started_at: format!("not-a-time-{window_title}"),
                            ended: false,
                            hello_version: Some(api_key.clone()),
                            tabs: vec![BrowserTabSnap {
                                tab_id: 1,
                                frames: vec![BrowserFrameSnap {
                                    frame_id: 0,
                                    host: secret_org_host.clone(),
                                    mic_count: 1,
                                    connection_count: 1,
                                    notified_at_ms: 2_000,
                                }],
                            }],
                        }],
                    }),
                    slack: Some(RecordedSlack {
                        mode: format!("invalid-{username}"),
                        reason: Some(window_title.to_string()),
                        room: Some("join".to_string()),
                        room_at: Some(format!("raw line with {api_key}")),
                        slack_running_before_join: true,
                        removed_huddle: false,
                        line_kind: Some("huddleState".to_string()),
                        line_at: Some("[06/15/26, 12:00:00:000]".to_string()),
                        huddle_state: Some(format!("bad state {window_title}")),
                    }),
                    zoom_meeting_window: true,
                    capture_sessions: Some(RecordedCapture {
                        opened: true,
                        complete: true,
                        sessions: vec![RecordedCaptureSession {
                            name: user_path.clone(),
                            state: format!("weird-{username}"),
                        }],
                    }),
                },
                candidates: vec![RecordedCandidate {
                    service: window_title.to_string(),
                    source: api_key.clone(),
                    identity: format!("tab:{user_path}:12:100:1"),
                }],
                event: Some(format!("started:{window_title}")),
                recording: Some(app),
            }],
            expected: vec![
                "started:discord".to_string(),
                format!("ended:{window_title}"),
            ],
            description: format!("secret {window_title} {api_key} {user_path}"),
        };

        let once = record.redacted();
        let twice = once.redacted();

        // 1. 冪等性。
        prop_assert_eq!(&twice, &once);
        prop_assert_eq!(&once.format, FORMAT);
        prop_assert!(once.description.is_empty());

        // 2. 機密・対象外文字列が JSON のどこにも残らない。
        let text = serde_json::to_string(&once).expect("JSON 化");
        for forbidden in [
            username.as_str(),
            private_exe.as_str(),
            unknown_pub.as_str(),
            api_key.as_str(),
            window_title,
            secret_org_host.as_str(),
            "mybrowser.exe",
        ] {
            prop_assert!(!text.contains(forbidden), "伏せ字後に {forbidden:?} が残った: {text}");
        }
        // 既知アプリと正規化済みホストは保たれる。
        prop_assert!(text.contains("discord.exe"));
        prop_assert!(text.contains("*.zoom.us"));
    }
}

// =============================================================================
// 4. 保存・提出 ZIP の防御・欄順序・値上限非再適用・冪等性（LOG-009・LOG-060・LOG-069・LOG-073・LOG-081・LOG-083・SEC-002・SEC-023〜SEC-025）
// =============================================================================

proptest! {
    #![proptest_config(prop_config(IO_CASES, 0x4B49_524F_0204))]

    // [LOG-001][LOG-009][LOG-060][LOG-069][LOG-073][LOG-081][LOG-083][SEC-002][SEC-023][SEC-024][SEC-025]
    // 仕様: docs/spec/log.md LOG-001・LOG-009・LOG-060・LOG-069・LOG-073・LOG-081・LOG-083、docs/spec/sec.md SEC-002・SEC-023〜SEC-025
    #[test]
    fn debug_bundle_strips_legacy_unknown_corrupt_and_sensitive_data(
        username in arb_username(),
        private_exe in arb_private_exe(),
        api_key in arb_api_key_token(),
        unknown_ver in prop_oneof![Just(0u8), Just(1u8), Just(3u8), Just(99u8)],
        os_rebooted_non_bool in prop_oneof![
            Just(json!("yes")),
            Just(json!(1)),
            Just(json!(null)),
            Just(json!([])),
        ],
        large_entry_count in 115usize..130,
    ) {
        // LOG-001: 現行ログ行の書式の版（2）が仕様値と一致することを確かめる。
        prop_assert_eq!(LINE_VERSION, SPEC_LINE_VERSION);

        let dir = tempfile::tempdir().expect("一時ディレクトリ作成");
        let log_path = dir.path().join("kiroscribe-20260615.log");

        let user_path = format!(r"C:\Users\{username}\Desktop\{private_exe}");
        let window_title = "CanarySecretWindowTitle";
        let my_name_canary = "CanaryMyDisplayName";
        let mic_id_canary = "CanaryMicDeviceId99";
        let transcription_host = "canary-stt.example.com";
        let transcription_url = format!("https://{transcription_host}/v1");
        let transcription_model = "canary-stt-model-99";
        let secret_model = "custom-canary-model-99";
        let secret_lang = "xx-canary-lang";

        // 1,024 値を超える v:2 の meeting.check 行を用意し、ZIP 出力で値数上限を再適用しないことも確かめる（LOG-073）。
        let mut all_entries: Vec<Value> = vec![json!({
            "name": private_exe.clone(),
            "nameKind": "exe",
            "location": "UserFolder",
            "app": null,
            "browser": false,
            "inUse": true,
            "start": "100",
            "stop": "0",
        })];
        all_entries.extend((0..large_entry_count).map(|i| {
            json!({
                "name": format!("tool-{i:03}.exe"),
                "nameKind": "exe",
                "location": "ProgramFiles",
                "app": null,
                "browser": false,
                "inUse": false,
                "start": "100",
                "stop": "200",
            })
        }));

        let lines = vec![
            // 旧形式（版なし）の既知イベントに自由記述エラー・窓題・パス・API キーが混入。
            json!({
                "at": "2026-06-15T12:00:00.000Z",
                "level": "error",
                "source": "app",
                "event": "recording.error",
                "fields": {
                    "noteId": "11111111-2222-4333-8444-555555555555",
                    "kind": "transcriptionFailed",
                    "error": format!("failed with {api_key} at {user_path}"),
                    "windowTitle": window_title,
                    "transcript": "秘密の発言本文",
                }
            })
            .to_string(),
            // 新形式 v:2 に不正な osRebooted と未知欄が混入。
            json!({
                "v": LINE_VERSION,
                "at": "2026-06-15T12:00:01.000Z",
                "level": "error",
                "source": "app",
                "event": "app.previous_exit_missing",
                "fields": {
                    "activeWork": ["recording"],
                    "osRebooted": os_rebooted_non_bool.clone(),
                    "versionChanged": os_rebooted_non_bool,
                    "hadPanic": false,
                    "hadSessionEnding": false,
                    "extraSecret": format!("{api_key} {user_path}"),
                }
            })
            .to_string(),
            // 新形式 v:2 の app.panic に外部パスとメッセージが混入。
            json!({
                "v": LINE_VERSION,
                "at": "2026-06-15T12:00:02.000Z",
                "level": "error",
                "source": "app",
                "event": "app.panic",
                "fields": {
                    "thread": "main",
                    "origin": "app",
                    "file": format!(r"C:\Users\{username}\src\secret.rs"),
                    "line": 10,
                    "col": 2,
                    "message": format!("panic {api_key} {window_title}"),
                    "activeWork": [],
                }
            })
            .to_string(),
            // 新形式 v:2 の meeting.check に UserFolder の非既知アプリ・窓題が混入しつつ、1,024 値超の妥当な entries を含む。
            json!({
                "v": LINE_VERSION,
                "at": "2026-06-15T12:00:03.000Z",
                "level": "info",
                "source": "app",
                "event": "meeting.check",
                "fields": {
                    "micInUse": [user_path.clone(), "discord.exe"],
                    "verdict": "desktopApp",
                    "app": "discord",
                    "phase": "active",
                    "changed": true,
                    "micStore": {
                        "opened": true,
                        "total": large_entry_count + 1,
                        "entryCount": large_entry_count + 1,
                        "entries": all_entries,
                    },
                    "windowTitle": window_title,
                }
            })
            .to_string(),
            // 未知の版（v != 2）は落とす。
            json!({
                "v": unknown_ver,
                "at": "2026-06-15T12:00:04.000Z",
                "level": "info",
                "source": "app",
                "event": "app.exit",
                "fields": { "reason": "trayQuit", "leak": api_key.clone() }
            })
            .to_string(),
            // 未知のイベント名は落とす。
            json!({
                "v": LINE_VERSION,
                "at": "2026-06-15T12:00:05.000Z",
                "level": "info",
                "source": "app",
                "event": "unknown.custom.event",
                "fields": { "leak": window_title }
            })
            .to_string(),
            // 書き込み途中の破損 JSON 行は落とす。
            format!("{{\"v\":2,\"event\":\"app.exit\",\"partial\":\"{api_key}"),
        ];
        let raw_content = format!("{}\n", lines.join("\n"));
        fs::write(&log_path, &raw_content).unwrap();

        let settings = Settings {
            language: secret_lang.to_string(),
            transcription_provider: TranscriptionProvider::Custom,
            transcription_base_url: transcription_url.clone(),
            transcription_model: transcription_model.to_string(),
            claude_model: secret_model.to_string(),
            companion_model: secret_model.to_string(),
            input_device_id: Some(mic_id_canary.to_string()),
            my_name: my_name_canary.to_string(),
            ..Settings::default()
        };
        let env = Environment {
            app_version: "0.5.11".to_string(),
            os: "Windows 11 Pro".to_string(),
            os_build: Some("26100.2314".to_string()),
            arch: "x86_64".to_string(),
            created_at: "2026-06-15T12:00:00.000Z".to_string(),
            verbose_until: None,
            settings: Some(SafeSettings::new(
                &settings,
                Some(&ApiKeyStatus {
                    openai: true,
                    openrouter: true,
                    custom: true,
                    anthropic: true,
                    storage: "memory".to_string(),
                }),
            )),
        };
        let polluted_record = MeetingRecord {
            format: FORMAT.to_string(),
            app_version: "0.5.11".to_string(),
            own_exe: Some(format!(r"C:\Users\{username}\kiroscribe.exe")),
            entries: vec![RecordEntry {
                at: 0,
                previous_at: None,
                signals: RecordedSignals {
                    microphone: Some(RecordedMicrophone {
                        users: vec![RecordedMicUser {
                            app: user_path.clone(),
                            in_use: true,
                            start: None,
                            stop: None,
                        }],
                    }),
                    ..RecordedSignals::default()
                },
                candidates: Vec::new(),
                event: None,
                recording: None,
            }],
            expected: Vec::new(),
            description: format!("{window_title} {api_key}"),
        };

        let (zip_bytes, names) = build_bundle(&BundleInput {
            log_files: &[log_path.clone()],
            environment: &env,
            meeting_record: &polluted_record,
        })
        .expect("ZIP 生成");

        // 原本は一切変更されない（LOG-073）。
        prop_assert_eq!(fs::read_to_string(&log_path).unwrap(), raw_content);
        prop_assert!(names.contains(&README.to_string()));
        prop_assert!(names.contains(&ENVIRONMENT.to_string()));
        prop_assert!(names.contains(&MEETING_RECORD.to_string()));

        let entries = read_zip_entries(&zip_bytes);
        let canaries = [
            username.as_str(),
            private_exe.as_str(),
            api_key.as_str(),
            window_title,
            my_name_canary,
            mic_id_canary,
            transcription_url.as_str(),
            transcription_host,
            transcription_model,
            secret_model,
            secret_lang,
            "秘密の発言本文",
            "unknown.custom.event",
        ];

        // ZIP 内のすべてのファイルに機密・対象外データが残っていないこと。
        for (name, content) in &entries {
            for canary in &canaries {
                prop_assert!(
                    !content.contains(canary),
                    "ZIP 内の {} に禁止文字列 {:?} が残った:\n{}",
                    name,
                    canary,
                    content
                );
            }
        }

        // ログ行の構造検証: 未知版・未知イベント・破損行が除かれ、v:2 の欄順序と値上限非再適用を保つ。
        let (_, bundled_log) = entries
            .iter()
            .find(|(name, _)| name == "logs/kiroscribe-20260615.log")
            .expect("ログファイルが ZIP 内にある");
        let raw_lines: Vec<&str> = bundled_log.lines().collect();
        // 旧形式 1 件 + v:2 3 件 = 4 件のみが残る（未知版・未知イベント・破損行は除外）。
        prop_assert_eq!(raw_lines.len(), 4);
        for raw_line in &raw_lines {
            let line: Value = serde_json::from_str(raw_line).expect("ZIP 内ログは有効 JSON");
            if let Some(v) = line.get("v") {
                prop_assert_eq!(v, &json!(LINE_VERSION));
                let keys = extract_top_level_key_order(raw_line);
                prop_assert_eq!(keys, vec!["v", "at", "level", "source", "event", "fields"]);
            }
            if line.get("event").and_then(Value::as_str) == Some("app.previous_exit_missing") {
                prop_assert!(
                    line.pointer("/fields/osRebooted").is_none(),
                    "非真偽値の osRebooted が残った: {}",
                    line
                );
                prop_assert!(
                    line.pointer("/fields/versionChanged").is_none(),
                    "非真偽値の versionChanged が残った: {}",
                    line
                );
            }
            if line.get("event").and_then(Value::as_str) == Some("app.panic") {
                prop_assert_eq!(line.pointer("/fields/origin"), Some(&json!("external")));
                prop_assert!(line.pointer("/fields/file").is_none());
            }
            if line.get("event").and_then(Value::as_str) == Some("meeting.check") {
                // LOG-073: ZIP 検証では 1,024 値の上限を再適用しない。
                let kept_entries = line
                    .pointer("/fields/micStore/entries")
                    .and_then(Value::as_array)
                    .expect("entries 配列がある");
                prop_assert_eq!(kept_entries.len(), large_entry_count + 1);
                prop_assert!(count_json_values(&line["fields"]) > VALUE_BUDGET);
            }
        }

        // 冪等性: ZIP 出力済みログを再度通しても変わらない。
        let rerun_path = dir.path().join("kiroscribe-20260616.log");
        fs::write(&rerun_path, bundled_log.as_bytes()).unwrap();
        let (zip_bytes_2, _) = build_bundle(&BundleInput {
            log_files: &[rerun_path],
            environment: &env,
            meeting_record: &polluted_record,
        })
        .expect("2 回目 ZIP");
        let entries_2 = read_zip_entries(&zip_bytes_2);
        let (_, bundled_log_2) = entries_2
            .iter()
            .find(|(name, _)| name == "logs/kiroscribe-20260616.log")
            .expect("2 回目ログ");
        prop_assert_eq!(bundled_log_2, bundled_log);
    }
}

// =============================================================================
// 5. 値数上限（1,024）・保護配列・差分比較 stable_fields（LOG-041・LOG-042・LOG-063・LOG-064）
// =============================================================================

proptest! {
    #![proptest_config(prop_config(PURE_CASES, 0x4B49_524F_0205))]

    // [LOG-041][LOG-042][LOG-063][LOG-064]
    // 仕様: docs/spec/log.md LOG-041・LOG-042・LOG-063・LOG-064（値数 1024 上限、保護配列、差分比較の揮発欄除外と micStore.changed 保持）
    #[test]
    fn meeting_check_value_budget_protected_arrays_and_stable_fields(
        entry_count in 1usize..140,
        changed_count in 1usize..5,
        session_count in 1usize..5,
        now_ms_a in 1_781_524_800_000i64..1_781_525_000_000i64,
        now_delta in 1_000i64..60_000i64,
        confirming_a in 0i64..4_000i64,
        confirming_b in 0i64..4_000i64,
        notified_a in 1_000i64..10_000i64,
        notified_b in 10_001i64..50_000i64,
    ) {
        let store = MicStore {
            opened: true,
            entries: (0..entry_count)
                .map(|i| MicEntry {
                    id: format!(r"C:\Program Files\Zoom\zoom-instance-{i:03}.exe"),
                    last_start: 133_000_000_000_000_000 + i as u64,
                    last_stop: Some(133_000_000_000_100_000 + i as u64),
                })
                .collect(),
        };
        let changed_mics: Vec<ChangedMic> = (0..changed_count)
            .map(|i| ChangedMic {
                name: "discord.exe".to_string(),
                location: LocationKind::ProgramFiles,
                start: format!("{}", 100 + i),
                stop: Some("0".to_string()),
            })
            .collect();
        let samples: Vec<CaptureSample> = (0..session_count)
            .map(|i| CaptureSample {
                process: format!(r"C:\Program Files\Vendor\cap{i}.exe"),
                pid: Some((i + 1) as u32),
                state: 1,
            })
            .collect();
        let capture = capture_report(&samples, false, false);
        let browser_a = BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: "zen.exe".to_string(),
                pid: 1,
                started_at: "2026-06-15T09:00:00.000Z".to_string(),
                ended: false,
                hello_version: Some("0.5.11".to_string()),
                tabs: vec![BrowserTabSnap {
                    tab_id: 1,
                    frames: vec![BrowserFrameSnap {
                        frame_id: 0,
                        host: "meet.google.com".to_string(),
                        mic_count: 1,
                        connection_count: 1,
                        notified_at_ms: notified_a,
                    }],
                }],
            }],
        };
        let mut browser_b = browser_a.clone();
        browser_b.processes[0].tabs[0].frames[0].notified_at_ms = notified_b;

        let fields_a = MeetingCheckFields {
            mic_in_use: vec!["zoom.exe".into()],
            verdict: Verdict::DesktopApp,
            app: Some(MeetingApp::Zoom),
            phase: PhaseName::Confirming,
            phase_app: Some(MeetingApp::Zoom),
            confirming_ms: Some(confirming_a),
            store: Some(&store),
            now_ms: Some(now_ms_a),
            changed_mics: &changed_mics,
            changed_total: changed_count,
            consent: None,
            capture: Some(&capture),
            browser: Some(&browser_a),
            slack: None,
            changed: true,
        };
        let raw_val = fields_a.to_raw_value();
        let raw_count = count_json_values(&raw_val);
        let payload_a = fields_a.prepare();
        let val_a = payload_a.as_value();

        // 1. 値数は常に 1,024 以下で、削った配列に null の空枠を残さない（LOG-063）。
        prop_assert!(
            count_json_values(&val_a) <= VALUE_BUDGET,
            "1024 上限を超えた: {}",
            count_json_values(&val_a)
        );
        for ptr in ["/micStore/entries", "/micStore/changed", "/captureSessions/sessions", "/micInUse"] {
            if let Some(arr) = val_a.pointer(ptr).and_then(Value::as_array) {
                prop_assert!(arr.iter().all(|v| !v.is_null()), "{ptr} に null 枠が残った");
            }
        }

        // 2. entries が多すぎて 1,024 を超える場合、保護配列（changed・sessions）は entries より先に削られない。
        if raw_count > VALUE_BUDGET {
            let entries_after = val_a
                .pointer("/micStore/entries")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            prop_assert!(entries_after < entry_count, "entries が削られていない");
            if entries_after > 0 {
                let changed_after = val_a
                    .pointer("/micStore/changed")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let sessions_after = val_a
                    .pointer("/captureSessions/sessions")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                prop_assert_eq!(changed_after, changed_count, "保護配列 micStore.changed が先に削られた");
                prop_assert_eq!(sessions_after, session_count, "保護配列 captureSessions.sessions が先に削られた");
            }
        }

        // 3. stable_fields は最上位 changed・経過秒・confirmingMs・notifiedAtMs の変化で変わらない（LOG-042）。
        let fields_b = MeetingCheckFields {
            mic_in_use: vec!["zoom.exe".into()],
            verdict: Verdict::DesktopApp,
            app: Some(MeetingApp::Zoom),
            phase: PhaseName::Confirming,
            phase_app: Some(MeetingApp::Zoom),
            confirming_ms: Some(confirming_b),
            store: Some(&store),
            now_ms: Some(now_ms_a + now_delta),
            changed_mics: &changed_mics,
            changed_total: changed_count,
            consent: None,
            capture: Some(&capture),
            browser: Some(&browser_b),
            slack: None,
            changed: false,
        };
        let val_b = fields_b.prepare().as_value();
        prop_assert_eq!(stable_fields(&val_a), stable_fields(&val_b));

        // 4. 一方で入れ子の micStore.changed の中身が変わったときは stable_fields も変わる（LOG-042）。
        let mut changed_mics_diff = changed_mics.clone();
        changed_mics_diff[0].start = "999999".to_string();
        let fields_c = MeetingCheckFields {
            mic_in_use: vec!["zoom.exe".into()],
            verdict: Verdict::DesktopApp,
            app: Some(MeetingApp::Zoom),
            phase: PhaseName::Confirming,
            phase_app: Some(MeetingApp::Zoom),
            confirming_ms: Some(confirming_a),
            store: Some(&store),
            now_ms: Some(now_ms_a),
            changed_mics: &changed_mics_diff,
            changed_total: changed_count,
            consent: None,
            capture: Some(&capture),
            browser: Some(&browser_a),
            slack: None,
            changed: true,
        };
        let val_c = fields_c.prepare().as_value();
        prop_assert_ne!(
            stable_fields(&val_a),
            stable_fields(&val_c),
            "micStore.changed の変化が stable_fields で消えた"
        );
    }
}

// =============================================================================
// 6. 画面 IPC 入力と app.panic ソース位置の許可リスト検証（LOG-008・LOG-059・LOG-060・LOG-081）
// =============================================================================

proptest! {
    #![proptest_config(prop_config(IO_CASES, 0x4B49_524F_0206))]

    // [LOG-008][LOG-059][LOG-060][LOG-081]
    // 仕様: docs/spec/log.md LOG-008・LOG-059・LOG-060・LOG-081（UI IPC 許可リスト検証と app.panic ソース位置の限定）
    #[test]
    fn ui_ipc_and_panic_source_allowlist_properties(
        level in prop_oneof!["info", "error", "detail", "debug", ""],
        event in prop_oneof![
            Just("loaded".to_string()),
            Just("ui.loaded".to_string()),
            Just("ui.command_failed".to_string()),
            Just("ui.error".to_string()),
            Just("ui.unhandled_rejection".to_string()),
            "[a-zA-Z0-9._:/ -]{0,40}",
        ],
        command in prop_oneof![
            (0usize..KNOWN_UI_COMMANDS.len()).prop_map(|i| KNOWN_UI_COMMANDS[i].to_string()),
            "[a-zA-Z0-9_./ -]{0,30}",
        ],
        view in prop_oneof!["main", "popup", "companion", "other", "secret-view"],
        file in prop_oneof![
            Just("assets/index-Abc123_45.js".to_string()),
            Just("worker-01.mjs".to_string()),
            Just("assets/sk-secret.js".to_string()),
            Just("../secret.js".to_string()),
            Just(r"C:\Users\CanaryUser\app\index.js".to_string()),
            Just("assets/index.js?token=sk-1234".to_string()),
            ".{0,40}",
        ],
        line_no in 0u64..1000,
        panic_path in prop_oneof![
            Just("crates/core/src/meetings.rs".to_string()),
            Just(r"crates\core\src\debug_log.rs".to_string()),
            Just("crates/meeting-host/src/main.rs".to_string()),
            Just("src-tauri/src/meeting_watch.rs".to_string()),
            Just("crates/core/src/../secrets.rs".to_string()),
            Just("crates/core/src//meetings.rs".to_string()),
            Just("crates/core/src/sk-leak.rs".to_string()),
            Just("crates/core/src/readme.txt".to_string()),
            Just(r"C:\Users\CanaryUser\.cargo\registry\foo.rs".to_string()),
            Just("/home/CanaryUser/other/lib.rs".to_string()),
            ".{0,50}",
        ],
        api_key in arb_api_key_token(),
        username in arb_username(),
    ) {
        let canary_msg = format!("secret error {api_key} C:\\Users\\{username}\\notes.db");
        let ipc_fields = json!({
            "view": view,
            "command": command,
            "kind": "typeError",
            "file": file,
            "line": line_no,
            "message": canary_msg,
            "error": canary_msg,
            "stack": format!("at C:\\Users\\{username}\\secret.ts:10"),
        });

        let ev = LogEvent::from_ui_ipc(&level, &event, Some(ipc_fields));
        let normalized_event = if event.starts_with("ui.") {
            event.clone()
        } else {
            format!("ui.{event}")
        };
        let is_allowed_ui = matches!(
            normalized_event.as_str(),
            "ui.loaded" | "ui.command_failed" | "ui.error" | "ui.unhandled_rejection"
        );

        let dir = tempfile::tempdir().expect("一時ディレクトリ");
        let log = DebugLog::open(dir.path()).expect("ログ開始");
        let at = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        log.record_at(at, ev);
        let text = fs::read_to_string(&log.files()[0]).expect("ログ読込");
        let parsed: Value = serde_json::from_str(text.trim()).expect("JSON");

        // 自由記述エラー・API キー・利用者名は UI IPC から一切ログへ入らない（LOG-008・LOG-059・LOG-060）。
        prop_assert!(!text.contains(&api_key), "UI IPC ログに API キーが残った: {text}");
        prop_assert!(!text.contains(&username), "UI IPC ログに利用者名が残った: {text}");

        if !is_allowed_ui {
            prop_assert_eq!(&parsed["event"], &json!("ui.invalid-event-name"));
            prop_assert!(parsed.get("fields").is_none());
        } else {
            prop_assert_eq!(&parsed["event"], &json!(normalized_event));
            if normalized_event == "ui.command_failed" {
                let recorded_cmd = parsed["fields"]["command"].as_str().unwrap();
                prop_assert!(
                    recorded_cmd == "other" || KNOWN_UI_COMMANDS.contains(&recorded_cmd),
                    "未知コマンド名が許可された: {recorded_cmd}"
                );
            }
            if normalized_event == "ui.error" {
                match parsed["fields"].get("file").and_then(Value::as_str) {
                    Some(f) => {
                        prop_assert!(is_safe_bundle_asset(f));
                        if let Some(ln) = parsed["fields"].get("line").and_then(Value::as_u64) {
                            prop_assert!(ln > 0);
                        }
                    }
                    None => {
                        prop_assert!(
                            parsed["fields"].get("line").is_none(),
                            "file が無いのに line が記録された: {text}"
                        );
                    }
                }
            }
        }

        // sanitize_app_source_file と app.panic の整合・冪等性（LOG-081）。
        let sanitized_src = sanitize_app_source_file(&panic_path);
        if let Some(ref s) = sanitized_src {
            prop_assert!(
                s.starts_with("crates/core/src/")
                    || s.starts_with("crates/meeting-host/src/")
                    || s.starts_with("src-tauri/src/")
            );
            prop_assert!(s.ends_with(".rs"));
            prop_assert!(!s.contains("..") && !s.contains("//") && !s.contains('\\'));
            prop_assert_eq!(sanitize_app_source_file(s), Some(s.clone()));
        }

        let panic_dir = tempfile::tempdir().expect("パニック一時ディレクトリ");
        let panic_log = DebugLog::open(panic_dir.path()).expect("パニックログ");
        panic_log.record_at(
            at,
            LogEvent::AppPanic {
                thread: PanicThreadKind::Other,
                origin: PanicOrigin::App,
                file: Some(panic_path.clone()),
                line: Some(12),
                col: Some(3),
                active_work: Vec::new(),
            },
        );
        let panic_text = fs::read_to_string(&panic_log.files()[0]).expect("パニックログ読込");
        let panic_val: Value = serde_json::from_str(panic_text.trim()).expect("JSON");
        if let Some(expected_file) = sanitized_src {
            prop_assert_eq!(&panic_val["fields"]["origin"], &json!("app"));
            prop_assert_eq!(&panic_val["fields"]["file"], &json!(expected_file));
        } else {
            prop_assert_eq!(&panic_val["fields"]["origin"], &json!("external"));
            prop_assert!(panic_val["fields"].get("file").is_none());
            prop_assert!(panic_val["fields"].get("line").is_none());
            prop_assert!(panic_val["fields"].get("col").is_none());
        }
    }
}

// =============================================================================
// 7. 記録側が書いた v:2 ログ行の ZIP 検証往復一致（LOG-073）
// =============================================================================

/// `LogEvent` の種類の名前の配列と、出来事から名前を返す関数を、同じ並びから作る。
/// `match` はワイルドカードを持たないため、種類を足して並びに足さないとコンパイルが失敗する。
macro_rules! log_event_names {
    ($($name:ident),* $(,)?) => {
        const LOG_EVENT_NAMES: &[&str] = &[$(stringify!($name)),*];

        fn log_event_name(event: &LogEvent) -> &'static str {
            match event {
                $(LogEvent::$name { .. } => stringify!($name),)*
            }
        }
    };
}

log_event_names!(
    AppStarted,
    AppStartFailed,
    AppRestartedAfterUpdate,
    AppExit,
    AppSessionEnding,
    AppPanic,
    AppPreviousExitMissing,
    TraySaveFailed,
    SettingsMigrationFailed,
    LogFileFull,
    LogVerboseStarted,
    LogVerboseStopped,
    LogVerboseEnded,
    LogBundleSaving,
    LogSubmitStart,
    LogSubmitDone,
    LogSubmitFailed,
    UpdateChecked,
    UpdateSelfChecked,
    UpdateAutoDecision,
    UpdateInstalling,
    UpdateInstallPostponed,
    UpdateCheckFailed,
    UpdateDownloadFailed,
    UpdateInstallFailed,
    RecordingDevicesFailed,
    RecordingStarted,
    RecordingStartFailed,
    RecordingPaused,
    RecordingResumed,
    RecordingStopping,
    RecordingStopped,
    RecordingStreamRebuilt,
    RecordingError,
    RecordingCheck,
    RecordingCheckAnswered,
    TranscriptionStarted,
    TranscriptionFinished,
    TranscriptionRecovered,
    TranscriptionFailed,
    TranscriptionResult,
    AiStarted,
    AiFinished,
    AiCancelled,
    AiFailed,
    ModelsFetched,
    ModelsFetchFailed,
    CompanionStarted,
    CompanionFinished,
    CompanionFailed,
    IndexFileWriteFailed,
    IndexOpenFailed,
    BrowserReadStarted,
    BrowserReadFinished,
    CompanionSuggested,
    CompanionStopped,
    CompanionWindowState,
    CompanionWindowFailed,
    CompanionWindowProtection,
    MeetingHostRegisterFailed,
    MeetingHostCleanupRemoved,
    MeetingHostCleanupDeferred,
    MeetingHostCleanupFailed,
    MeetingCheck,
    MeetingSlackSwitched,
    MeetingSlackLogSwitched,
    MeetingStarted,
    MeetingCaptureOnlyCleared,
    MeetingEnded,
    MeetingAutoRecordEnabled,
    MeetingAutoRecordDeferred,
    MeetingAutoRecordDeferCancelled,
    MeetingAutoRecordConfirming,
    MeetingAutoRecordConfirmWithdrawn,
    MeetingAutoRecordConfirmIgnored,
    MeetingAutoRecordStarted,
    MeetingAutoRecordSkipped,
    MeetingAutoStop,
    MeetingAutoStopSkipped,
    UiLoaded,
    UiCommandFailed,
    UiError,
    UiUnhandledRejection,
    UiInvalidEventName,
);

proptest! {
    #![proptest_config(prop_config(IO_CASES, 0x4B49_524F_0207))]

    // [LOG-073]
    // 仕様: docs/spec/log.md LOG-073（記録側が書いた v:2 の正しい行は、ZIP の検証で欄が落ちず値も変わらない）
    #[test]
    fn log_event_v2_bundle_roundtrip_preserves_all_fields(
        os_desc in prop_oneof![
            Just("Windows 11 Pro".to_string()),
            (94usize..105).prop_map(|n| format!("{} sk- extra", "x".repeat(n))),
            ".{0,120}",
        ],
        hello_version in prop_oneof![
            Just(Some("0.5.11".to_string())),
            Just(Some("1".to_string())),
            Just(Some("1.0.0-beta.1".to_string())),
            (33usize..=64).prop_map(|n| Some(format!("1.{}", "0".repeat(n - 2)))),
            Just(Some("bad version".to_string())),
            Just(None),
        ],
        installed_entry_name in prop_oneof![
            Just(r"C:\Program Files\Vendor\Tool.exe".to_string()),
            Just(r"C:\Program Files\Vendor\MyApp_abcdefghijklm".to_string()),
            Just(r"C:\Program Files\Vendor\MyApp_abcdefghijklm.exe".to_string()),
            Just("DevSample.MeetApp_abcdefghijklm".to_string()),
        ],
        app in arb_meeting_app(),
    ) {
        let dir = tempfile::tempdir().expect("一時ディレクトリ作成");
        let log = DebugLog::open(dir.path()).expect("ログ開始");
        let at = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let note_id = SafeNoteId::from_raw("11111111-2222-4333-8444-555555555555");
        let diag = ErrorDiagnostic {
            kind: ErrorKind::Api,
            service: Some(ServiceName::Openai),
            status: Some(429),
            sqlite_code: Some(13),
            io_kind: Some(IoErrorKind::TimedOut),
            os_error: Some(10060),
            audio_op: Some(AudioOp::OpenMic),
            audio_error_kind: Some(AudioErrorKind::DeviceBusy),
        };

        let store = MicStore {
            opened: true,
            entries: vec![MicEntry {
                id: installed_entry_name.clone(),
                last_start: 133_000_000_000_000_000,
                last_stop: Some(0),
            }],
        };
        let changed = vec![ChangedMic {
            name: safe_app_name(&installed_entry_name),
            location: location(&installed_entry_name),
            start: "133000000000000000".to_string(),
            stop: Some("0".to_string()),
        }];
        let capture = capture_report(
            &[CaptureSample {
                process: installed_entry_name.clone(),
                pid: Some(42),
                state: 1,
            }],
            false,
            false,
        );
        let browser = BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: "zen.exe".to_string(),
                pid: 10,
                started_at: "2026-06-15T09:00:00.000Z".to_string(),
                ended: false,
                hello_version: hello_version.clone(),
                tabs: vec![BrowserTabSnap {
                    tab_id: 1,
                    frames: vec![BrowserFrameSnap {
                        frame_id: 0,
                        host: "meet.google.com".to_string(),
                        mic_count: 1,
                        connection_count: 1,
                        notified_at_ms: 10_000,
                    }],
                }],
            }],
        };
        let meeting_check = MeetingCheckFields {
            mic_in_use: vec![installed_entry_name.as_str().into()],
            verdict: Verdict::BrowserTab,
            app: Some(app),
            phase: PhaseName::Active,
            phase_app: Some(app),
            confirming_ms: Some(2_000),
            store: Some(&store),
            now_ms: Some(1_781_524_800_000),
            changed_mics: &changed,
            changed_total: 1,
            consent: None,
            capture: Some(&capture),
            browser: Some(&browser),
            slack: Some(SlackLogFields {
                mode: "log",
                reason: None,
                line_kind: Some("huddleState"),
                line_at: Some("[06/15/26, 12:00:00:000]".to_string()),
                huddle_state: Some("STARTED".to_string()),
                room: Some("join"),
                slack_running_before_join: true,
            }),
            changed: true,
        }
        .prepare();

        let expected_version = hello_version.as_deref().filter(|v| *v != "bad version");
        let fields = meeting_check.as_value();
        prop_assert_eq!(
            fields.pointer("/browser/processes/0/helloVersion").and_then(Value::as_str),
            expected_version
        );
        for key in ["phase", "verdict", "micInUse", "captureSessions", "browser", "slack"] {
            prop_assert!(!fields[key].is_null(), "meeting.check に {} が無い", key);
        }

        let events = vec![
            LogEvent::AppStarted {
                app_version: "0.5.11".to_string(),
                os: os_desc,
                os_build: Some("26100.2314".to_string()),
                arch: "x86_64",
                autostart: true,
            },
            LogEvent::AppStartFailed {
                op: StartupOp::DbOpen,
                target: StartupTarget::Database,
                file: Some(AppFixedFile::KiroscribeDb),
                diagnostic: diag.clone(),
            },
            LogEvent::AppRestartedAfterUpdate {
                kind: RestartKind::Auto,
            },
            LogEvent::AppExit {
                reason: Some(ExitReason::TrayQuit),
            },
            LogEvent::AppSessionEnding {
                phase: SessionEndPhase::Query,
                kind: SessionEndKind::Shutdown,
                logoff: false,
                close_app: false,
                critical: false,
            },
            LogEvent::AppPanic {
                thread: PanicThreadKind::Main,
                origin: PanicOrigin::App,
                file: Some("crates/core/src/meetings.rs".to_string()),
                line: Some(12),
                col: Some(3),
                active_work: vec![ActiveWorkKind::Recording],
            },
            LogEvent::AppPreviousExitMissing {
                prev_started_at: Some("2026-06-15T10:00:00.000Z".to_string()),
                last_event: Some("meeting.started".to_string()),
                last_event_at: Some("2026-06-15T11:00:00.000Z".to_string()),
                active_work: vec![ActiveWorkKind::Enhance],
                os_rebooted: Some(true),
                had_panic: false,
                had_session_ending: false,
                version_changed: Some(false),
            },
            LogEvent::TraySaveFailed { diagnostic: diag.clone() },
            LogEvent::SettingsMigrationFailed { diagnostic: diag.clone() },
            LogEvent::LogFileFull,
            LogEvent::LogVerboseStarted {
                until_ms: Some(1_781_611_200_000),
            },
            LogEvent::LogVerboseStopped,
            LogEvent::LogVerboseEnded {
                until_ms: 1_781_611_200_000,
            },
            LogEvent::LogBundleSaving,
            LogEvent::LogSubmitStart { bytes: 1024 },
            LogEvent::LogSubmitDone {
                id: "11111111-2222-4333-8444-555555555555".to_string(),
                bytes: 1024,
            },
            LogEvent::LogSubmitFailed {
                kind: SubmitFailureKind::Timeout,
                status: Some(504),
                os_error: Some(10060),
            },
            LogEvent::UpdateChecked {
                current: "0.5.11".to_string(),
                available: Some("0.5.12".to_string()),
            },
            LogEvent::UpdateAutoDecision {
                install: false,
                reason: AutoDecisionReason::Recording,
                auto: true,
                downloaded: true,
                downloading: false,
                recording: true,
                ai_busy: false,
                window_known: true,
                window_visible: Some(false),
                popup_open: false,
                version_skipped: false,
                version: Some("0.5.12".to_string()),
            },
            LogEvent::UpdateSelfChecked {
                version: "0.5.11".to_string(),
                refusal: None,
            },
            LogEvent::UpdateInstalling {
                auto: true,
                from: "0.5.11".to_string(),
                to: "0.5.12".to_string(),
            },
            LogEvent::UpdateInstallPostponed {
                auto: false,
                reason: UpdatePostponeReason::AiBusy,
            },
            LogEvent::UpdateCheckFailed {
                current: "0.5.11".to_string(),
                version: Some("0.5.12".to_string()),
                kind: UpdateFailureKind::Network,
                cause: UpdateFailureCause::Timeout,
                status: None,
                io_kind: Some(IoErrorKind::TimedOut),
                os_error: Some(10060),
            },
            LogEvent::UpdateDownloadFailed {
                current: "0.5.11".to_string(),
                version: Some("0.5.12".to_string()),
                auto: true,
                kind: UpdateFailureKind::Signature,
                cause: UpdateFailureCause::SignedVersionMismatch,
                status: Some(200),
                io_kind: None,
                os_error: None,
            },
            LogEvent::UpdateInstallFailed {
                current: "0.5.11".to_string(),
                version: Some("0.5.12".to_string()),
                auto: false,
                kind: UpdateFailureKind::Other,
                cause: UpdateFailureCause::Other,
                status: None,
                io_kind: Some(IoErrorKind::PermissionDenied),
                os_error: Some(5),
            },
            LogEvent::RecordingDevicesFailed { diagnostic: diag.clone() },
            LogEvent::RecordingStarted {
                note_id: note_id.clone(),
                auto: Some(app),
                mic_selected: true,
                system_audio: true,
                sources: vec![Speaker::Me, Speaker::Them],
                transcription_provider: TranscriptionProvider::OpenAi,
                transcription_model: "whisper-1".into(),
                language: "ja",
            },
            LogEvent::RecordingStartFailed {
                note_id: note_id.clone(),
                auto: Some(app),
                op: RecordingStartOp::StartSession,
                diagnostic: diag.clone(),
            },
            LogEvent::RecordingPaused {
                note_id: note_id.clone(),
            },
            LogEvent::RecordingResumed {
                note_id: note_id.clone(),
            },
            LogEvent::RecordingStopping {
                note_id: note_id.clone(),
                auto: Some(app),
                elapsed_ms: 60_000,
                reason: StopReasonKind::MeetingEnded,
            },
            LogEvent::RecordingStopped {
                note_id: note_id.clone(),
                finish_ms: 1_200,
                transcribed: 5,
                transcription_failed: 1,
                transcription_retried: 1,
                transcription_total_ms: 4_000,
                transcription_max_ms: 1_000,
            },
            LogEvent::RecordingStreamRebuilt {
                note_id: note_id.clone(),
                speaker: Speaker::Me,
                reason: StreamRebuildReason::StreamInvalidated,
                ok: true,
                audio_error_kind: Some(AudioErrorKind::StreamInvalidated),
                os_error: Some(1),
            },
            LogEvent::RecordingError {
                note_id: note_id.clone(),
                report: RecordingErrorReport::from_diagnostic(
                    RecordingErrorKind::TranscriptionFailed,
                    Some(Speaker::Me),
                    diag.clone(),
                ),
            },
            LogEvent::RecordingCheck {
                note_id: note_id.clone(),
                auto: Some(app),
                action: RecordingCheckAction::AskMeetingGone,
                meeting_detected: true,
            },
            LogEvent::RecordingCheckAnswered {
                note_id: note_id.clone(),
                keep: true,
            },
            LogEvent::TranscriptionStarted {
                note_id: note_id.clone(),
                bytes: 32_000,
            },
            LogEvent::TranscriptionFinished {
                note_id: note_id.clone(),
                ms: 450,
                chars: 28,
            },
            LogEvent::TranscriptionRecovered {
                note_id: note_id.clone(),
                attempt: 2,
                ms: 450,
                bytes: 32_000,
            },
            LogEvent::TranscriptionFailed {
                attempt: 1,
                max_attempts: 3,
                will_retry: true,
                note_id: note_id.clone(),
                ms: 900,
                bytes: 32_000,
                diagnostic: diag.clone(),
            },
            LogEvent::TranscriptionResult {
                note_id: note_id.clone(),
                speaker: Speaker::Them,
                started_at: 0,
                ended_at: 3_000,
                chars: 12,
                prompt_chars: 80,
                dropped: Some(TranscriptDrop::Empty),
            },
            LogEvent::AiStarted {
                kind: AiTaskKind::Enhance,
                note_id: note_id.clone(),
                model: "claude-sonnet-5-5".into(),
            },
            LogEvent::AiFinished {
                kind: AiTaskKind::Enhance,
                note_id: note_id.clone(),
                ms: 2_000,
            },
            LogEvent::AiCancelled {
                kind: AiTaskKind::Chat,
                note_id: note_id.clone(),
                ms: 300,
            },
            LogEvent::AiFailed {
                kind: AiTaskKind::Chat,
                note_id: note_id.clone(),
                ms: 500,
                diagnostic: diag.clone(),
            },
            LogEvent::ModelsFetched {
                provider: Provider::OpenAi,
                ms: 800,
                count: 3,
            },
            LogEvent::ModelsFetchFailed {
                provider: Provider::Anthropic,
                ms: 900,
                diagnostic: diag.clone(),
            },
            LogEvent::CompanionStarted {
                op: AiOperation::Judge,
            },
            LogEvent::CompanionFinished {
                op: AiOperation::Select,
                outcome: CompanionOutcome::Found,
            },
            LogEvent::CompanionFailed {
                op: AiOperation::Judge,
                diagnostic: diag.clone(),
            },
            LogEvent::IndexFileWriteFailed {
                op: IndexFileOp::Upsert,
                source: None,
                diagnostic: diag.clone(),
            },
            LogEvent::IndexFileWriteFailed {
                op: IndexFileOp::Remove,
                source: None,
                diagnostic: diag.clone(),
            },
            LogEvent::IndexFileWriteFailed {
                op: IndexFileOp::Upsert,
                source: Some(IndexSource::Note),
                diagnostic: diag.clone(),
            },
            LogEvent::IndexOpenFailed { diagnostic: diag },
            LogEvent::BrowserReadStarted { profiles: 2 },
            LogEvent::BrowserReadFinished {
                history: 120,
                bookmarks: 34,
                missing: 1,
                unopenable: 2,
                writing: 3,
                copy_failed: 5,
                unsupported: 4,
            },
            LogEvent::CompanionSuggested,
            LogEvent::CompanionStopped {
                reason: CompanionStopReason::Limit,
            },
            LogEvent::CompanionWindowState {
                state: CompanionWindowStateKind::Pill,
                trigger: CompanionWindowTrigger::Found,
                found_count: 2,
            },
            LogEvent::CompanionWindowFailed {
                kind: CompanionWindowFailureKind::Runtime,
                os_error: Some(12),
            },
            LogEvent::CompanionWindowProtection {
                status: ContentProtectionStatus::Applied,
                os_error: None,
            },
            LogEvent::MeetingHostRegisterFailed {
                op: HostOp::WriteManifest,
                kind: HostFailureKind::PermissionDenied,
            },
            LogEvent::MeetingHostCleanupRemoved {
                versions: vec!["0.5.10".to_string()],
            },
            LogEvent::MeetingHostCleanupDeferred {
                versions: vec![DeferredHostEntry {
                    version: "0.5.10".to_string(),
                    kind: HostFailureKind::Busy,
                }],
            },
            LogEvent::MeetingHostCleanupFailed {
                version: Some("0.5.10".to_string()),
                op: Some(HostOp::RemoveOldHost),
                kind: HostFailureKind::Other,
            },
            LogEvent::MeetingCheck(meeting_check),
            LogEvent::MeetingSlackSwitched {
                mode: SlackMode::Microphone,
                reason: Some(SlackFallbackReason::MicWhileIdle),
            },
            LogEvent::MeetingSlackLogSwitched { location: SlackLogLocation::Store },
            LogEvent::MeetingSlackLogSwitched { location: SlackLogLocation::Msix },
            LogEvent::MeetingSlackLogSwitched { location: SlackLogLocation::Regular },
            LogEvent::MeetingStarted {
                app,
                capture_only: true,
            },
            LogEvent::MeetingCaptureOnlyCleared { app },
            LogEvent::MeetingEnded { app },
            LogEvent::MeetingAutoRecordEnabled {
                current_meeting: Some(app),
                capture_only: Some(false),
            },
            LogEvent::MeetingAutoRecordDeferred { app },
            LogEvent::MeetingAutoRecordDeferCancelled {
                app,
                reason: DeferCancelReason::MeetingEnded,
            },
            LogEvent::MeetingAutoRecordConfirming {
                app,
                request_id: 7,
            },
            LogEvent::MeetingAutoRecordConfirmWithdrawn {
                request_id: 7,
                reason: ConfirmWithdrawReason::Timeout,
            },
            LogEvent::MeetingAutoRecordConfirmIgnored {
                request_id: 7,
                reason: ConfirmIgnoreReason::StaleRequest,
            },
            LogEvent::MeetingAutoRecordStarted {
                app,
                note_id: note_id.clone(),
            },
            LogEvent::MeetingAutoRecordSkipped {
                app,
                reason: AutoRecordSkipReason::StartFailed,
                diagnostic: Some(diag),
            },
            LogEvent::MeetingAutoStop {
                app,
                note_id: note_id.clone(),
            },
            LogEvent::MeetingAutoStopSkipped {
                app,
                reason: AutoStopSkipReason::OtherMeeting,
                recording: Some(MeetingApp::Zoom),
            },
            LogEvent::UiLoaded {
                view: UiView::Main,
            },
            LogEvent::UiCommandFailed {
                command: "start_recording",
                kind: UiCommandErrorKind::Unknown,
            },
            LogEvent::UiError {
                view: UiView::Popup,
                kind: UiErrorKind::TypeError,
                file: Some("assets/index-Abc123.js".to_string()),
                line: Some(42),
            },
            LogEvent::UiUnhandledRejection {
                view: UiView::Companion,
                kind: UiErrorKind::Unknown,
            },
            LogEvent::UiInvalidEventName { level: Level::Error },
        ];

        // 一覧は、全種類の出来事を 1 件以上含む。
        let listed: HashSet<&str> = events.iter().map(log_event_name).collect();
        let missing: Vec<&str> = LOG_EVENT_NAMES
            .iter()
            .copied()
            .filter(|name| !listed.contains(name))
            .collect();
        prop_assert!(missing.is_empty(), "一覧に無い LogEvent の種類: {missing:?}");

        let event_count = events.len();
        log.set_verbose_until(Some(at.timestamp_millis() + 60_000));
        for ev in events {
            log.record_at(at, ev);
        }
        let log_file = log.files()[0].clone();
        let written_text = fs::read_to_string(&log_file).expect("書込ログ読込");
        let written_values: Vec<Value> = written_text
            .lines()
            .map(|l| serde_json::from_str(l).expect("書込 JSON"))
            .collect();

        let env = Environment {
            app_version: "0.5.11".to_string(),
            os: "Windows 11 Pro".to_string(),
            os_build: Some("26100.2314".to_string()),
            arch: "x86_64".to_string(),
            created_at: "2026-06-15T12:00:00.000Z".to_string(),
            verbose_until: None,
            settings: None,
        };
        let empty_record = MeetingRecord {
            format: FORMAT.to_string(),
            app_version: "0.5.11".to_string(),
            own_exe: None,
            entries: Vec::new(),
            expected: Vec::new(),
            description: String::new(),
        };
        let (zip_bytes, _) = build_bundle(&BundleInput {
            log_files: &[log_file],
            environment: &env,
            meeting_record: &empty_record,
        })
        .expect("ZIP 生成");
        let entries = read_zip_entries(&zip_bytes);
        let (_, bundled_log) = entries
            .iter()
            .find(|(name, _)| name.starts_with("logs/kiroscribe-"))
            .expect("ZIP 内ログ");
        let bundled_values: Vec<Value> = bundled_log
            .lines()
            .map(|l| serde_json::from_str(l).expect("ZIP 内 JSON"))
            .collect();

        prop_assert_eq!(written_values.len(), event_count);
        let check = written_values.iter().find(|line| line["event"] == "meeting.check").unwrap();
        prop_assert_eq!(&check["fields"], &fields);
        prop_assert_eq!(bundled_values.len(), written_values.len());
        for (idx, (expected, actual)) in written_values.iter().zip(bundled_values.iter()).enumerate() {
            prop_assert_eq!(
                actual,
                expected,
                "行 {} ({}) で ZIP 検証により欄または値が変化した",
                idx,
                expected.get("event").and_then(Value::as_str).unwrap_or("?")
            );
        }
    }
}
