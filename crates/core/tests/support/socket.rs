use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// 別の接続が何も送らなくても、並行して次の接続を受け付ける。
pub async fn accept_app(listener: TcpListener, path: &str) -> TcpStream {
    let mut pending = FuturesUnordered::new();
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let (stream, _) = connection.unwrap();
                pending.push(read_headers(stream));
            }
            Some(result) = pending.next(), if !pending.is_empty() => {
                if let Some((stream, request)) = result {
                    let mut parts = request.split_whitespace();
                    assert_eq!(parts.next(), Some("POST"));
                    assert_eq!(parts.next(), Some(path));
                    return stream;
                }
            }
        }
    }
}

async fn read_headers(stream: TcpStream) -> Option<(TcpStream, String)> {
    let mut input = BufReader::new(stream);
    let mut request = String::new();
    input.read_line(&mut request).await.ok()?;
    let mut line = String::new();
    let mut app = false;
    loop {
        line.clear();
        if input.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            return app.then(|| (input.into_inner(), request));
        }
        if let Some((name, value)) = line.split_once(':') {
            app |= name.eq_ignore_ascii_case("user-agent")
                && crate::requests::is_app_agent(value.trim().as_bytes());
        }
    }
}
