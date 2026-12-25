//! 索引に入れる URL の条件（IDX-022・IDX-072〜IDX-075）。

use reqwest::Url;

/// クエリかフラグメントにあると、認証の値を含むとみなす名前（大文字と小文字は区別しない）。
pub const SECRET_NAMES: [&str; 23] = [
    "code",
    "token",
    "access_token",
    "id_token",
    "refresh_token",
    "auth",
    "key",
    "api_key",
    "apikey",
    "password",
    "passwd",
    "pwd",
    "secret",
    "client_secret",
    "session",
    "sessionid",
    "sid",
    "sig",
    "signature",
    "X-Amz-Credential",
    "X-Amz-Signature",
    "X-Goog-Credential",
    "X-Goog-Signature",
];

/// 検索サイトの結果のページの、ホスト・パス・検索語の名前の組。
const SEARCH_PAGES: [(&[&str], &[&str], &str); 4] = [
    (
        &[
            "google.com",
            "www.google.com",
            "google.co.jp",
            "www.google.co.jp",
        ],
        &["/search"],
        "q",
    ),
    (
        &["bing.com", "www.bing.com"],
        &[
            "/search",
            "/images/search",
            "/videos/search",
            "/news/search",
        ],
        "q",
    ),
    (
        &["search.yahoo.co.jp"],
        &["/search", "/image/search", "/video/search"],
        "p",
    ),
    (
        &[
            "duckduckgo.com",
            "html.duckduckgo.com",
            "lite.duckduckgo.com",
        ],
        &["/", "/html/", "/lite/"],
        "q",
    ),
];

/// 索引に入れる形の URL（フラグメントを除いたもの）。入れない URL は None。
pub fn admit(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || has_secret(&url)
        || is_search_result(&url)
    {
        return None;
    }
    url.set_fragment(None);
    Some(url.into())
}

/// 開く URL の上限（バイト）。
const MAX_OPEN_URL_LEN: usize = 2048;

/// ブラウザの資料の URL を、既定のブラウザに渡してよいか確かめる。よければ、渡す URL を返す。
/// ヘルプのリンクと同じ条件（SEC-008）のうち、`https://` に限る条件だけを外し、`http://` も開く。
pub fn openable_page_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.len() > MAX_OPEN_URL_LEN || url.chars().any(char::is_control) {
        return None;
    }
    let lower = url.get(..8)?.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    let has_host = parsed.host_str().is_some_and(|host| !host.is_empty());
    // `https://github.com@example.com/` のように、見た目と行き先が違う URL は開かない
    let has_credentials = !parsed.username().is_empty() || parsed.password().is_some();
    (matches!(parsed.scheme(), "http" | "https") && has_host && !has_credentials)
        .then(|| parsed.into())
}

fn is_secret_name(name: &str) -> bool {
    SECRET_NAMES
        .iter()
        .any(|secret| secret.eq_ignore_ascii_case(name.trim()))
}

/// `%XX` を戻す（戻せない部分はそのまま）。
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                i += 3;
            }
            (byte, ..) => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// クエリは名前だけでも、フラグメントは「名前=値」の形のときに、認証の値の名前を含むとみなす。
/// フラグメントの「#key」などは、ページ内の見出しを指すことがあるため。
fn has_secret(url: &Url) -> bool {
    let name_of = |pair: &str| percent_decode(pair.split('=').next().unwrap_or_default());
    let in_query = url.query().is_some_and(|query| {
        query
            .split(['&', ';'])
            .any(|pair| is_secret_name(&name_of(pair)))
    });
    let in_fragment = url.fragment().is_some_and(|fragment| {
        fragment
            .split(['&', '?', '#', ';', '/'])
            .any(|pair| pair.contains('=') && is_secret_name(&name_of(pair)))
    });
    in_query || in_fragment
}

