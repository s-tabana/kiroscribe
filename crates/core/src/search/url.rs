//! 文の中の URL の、クエリ（「?」から後ろ）とフラグメント（「#」から後ろ）の範囲。
//!
//! 抜粋は、本文から切り出す前に範囲を求める（抜粋の端で URL が切れても、残りの部分を見落とさないように）。
//! 英字の大文字と小文字、全角と半角は区別しない（`HTTPS://`・`ｈｔｔｐｓ：／／` も URL として扱う）。
//! ブラウザのページの題名は、スキームのない URL の表示の形（「ホスト名/パス?値」）も扱う。

use reqwest::Url;

use super::normalize::fold;

/// URL の終わりとみなす文字（空白・ASCII の二重引用符と山括弧・全角の括弧と鉤括弧）。
/// 日本語などの ASCII でない文字とアポストロフィは、URL のパスやクエリの値にも現れるため、URL の一部として扱う。
/// そのため「https://a.jp/x?k=1を見る」のように文が続くときは、URL とその後ろの文の境界を判別できない。
/// 送るための文字列では、クエリとフラグメントを、その後ろの文ごと保守的に省く（クエリの値を送らないように）。
fn ends_url(c: char) -> bool {
    if matches!(
        c,
        '（' | '）'
            | '［'
            | '］'
            | '｛'
            | '｝'
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '〈'
            | '〉'
            | '《'
            | '》'
            | '〔'
            | '〕'
    ) {
        return true;
    }
    let c = fold(c);
    c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>')
}

/// URL のスキームの区切り。
const SEPARATOR: &str = "://";

/// `chars[at..]` が、スキームの区切り（`://`）で始まるか。
fn separator_at(chars: &[char], at: usize) -> bool {
    chars
        .get(at..at + SEPARATOR.len())
        .is_some_and(|head| head.iter().map(|&c| fold(c)).eq(SEPARATOR.chars()))
}

/// 送らない範囲（URL のクエリとフラグメント）。文字の位置で、始まりと終わり（終わりは含まない）。
pub fn query_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 1;
    while i < chars.len() {
        // スキームの名前は問わない（`https`・`http`・`ftp` など）
        if !fold(chars[i - 1]).is_ascii_alphanumeric() || !separator_at(chars, i) {
            i += 1;
            continue;
        }
        let start = i + SEPARATOR.len();
        let end = url_end(chars, start);
        if let Some(cut) = (start..end).find(|&j| starts_query(chars[j])) {
            spans.push((cut, end));
        }
        i = end;
    }
    spans
}

/// `from` から始まる URL の終わりの位置（含まない）。
fn url_end(chars: &[char], from: usize) -> usize {
    (from..chars.len())
        .find(|&i| ends_url(chars[i]))
        .unwrap_or(chars.len())
}

/// クエリかフラグメントの始まりの文字か。
fn starts_query(c: char) -> bool {
    matches!(fold(c), '?' | '#')
}

fn without_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

/// `authority`（ホスト名と、あればポート番号）のホスト名（Punycode の形）。ホスト名の形でなければ None。
fn authority_host(authority: &[char]) -> Option<String> {
    if authority.iter().any(|&c| matches!(c, '@' | '\\' | '%')) {
        return None;
    }
    let authority: String = authority.iter().collect();
    let url = Url::parse(&format!("http://{authority}")).ok()?;
    url.host_str().map(str::to_string)
}

/// `authority` が、ホスト名 `host` を指すか。
/// Punycode と Unicode のどちらの形でもよく、大文字と小文字、先頭の `www.` の有無は区別しない。
fn names_host(authority: &[char], host: &str) -> bool {
    authority_host(authority).is_some_and(|named| without_www(&named) == without_www(host))
}

