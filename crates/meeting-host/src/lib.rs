//! 会議のページの通知を受け取る Native Messaging のホストと、その登録。
//!
//! ホストは Kiroscribe の本体とは別の実行ファイルです。
//! 本体は起動のたびにこのライブラリで登録し、アンインストールは同じ削除を使います。

mod ids;
mod install;
mod message;
mod process;
mod registry;
mod store;

pub use install::{
    cleanup_old_hosts, cleanup_should_log, install_bundled_host, register, uninstall, uninstall_installed_host,
    DeferredHost, FailedHost, HostCleanup,
};
pub use message::{consume, Message, MAX_MESSAGE_BYTES};
pub use process::{current_browser, BrowserProcess};
pub use store::{SignalStore, ROTATE_BYTES};

pub const HOST_NAME: &str = "dev.kiroscribe.meeting_signals";
pub const DATA_DIR: &str = "dev.kiroscribe.desktop";
pub const HOST_DIR: &str = "browser-host";
pub const SIGNAL_DIR: &str = "browser-signals";
pub const HOST_EXE_NAME: &str = "kiroscribe-meeting-host.exe";
pub const CHROMIUM_MANIFEST: &str = "chromium.json";
pub const FIREFOX_MANIFEST: &str = "firefox.json";
pub const SIGNALS_FILE: &str = "signals.jsonl";
pub const ROTATED_FILE: &str = "signals.1.jsonl";

/// 登録とホストの失敗。パスは含めません。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HostError {
    #[error("{0}")]
    Message(&'static str),
    #[error("{what}（{kind}）")]
    Failed {
        what: &'static str,
        kind: &'static str,
    },
}

impl HostError {
    pub fn message(text: &'static str) -> Self {
        Self::Message(text)
    }

    /// ログに記録するための、操作と失敗種類の固定名。エラー文やパスは含めない。
    pub fn log_codes(&self) -> (&'static str, &'static str) {
        match self {
            Self::Message(text) => match *text {
                "ホストの版の名前が使えません" => ("validateVersion", "invalidInput"),
                "同梱のホストがありません" => ("locateBundledHost", "notFound"),
                "ホストの置き場所が分かりません" => ("locateHostDir", "notFound"),
                "マニフェストを作れませんでした" => ("buildManifest", "invalidData"),
                _ => ("host", "other"),
            },
            Self::Failed { what, kind } => {
                let op = match *what {
                    "ホストのフォルダを作れませんでした" => "createHostDir",
                    "ホストのフォルダを読めませんでした" => "readHostDir",
                    "ホストを写せませんでした" => "copyHost",
                    "同梱のホストを読めませんでした" => "readBundledHost",
                    "ホストを読めませんでした" => "readHost",
                    "マニフェストのフォルダを作れませんでした" => "createManifestDir",
                    "マニフェストを書けませんでした" => "writeManifest",
                    "マニフェストを消せませんでした" => "removeManifest",
                    "古い版のホストを消せませんでした" => "removeOldHost",
                    "一時ファイルを消せませんでした" => "removeTemp",
                    "登録を読めませんでした" => "readRegistry",
                    "登録先を作れませんでした" => "createRegistryKey",
                    "登録を書けませんでした" => "writeRegistry",
                    "登録を消せませんでした" => "removeRegistry",
                    _ => "hostIo",
                };
                let code = match *kind {
                    "見つからない" => "notFound",
                    "権限がない" => "permissionDenied",
                    "すでにある" => "alreadyExists",
                    "形式が違う" => "invalidData",
                    _ => "ioError",
                };
                (op, code)
            }
        }
    }
}

fn failed(what: &'static str, err: std::io::Error) -> HostError {
    HostError::Failed {
        what,
        kind: kind_label(err.kind()),
    }
}

fn kind_label(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::NotFound => "見つからない",
        ErrorKind::PermissionDenied => "権限がない",
        ErrorKind::AlreadyExists => "すでにある",
        ErrorKind::InvalidData => "形式が違う",
        _ => "失敗",
    }
}

/// いまの時刻を、UTC の `2026-11-29T01:02:03.004Z` の形で返す。
pub fn now_rfc3339_millis() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "kiroscribe-meeting-host-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}
