//! 設定の「会議の自動検出」が呼ぶコマンド。

use serde_json::json;

use super::super::fixture::Harness;

/// 「拡張機能を入れる」は、Chromium 系のフォルダと Firefox 系の xpi のフォルダを開く。
/// テストではフォルダは開かず、開こうとしたパスの末尾だけを確かめる。
// [MTG-063]
#[test]
fn open_meeting_extension_opens_the_chromium_folder_and_the_signed_xpi_folder() {
    let h = Harness::new();
    let log = h.fixture.file("opened-folders.log");
    let _ = std::fs::remove_file(&log);
    assert_eq!(h.ok("open_meeting_extension", json!({})), json!(null));
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 2, "開くフォルダは 2 つ");
    let chromium = path_names(lines[0]);
    let firefox = path_names(lines[1]);
    assert_eq!(
        chromium.last().copied(),
        Some("browser-extension"),
        "Chromium 系のフォルダ"
    );
    assert_eq!(
        firefox.last().copied(),
        Some("signed"),
        "Firefox 系の xpi のフォルダ"
    );
    assert_eq!(
        firefox.get(firefox.len().saturating_sub(2)).copied(),
        Some("browser-extension"),
        "xpi のフォルダは、拡張機能のフォルダの中"
    );
    let returned = h.ok("get_meeting_signal_status", json!({}));
    let body = returned.to_string();
    assert!(!body.contains('\\'), "状態にパスを入れない");
    assert_eq!(returned["slack"], "log");
}

fn path_names(line: &str) -> Vec<&str> {
    line.split(|ch: char| ch == '/' || ch == '\\')
        .filter(|part| !part.is_empty())
        .collect()
}
