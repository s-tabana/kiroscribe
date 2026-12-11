use std::sync::{Arc, Mutex, MutexGuard};

use kiroscribe_core::secrets::SecretStore;
use kiroscribe_core::Database;

/// アプリ全体で共有する状態。
pub struct AppState {
    db: Arc<Mutex<Database>>,
    pub secrets: Box<dyn SecretStore>,
    /// 設定の保存と索引などへの反映を、保存順に行う。
    pub(crate) settings_save: tokio::sync::Mutex<()>,
    pub log_submission: tokio::sync::Mutex<()>,
}

impl AppState {
    pub fn new(db: Database, secrets: Box<dyn SecretStore>) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            secrets,
            settings_save: tokio::sync::Mutex::new(()),
            log_submission: tokio::sync::Mutex::new(()),
        }
    }

    /// DB をロックして返す。別スレッドがパニックしてもデータ自体は使えるため、毒化は無視する。
    pub fn db(&self) -> MutexGuard<'_, Database> {
        self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(windows)]
    pub(crate) fn shared_db(&self) -> Arc<Mutex<Database>> {
        Arc::clone(&self.db)
    }
}
