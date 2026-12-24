//! 大きさの上限と https の限定を付けた取得。`latest.json` と配布物の両方に使う。

use reqwest::{header::ACCEPT, Client, ClientBuilder, Url};
use std::time::Duration;

/// 取得できなかった理由。
#[derive(Debug)]
pub enum FetchError {
    /// 通信の失敗。https でない URL と、https でない転送先もここに入る。
    Http(reqwest::Error),
    /// 成功ではない HTTP の状態コード。
    Status(u16),
    /// 上限を超えた。
    TooLarge,
}

/// 取得に使うクライアントの設定。`https_only` は転送先にも効き、`timeout` は本文の受け取りまでを含む。
///
/// TLS の実装が rustls だけのビルドでは、先に rustls の既定の暗号の実装を設定しておく。設定が無いと panic する。
pub fn client_builder(timeout: Duration, https_only: bool) -> ClientBuilder {
    Client::builder().https_only(https_only).timeout(timeout)
}

/// `limit` バイトを上限に読む。超える分をメモリに加える前に、接続を閉じて止まる。
pub async fn fetch(
    client: &Client,
    url: Url,
    accept: &str,
    limit: usize,
    mut progress: impl FnMut(usize, Option<u64>),
) -> Result<Vec<u8>, FetchError> {
    let mut response = client
        .get(url)
        .header(ACCEPT, accept)
        .send()
        .await
        .map_err(FetchError::Http)?;
    if !response.status().is_success() {
        return Err(FetchError::Status(response.status().as_u16()));
    }
    let total = response.content_length();
    if total.is_some_and(|total| total > limit as u64) {
        return Err(FetchError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(FetchError::Http)? {
        if chunk.len() > limit - body.len() {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
        progress(chunk.len(), total);
    }
    Ok(body)
}
