use wiremock::{MockServer, Request};

#[path = "app_requests.rs"]
mod app;
pub use app::*;

pub async fn expect_posts(server: &MockServer, route: &str) -> Vec<Request> {
    let requests = app_requests(server).await;
    for request in &requests {
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(request.url.path(), route);
    }
    requests
}
