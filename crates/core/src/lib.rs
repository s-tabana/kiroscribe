//! Kiroscribe のコアロジック。Tauri に依存しないため単体でテストできる。

pub mod audio;
pub mod autostart;
pub mod browser_signals;
#[cfg(windows)]
pub mod capture_sessions;
pub mod chat;
pub mod claude;
pub mod companion;
pub mod db;
pub mod debug_bundle;
pub mod debug_log;
mod debug_log_schema;
#[cfg(feature = "e2e")]
pub mod e2e;
pub mod error;
pub mod export;
pub mod help;
pub mod http;
pub mod legacy;
pub mod log_submit;
pub mod meeting_record;
pub mod meeting_status;
pub mod meetings;
pub mod mic_store;
pub mod model_list;
pub mod notes;
pub mod prompts;
pub mod recorder;
pub mod recording_check;
pub mod retry;
pub mod search;
pub mod secrets;
pub mod session;
pub mod settings;
pub mod slack_log;
pub mod sse;
pub mod time;
pub mod transcribe;
pub mod transcript;
pub mod windows_session;

pub use db::Database;
pub use error::{CoreError, Result};

#[cfg(test)]
#[path = "../tests/support/probe.rs"]
mod probe;
#[cfg(test)]
#[path = "../tests/support/requests.rs"]
mod requests;
#[cfg(test)]
#[path = "../tests/support/socket.rs"]
mod socket;
