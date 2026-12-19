//! 外部 API 用の HTTP クライアント。

use std::sync::Mutex;
use std::time::Duration;

use crate::error::Result;

/// 接続を打ち切るまでの時間
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 共通設定の reqwest クライアント。プロキシは環境変数と OS の設定に従う。
pub fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("Kiroscribe/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(Into::into)
}

/// 最初の通信時に HTTP クライアントを初期化する保持器。
/// 初期化に失敗した場合は panic せずにエラーを返し、次回の呼び出しで再試行する。
#[derive(Default)]
pub(crate) struct LazyClient {
    client: Mutex<Option<reqwest::Client>>,
}

impl LazyClient {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get_or_init(&self) -> Result<reqwest::Client> {
        self.get_or_init_with(client)
    }

    fn get_or_init_with(
        &self,
        build: impl FnOnce() -> Result<reqwest::Client>,
    ) -> Result<reqwest::Client> {
        let mut slot = self.client.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = slot.as_ref() {
            return Ok(existing.clone());
        }
        let built = build()?;
        *slot = Some(built.clone());
        Ok(built)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CoreError;

    #[test]
    fn lazy_client_returns_build_error_and_retries_next_call() {
        let lazy = LazyClient::new();
        let err = lazy
            .get_or_init_with(|| Err(CoreError::Other("init failed".into())))
            .unwrap_err();
        assert!(err.to_string().contains("init failed"));
        assert!(lazy.get_or_init().is_ok(), "失敗のあとは次回に初期化をやり直す");
    }

    #[test]
    fn lazy_client_recovers_from_poisoned_lock() {
        let lazy = std::sync::Arc::new(LazyClient::new());
        let cloned = std::sync::Arc::clone(&lazy);
        let _ = std::thread::spawn(move || {
            let _guard = cloned.client.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(lazy.get_or_init().is_ok());
    }
}
