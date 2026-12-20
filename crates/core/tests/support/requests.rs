use wiremock::{MockServer, Request};

pub fn is_app_agent(value: &[u8]) -> bool {
    value.starts_with(b"Kiroscribe/")
}

pub fn is_app(request: &Request) -> bool {
    request.headers.get("user-agent")
        .is_some_and(|value| is_app_agent(value.as_bytes()))
}

/// 余分な送信も検出できるよう、パスやメソッドでは絞り込まない。
pub async fn app_requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap().into_iter().filter(is_app).collect()
}

pub async fn expect_posts(server: &MockServer, route: &str) -> Vec<Request> {
    let requests = app_requests(server).await;
    for request in &requests {
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(request.url.path(), route);
    }
    requests
}