/// ホスト名の後ろの `path` が、クエリかフラグメントの値を持つ URL の形か。
/// 文の題名（「Node.js/Express の比較 #2」）と区別するため、次のどちらかの形に限る。
/// 最初の「?」か、最初の「#」の、どちらかの直後の語に「=」がある。ホスト名にドットがあり、最初の「?」か「#」の手前に空白がなく、直後が空白でも終わりでもない。
fn has_values(authority: &[char], path: &[char]) -> bool {
    if path.first().is_none_or(|&c| fold(c) != '/') || authority_host(authority).is_none() {
        return false;
    }
    let space = |&c: &char| fold(c).is_whitespace();
    // 長い題名でも時間が長さにほぼ比例するように、「?」と「#」はそれぞれ最初の 1 つだけを調べる
    let assigns = ['?', '#'].into_iter().any(|mark| {
        path.iter()
            .position(|&c| fold(c) == mark)
            .is_some_and(|at| {
                let mut word = path[at + 1..].iter().take_while(|&&c| !ends_url(c));
                word.any(|&c| fold(c) == '=')
            })
    });
    assigns
        || (authority.iter().any(|&c| fold(c) == '.')
            && path
                .iter()
                .position(|&c| starts_query(c))
                .is_some_and(|at| {
                    !path[..at].iter().any(space) && path.get(at + 1).is_some_and(|c| !space(c))
                }))
}

fn host_of(url: &str) -> Option<String> {
    Url::parse(url).ok()?.host_str().map(str::to_string)
}

/// `title` の全体が、URL の表示の形（スキームや `www.` を省いた形を含む）か。
/// Chrome は、題名のないページの題名をこの形にする。リダイレクトを経たページでは転送元にも同じ題名が付くため、
/// ホスト名が `page_url` と違っても、値を持つ URL の形は対象にする。
pub fn is_display_url(title: &str, page_url: &str) -> bool {
    let Some(host) = host_of(page_url) else {
        return false;
    };
    let chars: Vec<char> = title.trim().chars().collect();
    let scheme = chars
        .iter()
        .take_while(|&&c| {
            let c = fold(c);
            c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
        })
        .count();
    let start = if separator_at(&chars, scheme) {
        scheme + SEPARATOR.len()
    } else {
        0
    };
    let end = (start..chars.len())
        .find(|&i| starts_query(chars[i]) || fold(chars[i]) == '/')
        .unwrap_or(chars.len());
    let authority = &chars[start..end];
    // ホスト名の後ろに文が続く題名（「example.com の使い方」）は、URL の表示の形ではない
    if authority.iter().any(|&c| ends_url(c)) {
        return false;
    }
    // 文に続けてページのホスト名を書いた題名（「詳細はexample.com/…」）は、題名の途中の形として扱う
    names_host(authority, &host)
        || (!ends_with_address(authority, &host) && has_values(authority, &chars[end..]))
}

/// `head`（空白などで区切った語の、「?」か「#」の手前まで）が、ホスト名 `host` とそのパスで終わるか。
fn ends_with_address(head: &[char], host: &str) -> bool {
    (0..head.len()).any(|start| {
        // 別のホスト名の一部（`myexample.com`・`sub.example.com`）は対象にしない
        let inside_name = start > 0 && {
            let before = fold(head[start - 1]);
            before.is_ascii_alphanumeric() || matches!(before, '-' | '.')
        };
        let end = (start..head.len())
            .find(|&i| fold(head[i]) == '/')
            .unwrap_or(head.len());
        !inside_name && names_host(&head[start..end], host)
    })
}

/// 文の中の、スキームのない「ホスト名/パス?値」の形のうち、ホスト名が `page_url` と同じものから、
/// クエリとフラグメントを除く。
pub fn strip_display_queries(text: &str, page_url: &str) -> String {
    let Some(host) = host_of(page_url).filter(|_| text.chars().any(starts_query)) else {
        return text.to_string();
    };
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut word = 0;
    let mut i = 0;
    while i < chars.len() {
        if ends_url(chars[i]) {
            word = i + 1;
        } else if starts_query(chars[i]) {
            if ends_with_address(&chars[word..i], &host) {
                let end = url_end(&chars, i);
                spans.push((i, end));
                i = end;
                continue;
            }
            // 同じ部分を繰り返し調べないように、次の「?」「#」では、この後ろだけを調べる
            word = i + 1;
        }
        i += 1;
    }
    without_spans(&chars, 0, chars.len(), &spans)
}

