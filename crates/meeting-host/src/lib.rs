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
    cleanup_old_hosts, cleanup_should_log, install_bundled_host, register, uninstall,
    uninstall_installed_host, DeferredHost, FailedHost, HostCleanup,
};
pub use message::{consume, Message, MAX_MESSAGE_BYTES};
pub use process::{current_browser, BrowserProcess};
pub use registry::REGISTRY_OP_CODES;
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
    #[error("{text}")]
    Message {
        op: &'static str,
        kind: &'static str,
        text: &'static str,
    },
    #[error("{what}（{kind_label}）")]
    Failed {
        op: &'static str,
        kind: &'static str,
        what: &'static str,
        kind_label: &'static str,
    },
}

impl HostError {
    pub fn message(text: &'static str) -> Self {
        Self::with_codes("host", "other", text)
    }

    pub(crate) fn with_codes(op: &'static str, kind: &'static str, text: &'static str) -> Self {
        Self::Message { op, kind, text }
    }

    /// ログに記録するための、操作と失敗種類の固定名。エラー文やパスは含めない。
    pub fn log_codes(&self) -> (&'static str, &'static str) {
        match self {
            Self::Message { op, kind, .. } | Self::Failed { op, kind, .. } => (*op, *kind),
        }
    }
}

fn failed(what: &'static str, err: std::io::Error) -> HostError {
    failed_op("hostIo", what, err)
}

fn failed_op(op: &'static str, what: &'static str, err: std::io::Error) -> HostError {
    let (kind, kind_label) = io_kind_codes(err.kind());
    HostError::Failed {
        op,
        kind,
        what,
        kind_label,
    }
}

fn io_kind_codes(kind: std::io::ErrorKind) -> (&'static str, &'static str) {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::NotFound => ("notFound", "見つからない"),
        ErrorKind::PermissionDenied => ("permissionDenied", "権限がない"),
        ErrorKind::AlreadyExists => ("alreadyExists", "すでにある"),
        ErrorKind::InvalidData => ("invalidData", "形式が違う"),
        _ => ("ioError", "失敗"),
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

/// 値を捨てるときに、フォルダを消す。テストが失敗した場合も、一時フォルダを残さない。
#[cfg(test)]
pub(crate) struct RemoveDir(pub(crate) std::path::PathBuf);

#[cfg(test)]
impl Drop for RemoveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
