//! 上限、https の限定、時間の上限を、手元の試験サーバーで調べる。
//! クライアントは、製品と同じ `client_builder` で作り、試験用の認証局だけを足す。
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};
use update_trust::limited_fetch::{client_builder, fetch, FetchError};

struct Server {
    port: u16,
    hits: Arc<AtomicUsize>,
}

/// 1 接続ごとに `reply` を返す。`tls` があれば https にする。
fn serve(
    tls: Option<Arc<rustls::ServerConfig>>,
    reply: impl Fn(&mut dyn Write) + Send + 'static,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream: TcpStream = stream.unwrap();
            count.fetch_add(1, SeqCst);
            let mut request = [0; 4096];
            match &tls {
                Some(config) => {
                    let mut session = rustls::ServerConnection::new(config.clone()).unwrap();
                    let mut stream = rustls::Stream::new(&mut session, &mut stream);
                    if stream.read(&mut request).is_ok() {
                        reply(&mut stream);
                        let _ = stream.flush();
                    }
                    session.send_close_notify();
                }
                None => {
                    let _ = stream.read(&mut request);
                    reply(&mut stream);
                }
            }
        }
    });
    Server { port, hits }
}

fn body(length: usize) -> impl Fn(&mut dyn Write) + Send + 'static {
    move |w| {
        let _ = w.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        );
        let _ = w.write_all(&vec![b' '; length]);
    }
}
/// 大きさを示さずに送り続ける。
fn endless(w: &mut dyn Write) {
    let _ = w.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
    while w.write_all(&[b' '; 65536]).is_ok() {}
}
fn redirect(to: String) -> impl Fn(&mut dyn Write) + Send + 'static {
    move |w| {
        let _ = w.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
    }
}

/// 試験用の認証局と、その認証局が発行した `localhost` の証明書。
struct Tls {
    authority: CertificateDer<'static>,
    server: Arc<rustls::ServerConfig>,
}

fn tls() -> Tls {
    // テストの実行ファイルに含まれる暗号の実装が複数でも、同じものを使う。設定済みなら何もしない。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let authority_key = KeyPair::generate().unwrap();
    let mut authority = CertificateParams::new(Vec::<String>::new()).unwrap();
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    authority
        .distinguished_name
        .push(DnType::CommonName, "update-trust test authority");
    let authority_der = authority.self_signed(&authority_key).unwrap().der().clone();
    let issuer = Issuer::new(authority, authority_key);
    let key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".into()]).unwrap();
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf.signed_by(&key, &issuer).unwrap().der().clone();
    let server = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    Tls {
        authority: authority_der,
        server: Arc::new(server),
    }
}

impl Tls {
    fn client(&self, timeout: Duration, https_only: bool) -> reqwest::Client {
        client_builder(timeout, https_only)
            .tls_certs_only([reqwest::Certificate::from_der(&self.authority).unwrap()])
            .build()
            .unwrap()
    }
}

// [UPD-033]
#[tokio::test]
async fn limits_and_https() {
    let certificates = tls();
    let tls = certificates.server.clone();
    let strict = certificates.client(Duration::from_secs(20), true);
    let loose = certificates.client(Duration::from_secs(20), false);
    let url = |scheme: &str, server: &Server| {
        reqwest::Url::parse(&format!("{scheme}://localhost:{}/latest.json", server.port)).unwrap()
    };
    let limit = 256 * 1024;

    // 上限ちょうどは読め、1 バイト超は止まる。
    let exact = serve(Some(tls.clone()), body(limit));
    let mut seen = 0;
    assert_eq!(
        fetch(
            &strict,
            url("https", &exact),
            "application/json",
            limit,
            |n, _| seen += n
        )
        .await
        .unwrap()
        .len(),
        limit
    );
    assert_eq!(seen, limit);
    let over = serve(Some(tls.clone()), body(limit + 1));
    assert!(matches!(
        fetch(&strict, url("https", &over), "*/*", limit, |_, _| {}).await,
        Err(FetchError::TooLarge)
    ));
    // 大きさを示さない応答も、上限を超える前に止まる。
    let forever = serve(Some(tls.clone()), endless);
    let mut kept = 0;
    assert!(matches!(
        fetch(&strict, url("https", &forever), "*/*", limit, |n, _| {
            kept += n
        })
        .await,
        Err(FetchError::TooLarge)
    ));
    assert!(kept <= limit, "{kept}");
    // https への転送は通る。
    let good = serve(Some(tls.clone()), body(10));
    let hop = serve(Some(tls.clone()), redirect(url("https", &good).to_string()));
    assert_eq!(
        fetch(&strict, url("https", &hop), "*/*", limit, |_, _| {})
            .await
            .unwrap()
            .len(),
        10
    );
    // http への転送は、接続もしない。限定しなければ通ってしまうことも確かめる。
    let plain = serve(None, body(10));
    let down = serve(Some(tls.clone()), redirect(url("http", &plain).to_string()));
    assert!(matches!(
        fetch(&strict, url("https", &down), "*/*", limit, |_, _| {}).await,
        Err(FetchError::Http(_))
    ));
    assert_eq!(plain.hits.load(SeqCst), 0);
    assert_eq!(
        fetch(&loose, url("https", &down), "*/*", limit, |_, _| {})
            .await
            .unwrap()
            .len(),
        10
    );
    assert_eq!(plain.hits.load(SeqCst), 1);
    // 最初から http の URL も断る。
    assert!(matches!(
        fetch(&strict, url("http", &plain), "*/*", limit, |_, _| {}).await,
        Err(FetchError::Http(_))
    ));
    let missing = serve(Some(tls), |w| {
        let _ = w
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    assert!(matches!(
        fetch(&strict, url("https", &missing), "*/*", limit, |_, _| {}).await,
        Err(FetchError::Status(404))
    ));
}

/// 応答の先頭 `sent` だけを送り、残りを送らずに接続を保つ。
fn stall(sent: &'static [u8]) -> impl Fn(&mut dyn Write) + Send + 'static {
    move |w| {
        let _ = w.write_all(sent);
        let _ = w.flush();
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// `latest.json` と配布物の取得は、どちらも時間の上限で打ち切る。
// [UPD-033]
#[tokio::test]
async fn stalled_responses_end_at_the_time_limit() {
    let certificates = tls();
    let client = certificates.client(Duration::from_millis(500), true);
    for sent in [
        &b""[..],
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n123",
    ] {
        for accept in ["application/json", "application/octet-stream"] {
            let server = serve(Some(certificates.server.clone()), stall(sent));
            let url = format!("https://localhost:{}/latest.json", server.port);
            let url = reqwest::Url::parse(&url).unwrap();
            match fetch(&client, url, accept, 256 * 1024, |_, _| {}).await {
                Err(FetchError::Http(error)) => assert!(error.is_timeout(), "{error:?}"),
                other => panic!("時間の上限で打ち切っていない: {other:?}"),
            }
        }
    }
}