/// `chars[from..to]` から、送らない範囲を除いた文字列。
pub fn without_spans(chars: &[char], from: usize, to: usize, spans: &[(usize, usize)]) -> String {
    (from..to)
        .filter(|&i| !spans.iter().any(|&(s, e)| s <= i && i < e))
        .map(|i| chars[i])
        .collect()
}

/// 文の中の URL から、クエリとフラグメントを除く。
pub fn strip_queries(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let spans = query_spans(&chars);
    without_spans(&chars, 0, chars.len(), &spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    // [CMP-043]
    #[test]
    fn queries_are_found_regardless_of_case_and_width() {
        assert_eq!(
            strip_queries("見て https://a.example.com/x?y=1#z と http://b.example.com/p#frag。"),
            "見て https://a.example.com/x と http://b.example.com/p"
        );
        assert_eq!(
            strip_queries("HTTPS://A.example.com/x?token=1 と Http://b/c#d"),
            "HTTPS://A.example.com/x と Http://b/c"
        );
        assert_eq!(
            strip_queries("ｈｔｔｐｓ：／／ａ．ｊｐ／ｘ？ｔｏｋｅｎ＝１ を見る"),
            "ｈｔｔｐｓ：／／ａ．ｊｐ／ｘ を見る"
        );
        assert_eq!(
            strip_queries("URL なし。?や#は残す"),
            "URL なし。?や#は残す"
        );
        assert_eq!(
            strip_queries("（https://a.jp/x?k=1）"),
            "（https://a.jp/x）"
        );
        assert_eq!(
            strip_queries("「https://a.jp/x#y」を開く"),
            "「https://a.jp/x」を開く"
        );
        assert_eq!(strip_queries("<https://a.jp/x#y>"), "<https://a.jp/x>");
    }

    // [CMP-043]
    #[test]
    fn queries_are_removed_from_urls_of_every_scheme() {
        assert_eq!(
            strip_queries("ftp://a.example.com/x?k=EXAMPLE と ws://b/c#EXAMPLE"),
            "ftp://a.example.com/x と ws://b/c"
        );
        assert_eq!(strip_queries("://?残す"), "://?残す");
    }

    /// 日本語のパス・クエリの値、アポストロフィを含む URL も、クエリとフラグメントを残さない。
    /// URL と後ろの文の境界を判別できないときは、後ろの文ごと省く。
    // [CMP-043]
    #[test]
    fn queries_after_non_ascii_or_apostrophes_are_dropped() {
        assert_eq!(
            strip_queries("https://example.test/資料?token=EXAMPLE"),
            "https://example.test/資料"
        );
        assert_eq!(
            strip_queries("https://example.test/x?q=東京&token=EXAMPLE を見る"),
            "https://example.test/x を見る"
        );
        assert_eq!(
            strip_queries("https://example.test/x?q=it's&token=EXAMPLE"),
            "https://example.test/x"
        );
        assert_eq!(
            strip_queries("https://example.test/x?k=1を見る。次も"),
            "https://example.test/x"
        );
        assert_eq!(
            strip_queries("https://example.test/議事録#token=EXAMPLE、以上"),
            "https://example.test/議事録"
        );
        for text in [
            "https://example.test/資料?token=EXAMPLE",
            "x https://example.test/a?q=日本&token=EXAMPLE。",
            "https://example.test/x?q=it's&token=EXAMPLE",
        ] {
            assert!(!strip_queries(text).contains("EXAMPLE"), "{text}");
        }
    }
}
