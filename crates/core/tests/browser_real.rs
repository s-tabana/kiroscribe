//! 本物の Chrome と Edge がテスト用のプロファイルに作った履歴とブックマークを、起動したままで読む。
//! Edge の `History`・`Local State`・`Bookmarks` が、Chrome と同じ形式であることも確かめる。
//!
//! ブラウザの起動を伴うので、環境変数 `KIROSCRIBE_BROWSER_TESTS` があるとき（CI の Windows）だけ確かめる。
//! 使うのは、テストごとに作る架空のプロファイルだけ（利用者のブラウザのデータは読まない）。

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiroscribe_core::search::browser::{
    bookmarks, history, profiles::list_profiles, BrowserKind, BrowserRoots,
};

const WAIT: Duration = Duration::from_secs(90);

/// ブラウザを起動したままにするプログラム。手放すと標準入力を閉じ、ブラウザを終える。
struct Browser(Child);

impl Drop for Browser {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn executable(browser: BrowserKind) -> PathBuf {
    let relative = match browser {
        BrowserKind::Chrome => r"Google\Chrome\Application\chrome.exe",
        BrowserKind::Edge => r"Microsoft\Edge\Application\msedge.exe",
    };
    ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|base| Path::new(&base).join(relative))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{browser:?} が入っていません"))
}

/// 履歴の表と列の名前（値は読まない）。
fn columns(profile: &Path) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    for name in ["History", "History-journal", "History-wal"] {
        let _ = std::fs::copy(profile.join(name), dir.path().join(name));
    }
    let conn = rusqlite::Connection::open(dir.path().join("History")).unwrap();
    ["urls", "keyword_search_terms"]
        .into_iter()
        .map(|table| {
            let mut statement = conn
                .prepare("SELECT name FROM pragma_table_info(?1)")
                .unwrap();
            let names: Vec<String> = statement
                .query_map([table], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            format!("{table}({})", names.join(", "))
        })
        .collect()
}

fn read_running_browser(kind: BrowserKind) {
    if std::env::var_os("KIROSCRIBE_BROWSER_TESTS").is_none() {
        // `eprintln!` の出力は、成功したテストでは表示されないので、標準エラーに直接書く
        writeln!(
            std::io::stderr(),
            "KIROSCRIBE_BROWSER_TESTS があるときだけ、本物の Chrome と Edge で確かめます"
        )
        .unwrap();
        return;
    }
    let local_app_data = tempfile::tempdir().unwrap();
    let roots = BrowserRoots::from_local_app_data(local_app_data.path());
    let user_data = roots.get(kind).unwrap().to_path_buf();
    std::fs::create_dir_all(&user_data).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser_profile.mjs");
    let mut browser = Browser(
        Command::new("node")
            .arg(script)
            .arg(executable(kind))
            .arg(&user_data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("node を起動できません"),
    );
    let mut line = String::new();
    BufReader::new(browser.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let ready: serde_json::Value = serde_json::from_str(&line)
        .unwrap_or_else(|_| panic!("{kind:?} のプロファイルを作れませんでした"));
    let origin = ready["origin"].as_str().unwrap();

    let data = tempfile::tempdir().unwrap();
    let work = data.path().join(history::COPY_DIR);
    let profile = user_data.join("Default");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let expected_history = [
        (format!("{origin}/expense"), "架空の経費の申請"),
        (format!("{origin}/travel"), "架空の出張の手引き"),
    ];
    let expected_bookmark = (
        format!("{origin}/manual"),
        "架空の経費の手順".to_string(),
        "架空の経理".to_string(),
    );
    // ブラウザは、履歴とブックマークを少し遅れてファイルに書く
    let start = Instant::now();
    loop {
        let listed = list_profiles(&roots)
            .into_iter()
            .find(|listing| listing.browser == kind)
            .unwrap();
        let visited = history::read(&profile, &work, now);
        let marked = bookmarks::read(&profile);
        let done = listed.profiles.iter().any(|p| p.dir == "Default")
            && visited.as_ref().is_ok_and(|pages| {
                expected_history.iter().all(|(url, title)| {
                    pages
                        .iter()
                        .any(|p| &p.url == url && p.title == *title && p.visits >= 1)
                })
            })
            && marked.as_ref().is_ok_and(|found| {
                found.pages.iter().any(|p| {
                    (p.url.clone(), p.title.clone(), p.folder.clone()) == expected_bookmark
                })
            });
        if done {
            break;
        }
        assert!(
            start.elapsed() < WAIT,
            "{kind:?}: プロファイル = {listed:?}\n履歴 = {visited:?}\nブックマーク = {marked:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(
        std::fs::read_dir(&work).map_or(0, |entries| entries.count()),
        0,
        "写しを残さない"
    );
    assert!(
        browser.0.try_wait().unwrap().is_none(),
        "起動したままで読んだ"
    );
    let mut files: Vec<String> = std::fs::read_dir(&profile)
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.contains("History") || name.contains("Bookmarks"))
        .collect();
    files.sort();
    println!("{kind:?}: {}", columns(&profile).join(" / "));
    println!("{kind:?}: ファイル = {}", files.join(", "));
}

// [IDX-021]
#[test]
fn chrome_profile_is_read_while_the_browser_is_running() {
    read_running_browser(BrowserKind::Chrome);
}

// [IDX-021]
#[test]
fn edge_profile_is_read_while_the_browser_is_running() {
    read_running_browser(BrowserKind::Edge);
}