fn is_search_result(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    SEARCH_PAGES.iter().any(|(hosts, paths, term)| {
        hosts.contains(&host)
            && paths.contains(&url.path())
            && url.query_pairs().any(|(name, _)| name == *term)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // [IDX-022]
    #[test]
    fn only_web_pages_are_admitted_without_the_fragment() {
        assert_eq!(
            admit("https://wiki.example.com/expense?page=2#top").as_deref(),
            Some("https://wiki.example.com/expense?page=2")
        );
        assert_eq!(
            admit("http://intranet/%E7%B5%8C%E8%B2%BB").as_deref(),
            Some("http://intranet/%E7%B5%8C%E8%B2%BB")
        );
        for url in [
            "file:///C:/secret.txt",
            "chrome://history/",
            "edge://favorites/",
            "about:blank",
            "data:text/plain,a",
            "javascript:alert(1)",
            "ftp://example.com/a",
            "chrome-extension://abc/page.html",
            "https://",
            "not a url",
            "",
        ] {
            assert_eq!(admit(url), None, "{url}");
        }
    }

    // [IDX-075]
    #[test]
    fn urls_with_a_user_name_or_password_are_rejected() {
        for url in [
            "https://user@example.com/",
            "https://user:pass@example.com/",
            "https://:pass@example.com/",
            "http://admin:secret@192.168.0.1/",
        ] {
            assert_eq!(admit(url), None, "{url}");
        }
        assert!(admit("https://example.com/a@b?mail=a@b").is_some());
    }

    /// 認証の値の名前ごとに、クエリとフラグメントのどちらにあっても入れない。
    // [IDX-075]
    #[test]
    fn urls_with_each_secret_name_are_rejected() {
        let names = [
            "code",
            "token",
            "access_token",
            "id_token",
            "refresh_token",
            "auth",
            "key",
            "api_key",
            "apikey",
            "password",
            "passwd",
            "pwd",
            "secret",
            "client_secret",
            "session",
            "sessionid",
            "sid",
            "sig",
            "signature",
            "X-Amz-Credential",
            "X-Amz-Signature",
            "X-Goog-Credential",
            "X-Goog-Signature",
        ];
        assert_eq!(names, SECRET_NAMES, "仕様の一覧と同じ");
        for name in names {
            let encoded = format!("%{:02X}{}", name.as_bytes()[0], &name[1..]);
            for name in [
                name.to_string(),
                name.to_uppercase(),
                name.to_lowercase(),
                encoded,
            ] {
                for url in [
                    format!("https://example.com/p?{name}=EXAMPLE"),
                    format!("https://example.com/p?a=1&{name}=EXAMPLE&b=2"),
                    format!("https://example.com/p?a=1;{name}=EXAMPLE"),
                    format!("https://example.com/p?{name}"),
                    format!("https://example.com/p#{name}=EXAMPLE"),
                    format!("https://example.com/p#state=1&{name}=EXAMPLE"),
                    format!("https://example.com/p#/callback?{name}=EXAMPLE"),
                    format!("https://example.com/p#/{name}=EXAMPLE"),
                ] {
                    assert_eq!(admit(&url), None, "{url}");
                }
            }
        }
        // 名前の一部が同じだけの項目と、値の中の名前は、対象にしない
        for url in [
            "https://example.com/p?tokens=1",
            "https://example.com/p?monkey=1&zip_code=2",
            "https://example.com/p?q=token",
            "https://example.com/p#signature",
            "https://example.com/token/key",
        ] {
            assert!(admit(url).is_some(), "{url}");
        }
    }

    // [IDX-072][IDX-073][IDX-074]
    #[test]
    fn search_result_pages_are_rejected() {
        for url in [
            "https://google.com/search?q=a",
            "https://www.google.com/search?hl=ja&q=a",
            "https://google.co.jp/search?q=a",
            "https://www.google.co.jp/search?q=a&tbm=isch",
            "https://bing.com/search?q=a",
            "https://www.bing.com/search?q=a",
            "https://www.bing.com/images/search?q=a",
            "https://www.bing.com/videos/search?q=a",
            "https://www.bing.com/news/search?q=a",
            "https://search.yahoo.co.jp/search?p=a",
            "https://search.yahoo.co.jp/image/search?p=a",
            "https://search.yahoo.co.jp/video/search?p=a",
            "https://duckduckgo.com/?q=a&ia=web",
            "https://html.duckduckgo.com/html/?q=a",
            "https://lite.duckduckgo.com/lite/?q=a",
            "HTTPS://WWW.GOOGLE.COM/search?q=a#frag",
        ] {
            assert_eq!(admit(url), None, "{url}");
        }
        // ホスト・パス・検索語の名前のどれかが違うページは、除かない
        for url in [
            "https://www.google.com/search",
            "https://www.google.com/maps?q=a",
            "https://docs.google.com/search?q=a",
            "https://www.google.com.example.com/search?q=a",
            "https://www.bing.com/search?p=a",
            "https://search.yahoo.co.jp/search?q=a",
            "https://duckduckgo.com/about?q=a",
            "https://duckduckgo.com/",
            "https://wiki.example.com/search?q=a",
        ] {
            assert!(admit(url).is_some(), "{url}");
        }
    }

    // [IDX-026][SEC-008]
    #[test]
    fn only_web_urls_without_credentials_can_be_opened() {
        for url in [
            "https://wiki.example.com/page?id=1",
            "http://intranet/expense",
            "HTTP://intranet/",
        ] {
            assert!(openable_page_url(url).is_some(), "{url}");
        }
        let long = format!("https://a.example.com/{}", "a".repeat(2048));
        for url in [
            long.as_str(),
            "https://a.example.com/a\nb",
            "https://a.example.com/\u{7}b",
            "https://user@a.example.com/",
            "http://user:pass@a.example.com/",
            "file:///C:/a.txt",
            "javascript:alert(1)",
            "mailto:a@example.com",
            "ftp://a.example.com/",
            "http://",
            "https:a.example.com",
            "",
        ] {
            assert_eq!(openable_page_url(url), None, "{url:?}");
        }
    }
}
