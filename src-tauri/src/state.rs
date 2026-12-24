use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use kiroscribe_core::model_list::ModelListState;
use kiroscribe_core::secrets::SecretStore;
use kiroscribe_core::Database;

/// アプリ全体で共有する状態。
pub struct AppState {
    db: Arc<Mutex<Database>>,
    pub secrets: Box<dyn SecretStore>,
    /// 設定の保存と索引などへの反映を、保存順に行う。
    pub(crate) settings_save: tokio::sync::Mutex<()>,
    /// トレイで押した順番。非同期処理が始まる前に採番する。
    tray_revision: AtomicU64,
    pub log_submission: tokio::sync::Mutex<()>,
    /// モデルの一覧の取得の番号（古い取得の応答を保存しないため）。
    pub(crate) model_lists: ModelListState,
}

impl AppState {
    pub fn new(db: Database, secrets: Box<dyn SecretStore>) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            secrets,
            settings_save: tokio::sync::Mutex::new(()),
            tray_revision: AtomicU64::new(0),
            log_submission: tokio::sync::Mutex::new(()),
            model_lists: ModelListState::default(),
        }
    }

    pub(crate) fn next_tray_revision(&self) -> u64 {
        self.tray_revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn tray_revision(&self) -> u64 {
        self.tray_revision.load(Ordering::SeqCst)
    }

    /// DB をロックして返す。別スレッドがパニックしてもデータ自体は使えるため、毒化は無視する。
    pub fn db(&self) -> MutexGuard<'_, Database> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 通信を挟む処理が、応答を保存するときにだけロックするための参照。
    pub(crate) fn db_mutex(&self) -> &Mutex<Database> {
        &self.db
    }

    #[cfg(windows)]
    pub(crate) fn shared_db(&self) -> Arc<Mutex<Database>> {
        Arc::clone(&self.db)
    }
}
