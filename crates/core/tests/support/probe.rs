use wiremock::MockServer;

/// ポート監視の疎通確認がアプリの要求に先行する状況を再現する。
pub async fn send(server: &MockServer) {
    reqwest::Client::builder()
        .no_proxy()
        .user_agent("probe/1")
        .build()
        .unwrap()
        .get(server.uri())
        .send()
        .await
        .unwrap();
}
