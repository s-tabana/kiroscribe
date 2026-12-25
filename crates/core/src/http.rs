//! 外部 API 用の HTTP クライアント。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::Result;

/// 接続を打ち切るまでの時間
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("Kiroscribe/", env!("CARGO_PKG_VERSION")))
}

/// 共通設定の reqwest クライアント。プロキシは環境変数と OS の設定に従う。
pub fn client() -> Result<reqwest::Client> {
    client_builder().build().map_err(Into::into)
}

/// API キーを付ける外部 API 用の reqwest クライアント。
/// 資格情報や送信内容を最初の接続先にだけ送る。
pub fn api_client() -> Result<reqwest::Client> {
    client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(Into::into)
}

/// 最初の通信時に HTTP クライアントを初期化し、複製した呼び出し元で接続プールと TLS 設定を共有する保持器。
/// 初期化に失敗した場合は panic せずにエラーを返し、次回の呼び出しで再試行する。
#[derive(Clone)]
pub struct SharedClient {
    client: Arc<Mutex<Option<reqwest::Client>>>,
    build: fn() -> Result<reqwest::Client>,
}

impl Default for SharedClient {
    fn default() -> Self {
        Self::with_builder(api_client)
    }
}

impl SharedClient {
    /// API キーを付ける通信用の保持器を作る。
    pub fn new() -> Self {
        Self::default()
    }

    /// GitHub の公開情報を取得する通信用の保持器を作る。
    pub(crate) fn with_redirects() -> Self {
        Self::with_builder(client)
    }

    fn with_builder(build: fn() -> Result<reqwest::Client>) -> Self {
        Self {
            client: Arc::default(),
            build,
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.client
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some()
    }

    pub(crate) fn get_or_init(&self) -> Result<reqwest::Client> {
        self.get_or_init_with(self.build)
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
    fn shared_client_returns_build_error_and_retries_next_call() {
        let shared = SharedClient::new();
        assert!(!shared.is_initialized());
        let err = shared
            .get_or_init_with(|| Err(CoreError::Other("init failed".into())))
            .unwrap_err();
        assert!(err.to_string().contains("init failed"));
        assert!(!shared.is_initialized());
        assert!(
            shared.get_or_init().is_ok(),
            "失敗のあとは次回に初期化をやり直す"
        );
        assert!(shared.is_initialized());
    }

    #[test]
    fn shared_client_clones_share_initialized_state() {
        let first = SharedClient::new();
        let second = first.clone();
        assert!(!second.is_initialized());
        assert!(first.get_or_init().is_ok());
        assert!(
            second.is_initialized(),
            "複製した保持器は同じ初期化済みクライアントを共有する"
        );
    }

    #[test]
    fn shared_client_recovers_from_poisoned_lock() {
        let shared = SharedClient::new();
        let cloned = shared.clone();
        let _ = std::thread::spawn(move || {
            let _guard = cloned.client.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(shared.get_or_init().is_ok());
    }

    /// AI の処理でも、名前解決の失敗と、ストリーミングの応答が途中で止まったときの時間切れを分ける。
    /// 名前の問い合わせはしない。
    // [LOG-085]
    #[tokio::test]
    async fn ai_dns_failures_and_stalled_streams_are_classified() {
        use std::sync::atomic::AtomicBool;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::claude::{ClaudeClient, Effort, MessageRequest, Role, Turn};
        use crate::error::ErrorKind;
        use crate::retry::RetryPolicy;

        struct FailDns;
        impl reqwest::dns::Resolve for FailDns {
            fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(std::future::ready(Err(Box::new(std::io::Error::other(
                    "名前解決に失敗しました",
                ))
                    as Box<dyn std::error::Error + Send + Sync>)))
            }
        }

        async fn stream(
            build: fn() -> Result<reqwest::Client>,
            base_url: &str,
        ) -> (CoreError, String) {
            let request = MessageRequest {
                system: "あなたは議事録係です".into(),
                messages: vec![Turn {
                    role: Role::User,
                    content: "まとめて".into(),
                }],
                max_tokens: 1000,
                effort: Effort::Medium,
            };
            let policy = RetryPolicy {
                max_attempts: 1,
                base_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            };
            let mut received = String::new();
            let err = ClaudeClient::new("sk-ant-test", "claude-opus-5-5")
                .with_http_client(SharedClient::with_builder(build))
                .with_base_url(base_url)
                .stream(
                    &request,
                    &mut |text| received.push_str(text),
                    &AtomicBool::new(false),
                    &policy,
                )
                .await
                .unwrap_err();
            (err, received)
        }

        let (err, _) = stream(
            || Ok(client_builder().no_proxy().dns_resolver(FailDns).build()?),
            "https://example.invalid",
        )
        .await;
        assert_eq!(err.diagnostic().kind, ErrorKind::Dns, "{err}");

        // 文章を 1 つ送った後は、接続を開いたまま何も送らない
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let event = concat!(
                "event: content_block_delta\n",
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"途中"}}"#,
                "\n\n"
            );
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9999\r\n\r\n";
            stream
                .write_all(format!("{head}{event}").as_bytes())
                .await
                .unwrap();
            while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
        });
        let (err, received) = stream(
            || {
                Ok(client_builder()
                    .no_proxy()
                    .read_timeout(Duration::from_secs(1))
                    .build()?)
            },
            &base_url,
        )
        .await;
        assert_eq!(received, "途中", "応答が始まった後に止まる");
        assert_eq!(err.diagnostic().kind, ErrorKind::Timeout, "{err}");
        server.abort();
    }
}
