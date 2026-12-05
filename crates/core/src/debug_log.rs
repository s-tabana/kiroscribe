//! デバッグ用のログ。不具合（会議を検出しなかった、録音が止まった など）の原因を、後から調べるための記録。
//!
//! - アプリのデータの場所の `logs/` に、日ごとのファイル `kiroscribe-<年月日>.log` を作り、1 行に 1 つの出来事を JSON で書く
//! - [`KEEP_DAYS`] 日より前のファイルと、合計が [`MAX_TOTAL_BYTES`] を超えた分（古いものから）を消す。
//!   1 日のファイルは [`MAX_FILE_BYTES`] までで、それを超える分は書かない
//! - 「詳しい記録」（[`Level::Detail`]）は、利用者がオンにしてから [`VERBOSE_MS`] の間だけ書く
//!
//! 書かないもの: API キー・文字起こし・メモ・議事録・チャットの本文・音声・AI に送った内容と返ってきた内容。
//! 呼び出す側は、これらを値に入れない。念のため、文字列の値は [`MAX_TEXT_CHARS`] 文字で切り、
//! API キーの形の文字列・ローカルのパス・URL のクエリを伏せてから書く（[`sanitize_text`]）。
//! 利用者のフォルダの名前は `<user>`、その続きと別のドライブのパスは `<path>` になる。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use chrono::{DateTime, Local, NaiveDate, SecondsFormat, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::redact_api_keys;

/// ログを置くフォルダの名前（アプリのデータの場所の中）。
pub const DIR_NAME: &str = "logs";
/// ログのファイルの名前の先頭。続けて `<年月日>.log`。
pub const FILE_PREFIX: &str = "kiroscribe-";
pub const FILE_SUFFIX: &str = ".log";
/// 残す日数（今日を含む）。
pub const KEEP_DAYS: i64 = 7;
/// ログのファイルの合計の上限。
pub const MAX_TOTAL_BYTES: u64 = 20 * 1024 * 1024;
/// 1 日のファイルの上限。
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// 「詳しい記録」を続ける時間（24 時間）。
pub const VERBOSE_MS: i64 = 24 * 60 * 60 * 1000;
/// 文字列の値の長さの上限（文字数）。
pub const MAX_TEXT_CHARS: usize = 300;
/// 1 つの出来事に入れる値の数の上限（入れ子を含む）。
/// 会議の検出の 1 回分（会議アプリに見える記録、変わった記録、録音セッション、許可、拡張機能の通知）が収まる大きさ。
const MAX_VALUES: usize = 1024;
/// 上限を超えても、ほかに短くできる配列があるあいだは末尾を落とさない配列。
/// 診断に必要な名前・状態・時刻が入っている。
const PROTECTED_ARRAYS: &[&str] = &["changed", "sessions", "users"];
/// 1 日のファイルが上限に達したことを書く出来事の名前。
const FULL_EVENT: &str = "log.file.full";

/// 出来事の重さ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// いつも書く出来事
    Info,
    /// 「詳しい記録」がオンのときだけ書く細かい出来事
    Detail,
    /// 失敗（いつも書く）
    Error,
}

/// 出来事が起きた場所。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// 本体（Rust）
    App,
    /// 画面（WebView）
    Ui,
}

/// ログの 1 行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    /// 時刻（RFC 3339、PC の時刻帯）
    pub at: String,
    pub level: Level,
    pub source: Source,
    /// 出来事の名前（例: `recording.started`）
    pub event: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
}

/// 日ごとのファイルの名前（例: `kiroscribe-20261127.log`）。
pub fn file_name(day: NaiveDate) -> String {
    format!("{FILE_PREFIX}{}{FILE_SUFFIX}", day.format("%Y%m%d"))
}

/// ログのファイルの名前から日付を読む（ログのファイルでなければ `None`）。
pub fn day_of(name: &str) -> Option<NaiveDate> {
    let digits = name.strip_prefix(FILE_PREFIX)?.strip_suffix(FILE_SUFFIX)?;
    if digits.len() != 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NaiveDate::parse_from_str(digits, "%Y%m%d").ok()
}

/// 出来事の名前に使える形か（英小文字・数字・`.`・`_`・`-` で、64 文字まで）。
pub fn valid_event_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

/// パスの区切り（`\\`・`/`）か。
fn is_separator(b: u8) -> bool {
    matches!(b, b'\\' | b'/')
}

/// `at` の区切りから始まる「区切り + users か home + 区切り」の並びなら、利用者のフォルダの名前が始まる位置を返す。
/// 区切りは、続けて書かれていてもよい（JSON や Rust の `{:?}` で `\\` が `\\\\` になったパスも当てる）。
/// 大文字と小文字は区別しない。
fn user_name_start(bytes: &[u8], at: usize) -> Option<usize> {
    let skip_separators = |mut i: usize| {
        while i < bytes.len() && is_separator(bytes[i]) {
            i += 1;
        }
        i
    };
    if !bytes.get(at).copied().is_some_and(is_separator) {
        return None;
    }
    let root = skip_separators(at);
    let rest = &bytes[root..];
    let root_len = ["users", "home"].iter().find_map(|word| {
        (rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word.as_bytes())).then_some(word.len())
    })?;
    let after = root + root_len;
    if !bytes.get(after).copied().is_some_and(is_separator) {
        return None;
    }
    Some(skip_separators(after))
}

/// ローカルのパスを伏せる。利用者のフォルダの名前は `<user>`、その続きと別のドライブのパスは `<path>`。
/// 名前に日本語や空白が入っていても、区切りが `\\` と書かれたパス（JSON などの中の文字列）でも伏せる。
/// Windows のパスは `\` と `/` のどちらが混ざっていても続きを伏せ、`\\?\UNC\`・`\\.\UNC\` と `%名前%\` も対象にする。
fn mask_local_paths(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(hit) = mask_path_at(text, i) {
            if hit.end > hit.start && hit.start >= copied {
                out.push_str(&text[copied..hit.start]);
                out.push_str(&hit.replacement);
                copied = hit.end;
                i = hit.end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    out
}

struct PathHit {
    start: usize,
    end: usize,
    replacement: String,
}

fn mask_path_at(text: &str, i: usize) -> Option<PathHit> {
    let windows_user = text.as_bytes().get(i) == Some(&b'\\');
    try_drive(text, i)
        .or_else(|| try_user_at_separator(text, i, windows_user))
        .or_else(|| try_unc(text, i))
        .or_else(|| try_env_path(text, i))
}

fn try_drive(text: &str, i: usize) -> Option<PathHit> {
    let bytes = text.as_bytes();
    if !is_boundary(bytes, i) || !bytes.get(i).copied().is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if bytes.get(i + 1) != Some(&b':') {
        return None;
    }
    let sep_at = i + 2;
    let after_sep = skip_separators(bytes, sep_at);
    if after_sep == sep_at {
        return None;
    }
    // すでに `<user>` にしてある名前は、もう一度 Users 以下を別のパスとして伏せない。
    if let Some(name_start) = user_name_start(bytes, sep_at) {
        if text[name_start..].starts_with("<user>") {
            return masked_user_rest(text, name_start, true);
        }
    }
    if let Some(hit) = try_user_at_separator(text, sep_at, true) {
        return Some(hit);
    }
    let end = consume_path_body(text, after_sep, true);
    if end <= after_sep {
        return None;
    }
    let prefix = &text[i..after_sep];
    Some(PathHit {
        start: i,
        end,
        replacement: format!("{prefix}<path>"),
    })
}

fn try_unc(text: &str, i: usize) -> Option<PathHit> {
    let bytes = text.as_bytes();
    if !is_boundary(bytes, i) || bytes.get(i) != Some(&b'\\') {
        return None;
    }
    if let Some(body) = device_unc_body(bytes, i) {
        return unc_hit(text, i, body);
    }
    let after = skip_separators(bytes, i);
    if after.saturating_sub(i) < 2 {
        return None;
    }
    unc_hit(text, i, after)
}

/// `\\?\UNC\` と `\\.\UNC\`（`GetFinalPathNameByHandleW` の `VOLUME_NAME_DOS` など）の本文の位置。
/// 区切りが続いていても読む。UNC でなければ `None`。
fn device_unc_body(bytes: &[u8], i: usize) -> Option<usize> {
    let mut j = skip_separators(bytes, i);
    if j.saturating_sub(i) < 2 {
        return None;
    }
    if !matches!(bytes.get(j), Some(b'?') | Some(b'.')) {
        return None;
    }
    j += 1;
    if !bytes.get(j).copied().is_some_and(is_separator) {
        return None;
    }
    j = skip_separators(bytes, j);
    if j + 3 > bytes.len() || !bytes[j..j + 3].eq_ignore_ascii_case(b"UNC") {
        return None;
    }
    j += 3;
    if !bytes.get(j).copied().is_some_and(is_separator) {
        return None;
    }
    Some(skip_separators(bytes, j))
}

fn unc_hit(text: &str, i: usize, body: usize) -> Option<PathHit> {
    let end = consume_path_body(text, body, true);
    if end <= body {
        return None;
    }
    let prefix = &text[i..body];
    Some(PathHit {
        start: i,
        end,
        replacement: format!("{prefix}<path>"),
    })
}

/// `%名前%` が区切りで続く、展開される前のパス。`%HOMEDRIVE%%HOMEPATH%\` のように名前が続いても、先頭から一つのパスにする。
fn try_env_path(text: &str, i: usize) -> Option<PathHit> {
    let bytes = text.as_bytes();
    if !is_boundary(bytes, i) || bytes.get(i) != Some(&b'%') {
        return None;
    }
    let mut j = i;
    let mut saw_name = false;
    loop {
        if bytes.get(j) != Some(&b'%') {
            break;
        }
        let mut k = j + 1;
        let Some(first) = bytes.get(k).copied() else {
            break;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            break;
        }
        k += 1;
        while bytes.get(k).copied().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
            k += 1;
        }
        if bytes.get(k) != Some(&b'%') {
            break;
        }
        j = k + 1;
        saw_name = true;
    }
    if !saw_name || !bytes.get(j).copied().is_some_and(is_separator) {
        return None;
    }
    let body = skip_separators(bytes, j);
    let end = consume_path_body(text, body, true);
    if end <= body {
        return None;
    }
    Some(PathHit {
        start: i,
        end,
        replacement: "<path>".into(),
    })
}

/// 名前がすでに `<user>` のとき。続きが未伏せなら `<path>` にし、伏せ済みか続きが無ければ、その範囲をそのまま進める。
/// `None` にすると走査が区切りへ戻り、二重の区切りを別のパスとして読む。
/// ドライブの `Users` と、`/home`・`/Users` のどちらからも使う。
fn masked_user_rest(text: &str, name_start: usize, windows: bool) -> Option<PathHit> {
    const USER: &str = "<user>";
    if !text[name_start..].starts_with(USER) {
        return None;
    }
    let bytes = text.as_bytes();
    let after_name = name_start + USER.len();
    if after_name >= bytes.len() || !is_separator(bytes[after_name]) {
        return Some(PathHit {
            start: name_start,
            end: after_name,
            replacement: USER.into(),
        });
    }
    let after_seps = skip_separators(bytes, after_name);
    const PATH: &str = "<path>";
    if text[after_seps..].starts_with(PATH) {
        let end = after_seps + PATH.len();
        return Some(PathHit {
            start: name_start,
            end,
            replacement: text[name_start..end].to_string(),
        });
    }
    let body_end = consume_path_body(text, after_seps, windows);
    if body_end <= after_seps {
        return Some(PathHit {
            start: name_start,
            end: after_name,
            replacement: USER.into(),
        });
    }
    Some(PathHit {
        start: after_seps,
        end: body_end,
        replacement: PATH.into(),
    })
}

/// `at` が利用者のフォルダの区切りなら、名前を `<user>` にし、続きがあれば `<path>` にする。
/// `windows` のときは、続きの区切りに `\` と `/` の両方を使う。
fn try_user_at_separator(text: &str, at: usize, windows: bool) -> Option<PathHit> {
    let bytes = text.as_bytes();
    let name_start = user_name_start(bytes, at)?;
    if name_start >= bytes.len() {
        return None;
    }
    // ドライブ以外でも、すでに `<user>` の続きは同じように伏せる。
    if text[name_start..].starts_with("<user>") {
        return masked_user_rest(text, name_start, windows);
    }
    let name_end = consume_user_segment(text, name_start);
    if name_end <= name_start {
        return None;
    }
    let mut end = name_end;
    let mut replacement = String::from("<user>");
    if name_end < bytes.len() && is_separator(bytes[name_end]) {
        let after_seps = skip_separators(bytes, name_end);
        let body_end = consume_path_body(text, after_seps, windows);
        if body_end > after_seps {
            replacement.push_str(&text[name_end..after_seps]);
            replacement.push_str("<path>");
            end = body_end;
        }
    }
    Some(PathHit {
        start: name_start,
        end,
        replacement,
    })
}

fn is_boundary(bytes: &[u8], i: usize) -> bool {
    i == 0 || !bytes[i - 1].is_ascii_alphanumeric()
}

fn skip_separators(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_separator(bytes[i]) {
        i += 1;
    }
    i
}

fn next_char(text: &str, i: usize) -> Option<(usize, char)> {
    text[i..].chars().next().map(|c| (i + c.len_utf8(), c))
}

fn skip_whitespace(text: &str, mut i: usize) -> usize {
    while let Some((next, c)) = next_char(text, i) {
        if !c.is_whitespace() {
            break;
        }
        i = next;
    }
    i
}

/// ファイル名に使えない文字、または `<user>`・`<path>` を壊さないための終わり。
fn is_hard_terminator(c: char) -> bool {
    matches!(c, '"' | '\n' | '\r' | '\t' | '<' | '>' | '|' | '?' | ':')
}

/// フォルダ名に使えるが、区切りが続かなければパスの終わりにする文字。
fn is_soft_terminator(c: char) -> bool {
    matches!(
        c,
        '\'' | '(' | ')' | '（' | '）' | '{' | '}' | '[' | ']' | '#' | ',' | ';' | '。' | '、' | '，' | '「' | '」'
            | '『'
            | '』'
    )
}

/// 利用者の名前の終わり。区切り、引用符、改行、ファイル名に使えない文字。
/// アポストロフィ、括弧、`#`、空白では終わらない。
fn ends_user_name(c: char) -> bool {
    c == '\\' || c == '/' || is_hard_terminator(c)
}

/// 句点・読点。この後ろは失敗の理由の文として残す。
fn is_sentence_punct(c: char) -> bool {
    matches!(c, '。' | '、' | '，')
}

/// パスをここで区切る閉じ括弧。開き括弧はフォルダ名に残す。
fn is_closing_delimiter(c: char) -> bool {
    matches!(c, ')' | '）' | ']' | '}' | '」' | '』')
}

fn starts_with_hiragana(text: &str, i: usize) -> bool {
    text[i..]
        .chars()
        .next()
        .is_some_and(|c| ('\u{3040}'..='\u{309F}').contains(&c))
}

fn is_folder_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2013}' | '\u{2014}')
}

fn is_path_separator(c: char, windows: bool) -> bool {
    c == '/' || (windows && c == '\\')
}

fn looks_like_drive(text: &str, i: usize) -> bool {
    let bytes = text.as_bytes();
    is_boundary(bytes, i)
        && bytes.get(i).copied().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.get(i + 1) == Some(&b':')
}

fn looks_like_unc(text: &str, i: usize) -> bool {
    let bytes = text.as_bytes();
    is_boundary(bytes, i) && bytes.get(i) == Some(&b'\\') && bytes.get(i + 1) == Some(&b'\\')
}

fn looks_like_url(text: &str, i: usize) -> bool {
    let rest = text[i..].as_bytes();
    (rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://"))
        || (rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://"))
}

/// 空白の直後が、別のパスか URL か。
fn starts_another_path(text: &str, i: usize) -> bool {
    i < text.len()
        && (looks_like_url(text, i) || looks_like_drive(text, i) || looks_like_unc(text, i))
}

/// 空白の直後が別のドライブ、`\\`、URL のときだけ、その空白の前で名前を終える。
/// 同じ文字列の後ろにドライブがあっても、空白の直後でなければ名前の続きである。
fn user_whitespace_should_stop(text: &str, j: usize) -> bool {
    starts_another_path(text, j)
}

/// 利用者の名前。区切り・引用符・改行・ファイル名に使えない文字までを名前にする。
/// 空白の直後が別のドライブ、`\\`、URL のときは、その空白の前で止める。
fn consume_user_segment(text: &str, start: usize) -> usize {
    let mut i = start;
    while i < text.len() {
        let Some((next, c)) = next_char(text, i) else {
            break;
        };
        if ends_user_name(c) {
            break;
        }
        if c.is_whitespace() {
            let after = skip_whitespace(text, next);
            if user_whitespace_should_stop(text, after) {
                break;
            }
        }
        i = next;
    }
    i
}

/// `start` の直前にある区切りの種類。空白の先では、ここにある種類だけを区切りと数える。
fn separator_kinds_before(text: &str, start: usize) -> (bool, bool) {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut back = false;
    let mut slash = false;
    while i > 0 && is_separator(bytes[i - 1]) {
        i -= 1;
        match bytes[i] {
            b'\\' => back = true,
            b'/' => slash = true,
            _ => {}
        }
    }
    if !back && !slash {
        (true, true)
    } else {
        (back, slash)
    }
}

fn counts_as_separator(c: char, windows: bool, back: bool, slash: bool) -> bool {
    (c == '/' && slash) || (c == '\\' && windows && back)
}

/// `j` より先に、すでに使っている種類の区切りがあるか。
/// `://`、ファイル名に使えない文字、句点・読点が先なら区切りとしない。
/// 閉じ括弧はフォルダ名の一部なので、その先の区切りも見る（`(株)ABC\案件`）。
/// まだ使っていない種類の区切り（`\` のパスにある `/` など）では延ばさない。
fn separator_before_hard_end(
    text: &str,
    mut j: usize,
    windows: bool,
    back: bool,
    slash: bool,
) -> bool {
    while j < text.len() {
        if text[j..].starts_with("://") || looks_like_url(text, j) {
            return false;
        }
        let Some((next, c)) = next_char(text, j) else {
            return false;
        };
        if is_hard_terminator(c) || is_sentence_punct(c) {
            return false;
        }
        if counts_as_separator(c, windows, back, slash) {
            return true;
        }
        if c == '\\' || c == '/' {
            return false;
        }
        j = next;
    }
    false
}

fn has_filename_extension(token: &str) -> bool {
    let Some((stem, ext)) = token.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 16
        && ext.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

/// 空白の次から、拡張子で終わるファイル名の終わりを返す。
/// 空白が続いても、拡張子の語までを含める。語末の閉じ括弧と句読点は拡張子に含めない。
/// ひらがなで始まる語の前では止め、失敗の理由の文は含めない。
fn filename_token_end(text: &str, start: usize) -> Option<usize> {
    if start >= text.len() || starts_another_path(text, start) || text[start..].starts_with("://") {
        return None;
    }
    let mut j = start;
    loop {
        if j >= text.len() || starts_another_path(text, j) || starts_with_hiragana(text, j) {
            return None;
        }
        let word_start = j;
        let mut word_end = j;
        while word_end < text.len() && !text[word_end..].starts_with("://") {
            let Some((next, c)) = next_char(text, word_end) else {
                break;
            };
            if c.is_whitespace()
                || is_hard_terminator(c)
                || is_soft_terminator(c)
                || c == '\\'
                || c == '/'
            {
                break;
            }
            word_end = next;
        }
        if word_end == word_start {
            return None;
        }
        if has_filename_extension(&text[word_start..word_end]) {
            return Some(word_end);
        }
        let Some((next, c)) = next_char(text, word_end) else {
            return None;
        };
        if !c.is_whitespace() {
            return None;
        }
        j = skip_whitespace(text, next);
    }
}

/// 空白の直後が `-` のフォルダ名なら、その名前の終わりを返す。
/// 句点・読点・閉じ括弧・引用符・`:` の前までとする。ひらがなで始まる語の前では止める。
fn hyphen_folder_end(text: &str, start: usize) -> Option<usize> {
    let (after_dash, dash) = next_char(text, start)?;
    if !is_folder_dash(dash) {
        return None;
    }
    let mut j = skip_whitespace(text, after_dash);
    if starts_another_path(text, j) || starts_with_hiragana(text, j) {
        return None;
    }
    let mut end = j;
    let mut saw_name = false;
    while j < text.len() {
        let (next, c) = next_char(text, j)?;
        if c.is_whitespace() {
            let after = skip_whitespace(text, next);
            if after >= text.len()
                || starts_with_hiragana(text, after)
                || starts_another_path(text, after)
                || text[after..].starts_with("://")
            {
                break;
            }
            let Some((_, n)) = next_char(text, after) else {
                break;
            };
            if is_hard_terminator(n)
                || is_sentence_punct(n)
                || is_closing_delimiter(n)
                || n == '\\'
                || n == '/'
            {
                break;
            }
            j = after;
            continue;
        }
        if is_hard_terminator(c)
            || is_sentence_punct(c)
            || is_closing_delimiter(c)
            || c == '\\'
            || c == '/'
        {
            break;
        }
        saw_name = true;
        end = next;
        j = next;
    }
    saw_name.then_some(end)
}

/// 閉じ括弧・引用符の前まで、または空白を含まない1語が `:` の前で終わるとき、フォルダ名の続きの終わりを返す。
/// `-` で始まる名前は [`hyphen_folder_end`] が決める。
fn folder_tail_end(text: &str, start: usize) -> Option<usize> {
    if let Some(end) = hyphen_folder_end(text, start) {
        return Some(end);
    }
    if start >= text.len() || text[start..].starts_with("://") {
        return None;
    }
    if next_char(text, start).is_some_and(|(_, c)| is_folder_dash(c)) {
        return None;
    }
    let mut j = start;
    let mut saw = false;
    let mut saw_space = false;
    while j < text.len() {
        if text[j..].starts_with("://") || looks_like_url(text, j) {
            return None;
        }
        if starts_another_path(text, j) {
            return saw.then_some(j);
        }
        let (next, c) = next_char(text, j)?;
        if c == ':' {
            // `access denied:` のように空白を含む続きは、失敗の理由として残す。
            return if saw && !saw_space { Some(j) } else { None };
        }
        if c == '"' || is_closing_delimiter(c) {
            return saw.then_some(j);
        }
        if is_hard_terminator(c) || is_sentence_punct(c) || c == '\\' || c == '/' {
            return None;
        }
        if c.is_whitespace() {
            if saw {
                saw_space = true;
            }
        } else {
            saw = true;
        }
        j = next;
    }
    None
}

/// 区切りのあとのパス。
/// `windows` のときは `\` と `/` の両方を区切りにする。
/// 括弧や `#` などは、その先に、すでに使っている種類の区切りがあるときだけパスの続きにする。
/// 空白は、その区切りがあるとき、拡張子のあるファイル名のとき、閉じ括弧・引用符・`:` の前までのフォルダ名のとき、
/// 直後が `-` のフォルダ名のときに含める。句点・読点と、その後ろの文は含めない。
fn consume_path_body(text: &str, start: usize, windows: bool) -> usize {
    let (mut back, mut slash) = separator_kinds_before(text, start);
    let mut i = start;
    let mut saw_segment = false;
    while i < text.len() {
        let Some((next, c)) = next_char(text, i) else {
            break;
        };
        if is_hard_terminator(c) {
            break;
        }
        if c.is_whitespace() {
            let after = skip_whitespace(text, next);
            if separator_before_hard_end(text, after, windows, back, slash) {
                i = after;
                continue;
            }
            if let Some(file_end) = filename_token_end(text, after) {
                saw_segment = true;
                i = file_end;
                continue;
            }
            if let Some(name_end) = folder_tail_end(text, after) {
                saw_segment = true;
                i = name_end;
                continue;
            }
            break;
        }
        if is_soft_terminator(c) {
            if separator_before_hard_end(text, next, windows, back, slash) {
                i = next;
                continue;
            }
            break;
        }
        if is_path_separator(c, windows) {
            if c == '\\' {
                back = true;
            } else if c == '/' {
                slash = true;
            }
            i = next;
            continue;
        }
        if c == '\\' || c == '/' {
            break;
        }
        saw_segment = true;
        i = next;
    }
    if saw_segment {
        i
    } else {
        start
    }
}

/// URL のクエリ（`?` から後ろ。署名つきのダウンロードの URL などに、使い捨ての鍵が入る）を `?<query>` に置き換える。
fn mask_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(scheme) = [lower.find("https://"), lower.find("http://")].into_iter().flatten().min() else {
            out.push_str(rest);
            return out;
        };
        let url_end = rest[scheme..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | '<'))
            .map_or(rest.len(), |at| scheme + at);
        let url = &rest[scheme..url_end];
        out.push_str(&rest[..scheme]);
        match url.find('?') {
            Some(query) => {
                out.push_str(&url[..query]);
                out.push_str("?<query>");
            }
            None => out.push_str(url),
        }
        rest = &rest[url_end..];
    }
}

/// API キーの形の文字列・URL のクエリ・ローカルのパスを伏せる（長さは切らない）。
/// URL のクエリは、パスより先に伏せる。
pub fn mask_text(text: &str) -> String {
    mask_local_paths(&mask_url_queries(&redact_api_keys(text)))
}

/// ログに書く文字列を整える: [`mask_text`] で伏せ、[`MAX_TEXT_CHARS`] 文字で切る。
pub fn sanitize_text(text: &str) -> String {
    let masked = mask_text(text);
    if masked.chars().count() <= MAX_TEXT_CHARS {
        return masked;
    }
    let mut cut: String = masked.chars().take(MAX_TEXT_CHARS).collect();
    cut.push('…');
    cut
}

/// 値の中の文字列をすべて [`sanitize_text`] で整え、値の数を [`MAX_VALUES`] までにする。
/// 上限を超えるときは、要素の多い配列の末尾から要素をまとめて落とす。
/// [`PROTECTED_ARRAYS`] は、ほかに短くできる配列があるあいだは落とさない。
/// 落とした要素の枠だけを空のオブジェクトとして残さない。
/// 配列を落としても超えるときは、要素の多いオブジェクトから欄を 1 つずつ落とす。
pub fn sanitize_value(value: Value) -> Value {
    let mut value = value;
    shrink_to_budget(&mut value, MAX_VALUES);
    mask_value(value)
}

/// 文字列だけを伏せる。値の数は削らない。
/// 保存と提出の zip は、書くときに合わせた個数を、もう一度削らない。
pub(crate) fn mask_logged_value(value: Value) -> Value {
    mask_value(value)
}

/// ログに残した値から、調べるたびに変わる経過と通知の時刻、最上位の `changed` を除く。
/// `changed` は、その行を変化で書いたかを示す値なので、最上位のオブジェクトからだけ除く。
/// 入れ子の `micStore.changed`（Start か Stop が変わった記録）は、変化の判定に含める。
/// `notifiedAtMs` は、拡張機能が通知を送った時刻で、会議のあいだ約 5 秒ごとに変わる。
/// 会議の検出は、この形が変わったときだけ、様子が変わったものとして書く。
pub fn stable_fields(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("changed");
    }
    strip_named(
        &mut value,
        &[
            "confirmingMs",
            "sinceStartSec",
            "sinceStopSec",
            "notifiedAtMs",
        ],
    );
    value
}

fn count_values(value: &Value) -> usize {
    1 + match value {
        Value::Array(items) => items.iter().map(count_values).sum(),
        Value::Object(map) => map.values().map(count_values).sum(),
        _ => 0,
    }
}

fn shrink_to_budget(value: &mut Value, budget: usize) {
    while count_values(value) > budget {
        if !drop_one_array_element(value) && !drop_one_field(value) {
            break;
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Index(usize),
    Key(String),
}

struct ArrayTarget {
    len: usize,
    protected: bool,
    path: Vec<Step>,
}

fn drop_one_array_element(value: &mut Value) -> bool {
    let Some(target) = find_array(value) else {
        return false;
    };
    pop_at(value, &target.path)
}

/// 短くする配列。保護していない配列のうち最も長いものを優先し、無ければ保護している配列を返す。
fn find_array(value: &Value) -> Option<ArrayTarget> {
    let mut best: Option<ArrayTarget> = None;
    let mut path = Vec::new();
    walk_arrays(value, "", &mut path, &mut best);
    best
}

fn walk_arrays(value: &Value, key: &str, path: &mut Vec<Step>, best: &mut Option<ArrayTarget>) {
    match value {
        Value::Array(items) => {
            if !items.is_empty() {
                let candidate = ArrayTarget {
                    len: items.len(),
                    protected: PROTECTED_ARRAYS.contains(&key),
                    path: path.clone(),
                };
                let replace = match best {
                    None => true,
                    Some(current) => match (candidate.protected, current.protected) {
                        (false, true) => true,
                        (true, false) => false,
                        _ => {
                            candidate.len > current.len
                                || (candidate.len == current.len && candidate.path > current.path)
                        }
                    },
                };
                if replace {
                    *best = Some(candidate);
                }
            }
            for (index, item) in items.iter().enumerate() {
                path.push(Step::Index(index));
                walk_arrays(item, "", path, best);
                path.pop();
            }
        }
        Value::Object(map) => {
            for (child_key, child) in map {
                path.push(Step::Key(child_key.clone()));
                walk_arrays(child, child_key, path, best);
                path.pop();
            }
        }
        _ => {}
    }
}

fn pop_at(value: &mut Value, path: &[Step]) -> bool {
    if path.is_empty() {
        return match value {
            Value::Array(items) => items.pop().is_some(),
            _ => false,
        };
    }
    match (&path[0], value) {
        (Step::Key(key), Value::Object(map)) => {
            map.get_mut(key).is_some_and(|child| pop_at(child, &path[1..]))
        }
        (Step::Index(index), Value::Array(items)) => items
            .get_mut(*index)
            .is_some_and(|child| pop_at(child, &path[1..])),
        _ => false,
    }
}

fn drop_one_field(value: &mut Value) -> bool {
    let mut best_len = 0usize;
    let mut best_path = Vec::new();
    let mut path = Vec::new();
    walk_objects(value, &mut path, &mut best_len, &mut best_path);
    if best_len == 0 {
        return false;
    }
    remove_last_key(value, &best_path)
}

fn walk_objects(value: &Value, path: &mut Vec<Step>, best_len: &mut usize, best_path: &mut Vec<Step>) {
    match value {
        Value::Object(map) => {
            if map.len() > *best_len {
                *best_len = map.len();
                *best_path = path.clone();
            }
            for (key, child) in map {
                path.push(Step::Key(key.clone()));
                walk_objects(child, path, best_len, best_path);
                path.pop();
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(Step::Index(index));
                walk_objects(item, path, best_len, best_path);
                path.pop();
            }
        }
        _ => {}
    }
}

fn remove_last_key(value: &mut Value, path: &[Step]) -> bool {
    if path.is_empty() {
        let Value::Object(map) = value else {
            return false;
        };
        let Some(key) = map.keys().next_back().cloned() else {
            return false;
        };
        map.remove(&key);
        return true;
    }
    match (&path[0], value) {
        (Step::Key(key), Value::Object(map)) => map
            .get_mut(key)
            .is_some_and(|child| remove_last_key(child, &path[1..])),
        (Step::Index(index), Value::Array(items)) => items
            .get_mut(*index)
            .is_some_and(|child| remove_last_key(child, &path[1..])),
        _ => false,
    }
}

fn mask_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(sanitize_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(mask_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, child)| (sanitize_text(&key), mask_value(child)))
                .collect(),
        ),
        other => other,
    }
}

fn strip_named(value: &mut Value, names: &[&str]) {
    match value {
        Value::Array(items) => {
            for item in items {
                strip_named(item, names);
            }
        }
        Value::Object(map) => {
            for name in names {
                map.remove(*name);
            }
            for child in map.values_mut() {
                strip_named(child, names);
            }
        }
        _ => {}
    }
}

/// ログに書く時刻の形（RFC 3339、ミリ秒まで、PC の時刻帯）。
pub fn format_time<Tz: TimeZone>(at: &DateTime<Tz>) -> String {
    at.with_timezone(&Local).to_rfc3339_opts(SecondsFormat::Millis, false)
}

/// UNIX ミリ秒の時刻を、[`format_time`] の形にする。
pub fn format_ms(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|t| format_time(&t))
        .unwrap_or_default()
}

struct Writer {
    /// いま書いているファイルの日付
    day: Option<NaiveDate>,
    /// その日のファイルの大きさ
    size: u64,
    /// その日の上限に達したことを書いたか
    capped: bool,
}

/// デバッグ用のログ。アプリに 1 つ置き、どのスレッドからでも書ける。
pub struct DebugLog {
    dir: PathBuf,
    writer: Mutex<Writer>,
    /// 「詳しい記録」を続ける期限（UNIX ミリ秒）。0 ならオフ
    verbose_until: AtomicI64,
    /// 期限が過ぎてオフに戻した「詳しい記録」の期限（UNIX ミリ秒）。0 ならなし。
    /// 呼び出す側が [`DebugLog::take_expired`] で受け取り、保存してある期限を消す
    expired: AtomicI64,
}

impl DebugLog {
    /// `dir`（ふつうはアプリのデータの場所の `logs/`）にログを書く。フォルダを作る。
    /// 古いファイルは、最初の 1 行を書くとき（と、日付が変わったとき）に消す。
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            writer: Mutex::new(Writer {
                day: None,
                size: 0,
                capped: false,
            }),
            verbose_until: AtomicI64::new(0),
            expired: AtomicI64::new(0),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 「詳しい記録」の期限を決める（`None` ならオフ）。
    pub fn set_verbose_until(&self, until_ms: Option<i64>) {
        self.verbose_until.store(until_ms.unwrap_or(0), Ordering::SeqCst);
    }

    /// 「詳しい記録」の期限（`now_ms` の時点でオフなら `None`）。
    pub fn verbose_until(&self, now_ms: i64) -> Option<i64> {
        let until = self.verbose_until.load(Ordering::SeqCst);
        (until > now_ms).then_some(until)
    }

    /// 出来事を書く（いまの時刻で）。
    pub fn write(&self, level: Level, source: Source, event: &str, fields: Value) {
        self.write_at(Local::now(), level, source, event, fields);
    }

    /// 「詳しい記録」の期限が `at` までに過ぎていたら、オフに戻し、戻したこと（`log.verbose.ended`）を
    /// `at` の日のファイルに 1 行書く。戻したなら、過ぎた期限を返す（同じ期限について 1 回だけ）。
    /// アプリを止めている間に期限が過ぎたときは、起動して期限を読み込んだあとに呼ぶ。
    pub fn expire_verbose_at<Tz: TimeZone>(&self, at: DateTime<Tz>) -> Option<i64> {
        let at = at.with_timezone(&Local);
        let mut writer = self.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.expire_verbose(&mut writer, at)
    }

    fn expire_verbose(&self, writer: &mut Writer, at: DateTime<Local>) -> Option<i64> {
        let until = self.verbose_until.load(Ordering::SeqCst);
        if until == 0 || until > at.timestamp_millis() {
            return None;
        }
        // 書く人は writer の鍵を持っているので、ここで戻せるのは 1 回だけ
        self.verbose_until.store(0, Ordering::SeqCst);
        let mut fields = Map::new();
        fields.insert("until".into(), Value::String(format_ms(until)));
        self.append(
            writer,
            at,
            Line {
                at: format_time(&at),
                level: Level::Info,
                source: Source::App,
                event: "log.verbose.ended".into(),
                fields,
            },
        );
        self.expired.store(until, Ordering::SeqCst);
        Some(until)
    }

    /// 期限が過ぎてオフに戻した「詳しい記録」の期限を、1 回だけ返す（保存してある期限を消すため）。
    pub fn take_expired(&self) -> Option<i64> {
        let until = self.expired.swap(0, Ordering::SeqCst);
        (until != 0).then_some(until)
    }

    /// `at` の時刻の出来事として書く。書けなかったとき（ディスクがいっぱい など）は、何もしない。
    /// 「詳しい記録」の期限が過ぎていたら、先にオフに戻す（[`DebugLog::expire_verbose_at`]）。
    pub fn write_at<Tz: TimeZone>(&self, at: DateTime<Tz>, level: Level, source: Source, event: &str, fields: Value) {
        let at = at.with_timezone(&Local);
        let now_ms = at.timestamp_millis();
        let mut writer = self.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.expire_verbose(&mut writer, at);
        if level == Level::Detail && self.verbose_until(now_ms).is_none() {
            return;
        }
        let event = if valid_event_name(event) { event.to_string() } else { "invalid-event-name".to_string() };
        let fields = match sanitize_value(fields) {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("value".into(), other);
                map
            }
        };
        self.append(
            &mut writer,
            at,
            Line {
                at: format_time(&at),
                level,
                source,
                event,
                fields,
            },
        );
    }

    fn append(&self, writer: &mut Writer, at: DateTime<Local>, line: Line) {
        let day = at.date_naive();
        if writer.day != Some(day) {
            // 日付が変わったら（起動して最初の 1 行も）、古いファイルを消してから、その日のファイルに移る
            self.prune(day);
            writer.day = Some(day);
            let path = self.dir.join(file_name(day));
            writer.size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            // 起動し直す前に上限に達していた日は、そのまま書かない（上限に達したことを書き直さない）
            writer.capped = ends_with_full_marker(&path);
        }
        if writer.capped {
            return;
        }
        let Ok(mut text) = serde_json::to_string(&line) else {
            return;
        };
        text.push('\n');
        let line_bytes = text.len() as u64;
        if writer.size + line_bytes > MAX_FILE_BYTES {
            writer.capped = true;
            let marker = Line {
                at: line.at.clone(),
                level: Level::Info,
                source: Source::App,
                event: FULL_EVENT.into(),
                fields: Map::new(),
            };
            if let Ok(mut text) = serde_json::to_string(&marker) {
                text.push('\n');
                let _ = self.append_raw(day, &text);
            }
            return;
        }
        if self.append_raw(day, &text).is_ok() {
            writer.size += line_bytes;
        }
    }

    fn append_raw(&self, day: NaiveDate, text: &str) -> io::Result<()> {
        let mut file: File = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(file_name(day)))?;
        file.write_all(text.as_bytes())
    }

    /// ログのファイル（古い順）。
    pub fn files(&self) -> Vec<PathBuf> {
        list_files(&self.dir).into_iter().map(|(_, path, _)| path).collect()
    }

    /// `today` から数えて [`KEEP_DAYS`] 日より前のファイルを消し、合計が [`MAX_TOTAL_BYTES`] を超えるなら、
    /// 古いファイルから消す（今日のファイルは消さない）。
    pub fn prune(&self, today: NaiveDate) {
        let oldest_kept = today - chrono::Duration::days(KEEP_DAYS - 1);
        let mut kept = Vec::new();
        for (day, path, size) in list_files(&self.dir) {
            if day < oldest_kept {
                let _ = fs::remove_file(&path);
            } else {
                kept.push((day, path, size));
            }
        }
        let mut total: u64 = kept.iter().map(|(_, _, size)| size).sum();
        for (day, path, size) in kept {
            if total <= MAX_TOTAL_BYTES || day >= today {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total -= size;
            }
        }
    }
}

/// ファイルの最後の行が、上限に達したことを書いた行か。
fn ends_with_full_marker(path: &Path) -> bool {
    const TAIL: u64 = 512;
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() {
        return false;
    }
    let tail = String::from_utf8_lossy(&tail);
    tail.trim_end()
        .rsplit('\n')
        .next()
        .and_then(|line| serde_json::from_str::<Line>(line).ok())
        .is_some_and(|line| line.event == FULL_EVENT)
}

/// `dir` の中のログのファイル（日付・パス・大きさ）を、古い順に返す。
fn list_files(dir: &Path) -> Vec<(NaiveDate, PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(NaiveDate, PathBuf, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let day = day_of(&entry.file_name().to_string_lossy())?;
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            Some((day, entry.path(), meta.len()))
        })
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(text: &str) -> DateTime<Local> {
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        Local.from_local_datetime(&naive).single().unwrap()
    }

    fn lines(path: &Path) -> Vec<Line> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// 日ごとのファイルに、1 行に 1 つの出来事を JSON で書く。
    // [LOG-001]
    #[test]
    fn writes_one_json_line_per_event_into_a_file_per_day() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path().join(DIR_NAME)).unwrap();
        log.write_at(at("2026-11-26 23:59"), Level::Info, Source::App, "app.started", json!({ "appVersion": "0.4.1" }));
        log.write_at(at("2026-11-27 00:01"), Level::Error, Source::Ui, "ui.error", json!({ "message": "失敗" }));
        log.write_at(at("2026-11-27 00:02"), Level::Info, Source::App, "Bad Name!", json!(null));

        let names: Vec<String> = log
            .files()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["kiroscribe-20261126.log", "kiroscribe-20261127.log"]);
        let first = lines(&log.files()[0]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].event, "app.started");
        assert_eq!(first[0].level, Level::Info);
        assert_eq!(first[0].source, Source::App);
        assert_eq!(first[0].fields["appVersion"], "0.4.1");
        assert!(first[0].at.starts_with("2026-11-26T23:59:00.000"), "{}", first[0].at);
        let second = lines(&log.files()[1]);
        assert_eq!(second[0].source, Source::Ui);
        assert_eq!(second[0].level, Level::Error);
        assert_eq!(second[1].event, "invalid-event-name");
        assert!(second[1].fields.is_empty());
    }

    /// 7 日より前のファイルと、合計 20MB を超えた分（古いものから）を消す。1 日のファイルは 10MB まで。
    // [LOG-002]
    #[test]
    fn old_and_oversized_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join(DIR_NAME);
        fs::create_dir_all(&logs).unwrap();
        let day = |d: u32| NaiveDate::from_ymd_opt(2026, 11, d).unwrap();
        // 11/20 は 7 日より前（11/27 から数えて 8 日目）。11/21〜11/23 は合わせて 20MB を超える
        fs::write(logs.join(file_name(day(20))), b"old").unwrap();
        for d in [21, 22, 23] {
            fs::write(logs.join(file_name(day(d))), vec![b'x'; 8 * 1024 * 1024]).unwrap();
        }
        fs::write(logs.join(file_name(day(26))), b"keep").unwrap();
        fs::write(logs.join("README.txt"), b"not a log").unwrap();

        let log = DebugLog::open(&logs).unwrap();
        log.prune(day(27));
        let names: Vec<String> = log
            .files()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec![file_name(day(22)), file_name(day(23)), file_name(day(26))]);
        assert!(logs.join("README.txt").exists(), "ログでないファイルは消さない");

        // 日付が変わって最初に書くときにも消す（11/22 が 7 日より前になる）
        log.write_at(at("2026-11-29 09:00"), Level::Info, Source::App, "app.started", json!({}));
        assert!(!logs.join(file_name(day(22))).exists());
        assert!(logs.join(file_name(day(23))).exists());

        // 1 日のファイルが上限に達したら、それ以上は書かず、達したことを 1 行だけ書く
        let today = logs.join(file_name(day(29)));
        let size_before = fs::metadata(&today).unwrap().len();
        let filler = "x".repeat(MAX_TEXT_CHARS);
        let per_line = serde_json::to_string(&json!({ "a": filler, "b": filler, "c": filler })).unwrap().len() as u64;
        let needed = (MAX_FILE_BYTES - size_before) / per_line + 10;
        for _ in 0..needed {
            log.write_at(
                at("2026-11-29 09:01"),
                Level::Info,
                Source::App,
                "filler",
                json!({ "a": filler, "b": filler, "c": filler }),
            );
        }
        let size = fs::metadata(&today).unwrap().len();
        assert!(size <= MAX_FILE_BYTES + 200, "{size}");
        let written = fs::read_to_string(&today).unwrap();
        assert_eq!(written.matches("log.file.full").count(), 1);
        assert!(written.trim_end().ends_with('}'));
        assert!(written.lines().last().unwrap().contains("log.file.full"));
    }

    /// 「詳しい記録」は、期限までの間だけ書き、期限が過ぎたらオフに戻して、戻したことを、そのときの日のファイルに 1 回だけ書く。
    // [LOG-010]
    #[test]
    fn detail_is_written_only_until_the_verbose_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let start = at("2026-11-27 10:00");
        log.write_at(start, Level::Detail, Source::App, "meeting.poll", json!({ "n": 1 }));
        log.set_verbose_until(Some(start.timestamp_millis() + VERBOSE_MS));
        assert_eq!(log.verbose_until(start.timestamp_millis()), Some(start.timestamp_millis() + VERBOSE_MS));
        log.write_at(start, Level::Detail, Source::App, "meeting.poll", json!({ "n": 2 }));
        log.write_at(at("2026-11-28 09:59"), Level::Detail, Source::App, "meeting.poll", json!({ "n": 3 }));
        log.write_at(at("2026-11-28 10:01"), Level::Detail, Source::App, "meeting.poll", json!({ "n": 4 }));
        log.write_at(at("2026-11-28 10:02"), Level::Info, Source::App, "app.exit", json!({}));
        assert_eq!(log.verbose_until(at("2026-11-28 10:01").timestamp_millis()), None);

        let all: Vec<Line> = log.files().iter().flat_map(|p| lines(p)).collect();
        let summary: Vec<String> = all
            .iter()
            .map(|l| match l.fields.get("n") {
                Some(n) => format!("{}:{n}", l.event),
                None => l.event.clone(),
            })
            .collect();
        assert_eq!(summary, vec!["meeting.poll:2", "meeting.poll:3", "log.verbose.ended", "app.exit"]);
        assert!(all[2].at.starts_with("2026-11-28T10:01:00.000"), "オフに戻したときの時刻で書く: {}", all[2].at);
        assert_eq!(all[2].fields["until"], format_ms(start.timestamp_millis() + VERBOSE_MS));
        assert_eq!(log.take_expired(), Some(start.timestamp_millis() + VERBOSE_MS), "保存した期限を消せるよう、過ぎた期限を渡す");
        assert_eq!(log.take_expired(), None, "渡すのは 1 回だけ");
    }

    /// アプリを止めている間に期限が過ぎたときは、起動して期限を読み込んだときに、その日のファイルに 1 回だけ書く。
    /// 期限が日付をまたいで過ぎていても、前の日のファイルには書かない。
    // [LOG-010]
    #[test]
    fn a_deadline_passed_while_stopped_is_ended_once_in_todays_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let until = at("2026-11-26 10:00").timestamp_millis();
        log.set_verbose_until(Some(until));
        assert_eq!(log.expire_verbose_at(at("2026-11-28 08:00")), Some(until));
        assert_eq!(log.expire_verbose_at(at("2026-11-28 08:00")), None, "2 回目は書かない");
        log.write_at(at("2026-11-28 08:01"), Level::Info, Source::App, "app.started", json!({}));
        assert_eq!(log.take_expired(), Some(until));
        assert_eq!(log.verbose_until(at("2026-11-28 08:00").timestamp_millis()), None);

        let names: Vec<String> = log
            .files()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["kiroscribe-20261128.log"]);
        let written = lines(&log.files()[0]);
        let events: Vec<&str> = written.iter().map(|l| l.event.as_str()).collect();
        assert_eq!(events, vec!["log.verbose.ended", "app.started"]);
        assert!(written[0].at.starts_with("2026-11-28T08:00:00.000"), "{}", written[0].at);
        assert_eq!(written[0].fields["until"], format_ms(until));

        // 期限内なら、何もしない
        log.set_verbose_until(Some(at("2026-11-29 08:00").timestamp_millis()));
        assert_eq!(log.expire_verbose_at(at("2026-11-28 09:00")), None);
        assert_eq!(log.take_expired(), None);
    }

    /// 1 日のファイルが上限に達したあとに起動し直しても、上限に達したことを書き直さない。
    // [LOG-002]
    #[test]
    fn a_full_day_stays_full_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file_name(NaiveDate::from_ymd_opt(2026, 11, 27).unwrap()));
        let marker = serde_json::to_string(&Line {
            at: "2026-11-27T09:00:00.000+09:00".into(),
            level: Level::Info,
            source: Source::App,
            event: FULL_EVENT.into(),
            fields: Map::new(),
        })
        .unwrap();
        let mut full = vec![b'x'; (MAX_FILE_BYTES - 100) as usize];
        full.push(b'\n');
        full.extend_from_slice(marker.as_bytes());
        full.push(b'\n');
        fs::write(&path, &full).unwrap();
        for _ in 0..2 {
            // 起動し直すたびに、ログを開き直す
            let log = DebugLog::open(dir.path()).unwrap();
            log.write_at(at("2026-11-27 10:00"), Level::Info, Source::App, "app.started", json!({}));
        }
        assert_eq!(fs::read(&path).unwrap(), full, "上限に達した日には、もう書かない");

        // 上限に達していない日は、起動し直しても書き足す
        let other = dir.path().join(file_name(NaiveDate::from_ymd_opt(2026, 11, 28).unwrap()));
        fs::write(&other, format!("{marker}\n{}\n", serde_json::to_string(&json!({"event": "x"})).unwrap())).unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.write_at(at("2026-11-28 10:00"), Level::Info, Source::App, "app.started", json!({}));
        assert!(fs::read_to_string(&other).unwrap().contains("app.started"));
    }

    /// 値が多すぎるときは、要素の多い配列の末尾から要素をまとめて落とす。
    /// 判定・理由・段階と、記録を開けたか・件数は残る。残した記録の中身は空にしない。
    /// 変わった記録と録音セッションは、記録の一覧より先に残す。
    // [LOG-005][LOG-009]
    #[test]
    fn bulky_arrays_are_shortened_without_empty_objects() {
        let entry = |n: usize| {
            json!({
                "name": format!("app{n}.exe"), "nameKind": "exe", "location": "ProgramFiles", "app": null,
                "browser": false, "inUse": false, "start": "1", "stop": "2", "sinceStartSec": 3, "sinceStopSec": 4,
            })
        };
        let changed = |n: usize| {
            json!({ "name": format!("changed{n}.exe"), "location": "ProgramFiles", "start": "10", "stop": "20" })
        };
        let session = |n: usize| json!({ "name": format!("session{n}.exe"), "state": "active", "count": 1 });
        let fields = json!({
            "micInUse": ["chrome.exe"],
            "verdict": "noMicUse",
            "why": "理由",
            "app": null,
            "phase": "idle",
            "phaseApp": null,
            "micStore": {
                "opened": true,
                "total": 400,
                "entries": (0..400).map(entry).collect::<Vec<_>>(),
                "changedTotal": 8,
                "changed": (0..8).map(changed).collect::<Vec<_>>(),
            },
            "captureSessions": {
                "opened": true,
                "total": 8,
                "sessions": (0..8).map(session).collect::<Vec<_>>(),
            },
        });
        let kept = sanitize_value(fields);
        assert_eq!(kept["verdict"], "noMicUse");
        assert_eq!(kept["why"], "理由");
        assert_eq!(kept["phase"], "idle");
        assert_eq!(
            (&kept["micStore"]["opened"], &kept["micStore"]["total"]),
            (&json!(true), &json!(400))
        );
        let entries = kept["micStore"]["entries"].as_array().unwrap();
        assert!(entries.len() < 400, "末尾の記録は落とす");
        assert!(!entries.is_empty());
        assert!(
            entries.iter().all(|row| row["name"].as_str().is_some_and(|name| !name.is_empty())),
            "残した記録を空のオブジェクトにしない: {entries:?}"
        );
        assert_eq!(entries[0]["name"], "app0.exe");
        let changed_rows = kept["micStore"]["changed"].as_array().unwrap();
        assert_eq!(changed_rows.len(), 8);
        assert!(changed_rows.iter().all(|row| row["name"].as_str().is_some() && row["start"].as_str().is_some()));
        let sessions = kept["captureSessions"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 8);
        assert_eq!(sessions[0]["name"], "session0.exe");
        assert_eq!(sessions[0]["state"], "active");
        assert!(count_values(&kept) <= MAX_VALUES);
    }

    /// API キーの形の文字列と、ローカルのパスを伏せ、長い文字列は切る。
    /// 利用者の名前は `<user>`、その続きと別のドライブは `<path>`。
    // [LOG-009]
    #[test]
    fn secrets_and_user_names_are_masked_and_long_text_is_cut() {
        assert_eq!(
            sanitize_text("Incorrect API key provided: sk-proj-abcdEFGH1234"),
            "Incorrect API key provided: （キーは表示しません）"
        );
        assert_eq!(
            sanitize_text(r"C:\Users\山田 太郎\AppData\Roaming\com.kiroscribe.app\logs"),
            r"C:\Users\<user>\<path>"
        );
        assert_eq!(
            sanitize_text("/home/taro/.local/share/x"),
            "/home/<user>/<path>"
        );
        assert_eq!(
            sanitize_text("/Users/hanako/Library"),
            "/Users/<user>/<path>"
        );
        // 小文字にすると長さが変わる文字が前にあっても伏せる
        assert_eq!(
            sanitize_text(r"İ C:\USERS\taro\x"),
            r"İ C:\USERS\<user>\<path>"
        );
        // 区切りが \\ と書かれたパス（JSON や {:?} の中）も伏せる
        assert_eq!(
            sanitize_text(r#"open "C:\\Users\\山田 太郎\\AppData\\x.db": denied"#),
            r#"open "C:\\Users\\<user>\\<path>": denied"#
        );
        assert_eq!(sanitize_text("C:/Users/taro"), "C:/Users/<user>");
        assert_eq!(sanitize_text(r"C:\Users\山田 太郎"), r"C:\Users\<user>");
        assert_eq!(
            sanitize_text("/usersettings/x and /home/"),
            "/usersettings/x and /home/"
        );
        assert_eq!(sanitize_text(r"D:\顧客\案件\file.docx"), r"D:\<path>");
        assert_eq!(sanitize_text("E:/仕事/案件"), "E:/<path>");
        assert_eq!(sanitize_text(r"\\server\share\顧客\a.docx"), r"\\<path>");
        assert_eq!(
            sanitize_text(r"C:\Program Files\App\tool.exe"),
            r"C:\<path>"
        );
        let startup = sanitize_text(
            r"データベース（C:\Users\taro\AppData\Roaming\dev.kiroscribe.desktop\kiroscribe.db）を開けませんでした",
        );
        assert_eq!(
            startup,
            r"データベース（C:\Users\<user>\<path>）を開けませんでした"
        );
        assert!(
            !startup.contains("taro") && !startup.contains("kiroscribe.db"),
            "{startup}"
        );
        // URL のクエリ（署名つきの URL の鍵など）は伏せる
        assert_eq!(
            sanitize_text("error sending request for url (https://example.com/a.zip?X-Amz-Signature=abc&x=1): timeout"),
            "error sending request for url (https://example.com/a.zip?<query>): timeout"
        );
        // 利用者のフォルダのパスの後ろに URL が続いても、URL のホストとクエリの伏せ字は残る
        let path_then_url = sanitize_text(
            r"save C:\Users\taro failed https://example.com/a.zip?X-Amz-Signature=abc",
        );
        assert!(
            !path_then_url.contains("X-Amz-Signature") && !path_then_url.contains("taro"),
            "{path_then_url}"
        );
        assert!(
            path_then_url.contains("example.com") && path_then_url.contains("?<query>"),
            "{path_then_url}"
        );
        let path_then_url = sanitize_text("/home/taro url=https://example.com/a?sig=abc");
        assert!(
            !path_then_url.contains("sig=abc") && !path_then_url.contains("taro"),
            "{path_then_url}"
        );
        assert!(
            path_then_url.contains("example.com") && path_then_url.contains("?<query>"),
            "{path_then_url}"
        );
        // もう一度伏せしても、同じ文のままになる（保存の zip で書き直すとき）
        for sample in [
            r"C:\Users\山田 太郎\AppData\Roaming\com.kiroscribe.app\logs",
            r"C:\Users\taro",
            r"C:\Users\<user>",
            r"C:\Users\<user>\<path>",
            r"D:\顧客\案件\file.docx",
            r"D:\<path>",
            r"\\server\share\顧客\a.docx",
            r"\\<path>",
            "/home/taro/.local/share/x",
            "/home/<user>/<path>",
            r"C:\Program Files\App\tool.exe",
        ] {
            let once = sanitize_text(sample);
            assert_eq!(sanitize_text(&once), once, "{sample} -> {once}");
        }
        // 前の版は利用者名だけを `<user>` にした。続きは、どの形でも `<path>` にする。
        for (sample, expected) in [
            (r"C:\Users\<user>\AppData\Roaming\kiroscribe.db", r"C:\Users\<user>\<path>"),
            ("C:/Users/<user>/Documents/顧客", "C:/Users/<user>/<path>"),
            ("/home/<user>/.local/share/顧客", "/home/<user>/<path>"),
            ("/Users/<user>/Library/顧客", "/Users/<user>/<path>"),
        ] {
            let once = sanitize_text(sample);
            assert_eq!(once, expected, "{sample}");
            assert_eq!(sanitize_text(&once), once, "{sample}");
        }
        let long = "あ".repeat(MAX_TEXT_CHARS + 50);
        let cut = sanitize_text(&long);
        assert_eq!(cut.chars().count(), MAX_TEXT_CHARS + 1);
        assert!(cut.ends_with('…'));

        let value = sanitize_value(json!({
            "message": "key sk-ant-api03-SECRET",
            "nested": { "path": r"C:\Users\someone\x.json", "list": ["sk-live-XYZ123", 1, true] },
        }));
        let text = value.to_string();
        assert!(
            !text.contains("SECRET") && !text.contains("XYZ123") && !text.contains("someone"),
            "{text}"
        );

        // 値の数が多すぎるときは、上限で打ち切る
        let many = sanitize_value(Value::Array(
            (0..MAX_VALUES + 50).map(|i| json!(i)).collect(),
        ));
        assert!(many.as_array().unwrap().len() < MAX_VALUES);
        assert!(count_values(&many) <= MAX_VALUES);

        // ファイルにも、伏せた形で書く
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.write(
            Level::Error,
            Source::Ui,
            "ui.error",
            json!({ "message": "bad key sk-test-openai-123456" }),
        );
        let written = fs::read_to_string(&log.files()[0]).unwrap();
        assert!(!written.contains("sk-test-openai"), "{written}");
    }

    /// フォルダ名に使える文字、区切りの混在、拡張 UNC、展開前の環境変数も伏せる。
    /// 区切りが二重の、すでに伏せた形は、もう一度通しても変わらない。
    // [LOG-009]
    #[test]
    fn local_paths_keep_folder_characters_and_stay_the_same_when_masked_again() {
        let cases = [
            (r"D:\顧客\(株)ABC商事\案件\見積.xlsx", r"D:\<path>"),
            (
                r"C:\Users\taro\Documents\新しいフォルダー (2)\顧客A\見積.xlsx",
                r"C:\Users\<user>\<path>",
            ),
            (r"D:\取引先\ABC（株）\見積.xlsx", r"D:\<path>"),
            (r"D:\案件\[2024]ABC社\見積.xlsx", r"D:\<path>"),
            (r"D:\dev\C#\顧客\x.cs", r"D:\<path>"),
            (r"D:\顧客\ABC社 見積書.xlsx を開けません", r"D:\<path> を開けません"),
            (r"C:\Users\taro (work)\AppData\Roaming\x", r"C:\Users\<user>\<path>"),
            (r"C:\Users\taro#2\Documents\顧客\x", r"C:\Users\<user>\<path>"),
            (r"\\?\UNC\server\share\顧客\a.docx", r"\\?\UNC\<path>"),
            (r"\\.\UNC\server\share\顧客\a.docx", r"\\.\UNC\<path>"),
            (r"\\?\C:\顧客\a.docx", r"\\?\C:\<path>"),
            (r"C:\Users\taro と D:\顧客\案件\a.docx", r"C:\Users\<user> D:\<path>"),
            (r"D:\顧客/案件/a.docx", r"D:\<path>"),
            (r"C:\Users\taro\Documents/顧客/a.docx", r"C:\Users\<user>\<path>"),
            (r"C:/Users/taro/Documents\顧客\a.docx", r"C:/Users/<user>/<path>"),
            (r"%USERPROFILE%\Documents\顧客\x", r"<path>"),
            (r"%HOMEDRIVE%%HOMEPATH%\顧客\x", r"<path>"),
            (r"「D:\顧客\案件」を読めません", r"「D:\<path>」を読めません"),
            (r"『D:\顧客\案件』を読めません", r"『D:\<path>』を読めません"),
            (r"C:\Program Files (x86)\App\tool.exe", r"C:\<path>"),
            (r"\\.\pipe\foo", r"\\<path>"),
            (r"C:\\Users\\<user>", r"C:\\Users\\<user>"),
            (r"C:\\Users\\<user>\\<path>", r"C:\\Users\\<user>\\<path>"),
            (r"C:\\Users\\taro\\AppData\\顧客", r"C:\\Users\\<user>\\<path>"),
            (r"C:\\Users\\<user>\\AppData\\顧客", r"C:\\Users\\<user>\\<path>"),
        ];
        for (sample, expected) in cases {
            let once = sanitize_text(sample);
            assert_eq!(once, expected, "{sample}");
            assert_eq!(sanitize_text(&once), once, "{sample} -> {once}");
        }
    }

    /// 空白や記号で切れていたファイル名・フォルダ名・利用者名をマスクし、パスの後ろの文は残す。
    /// 同じ文字列にもう一度マスクしても、結果は変わらない。
    // [LOG-009]
    #[test]
    fn spaced_names_are_masked_and_the_following_sentence_stays() {
        let cases = [
            (
                "「D:\\顧客\\ABC社 見積書.xlsx」を開けません",
                "「D:\\<path>」を開けません",
            ),
            (
                "D:\\顧客\\ABC社 見積書.xlsx）を開けません",
                "D:\\<path>）を開けません",
            ),
            ("D:\\顧客\\ABC社 見積書.xlsx。", "D:\\<path>。"),
            ("D:\\顧客\\ABC社 見積書.xlsx、", "D:\\<path>、"),
            ("D:\\顧客\\ABC社 見積書.xlsx，", "D:\\<path>，"),
            ("D:\\顧客\\ABC社 見積書.xlsx, 次", "D:\\<path>, 次"),
            ("D:\\顧客\\ABC社 見積書.xlsx; 次", "D:\\<path>; 次"),
            ("D:\\x 見積書.xlsx）", "D:\\<path>）"),
            ("D:\\x 見積書.xlsx。", "D:\\<path>。"),
            ("D:\\x 見積書.xlsx、", "D:\\<path>、"),
            ("D:\\x 見積書.xlsx，", "D:\\<path>，"),
            (
                "D:\\顧客\\ABC社 第2回 見積書.xlsx を開けません",
                "D:\\<path> を開けません",
            ),
            ("D:\\顧客\\ABC社 第2回 見積書.xlsx。", "D:\\<path>。"),
            (
                "データベース（C:\\Users\\taro\\Documents\\会議 メモ.db）を開けませんでした",
                "データベース（C:\\Users\\<user>\\<path>）を開けませんでした",
            ),
            (
                "C:\\Users\\山田 太郎 と D:\\仕事\\a.docx",
                "C:\\Users\\<user> D:\\<path>",
            ),
            (
                "C:\\Users\\やまだ たろう と D:\\仕事\\a.docx",
                "C:\\Users\\<user> D:\\<path>",
            ),
            (
                "C:\\Users\\o'brien\\Documents\\顧客\\x",
                "C:\\Users\\<user>\\<path>",
            ),
            (
                "C:\\Users\\taro\\OneDrive - 株式会社ABC",
                "C:\\Users\\<user>\\<path>",
            ),
            (
                "C:\\Users\\taro\\OneDrive - 株式会社ABC を開けません",
                "C:\\Users\\<user>\\<path> を開けません",
            ),
            (
                "（D:\\顧客\\ABC 商事）と重なります",
                "（D:\\<path>）と重なります",
            ),
            ("D:\\顧客\\ABC 商事: 失敗", "D:\\<path>: 失敗"),
            ("D:\\顧客\\a.docx を開けません", "D:\\<path> を開けません"),
            ("D:\\顧客\\案件 を開けません。", "D:\\<path> を開けません。"),
            (
                "D:\\顧客\\a.docx を開けません 1/2",
                "D:\\<path> を開けません 1/2",
            ),
            (
                "D:\\顧客\\案件 を開けません。マイク/スピーカー",
                "D:\\<path> を開けません。マイク/スピーカー",
            ),
            ("D:\\顧客\\a.docx access denied", "D:\\<path> access denied"),
            (
                "C:\\Users\\taro: アクセスが拒否されました。 (os error 5)",
                "C:\\Users\\<user>: アクセスが拒否されました。 (os error 5)",
            ),
        ];
        for (sample, expected) in cases {
            let once = sanitize_text(sample);
            assert_eq!(once, expected, "{sample}");
            assert_eq!(sanitize_text(&once), once, "{sample} -> {once}");
        }
    }

    /// パスを含む失敗の文を書いても、利用者名より下のフォルダ名と別のドライブのパスはログに残らない。
    /// 伏せた箇所は `<user>` と `<path>` で分かる。
    // [LOG-008][LOG-009]
    #[test]
    fn a_command_error_that_contains_a_local_path_is_masked_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let message = r"すでに追加してあるフォルダ（D:\顧客\案件）と重なります。データベース（C:\Users\taro\AppData\Roaming\dev.kiroscribe.desktop\kiroscribe.db）を開けませんでした";
        log.write(
            Level::Error,
            Source::Ui,
            "ui.command_failed",
            json!({ "command": "add_search_folder", "message": message }),
        );
        let written = fs::read_to_string(&log.files()[0]).unwrap();
        assert!(
            !written.contains("顧客") && !written.contains("案件"),
            "{written}"
        );
        assert!(
            !written.contains("taro")
                && !written.contains("kiroscribe.db")
                && !written.contains("AppData"),
            "{written}"
        );
        assert!(
            written.contains("<user>") && written.contains("<path>"),
            "{written}"
        );
        assert!(written.contains("add_search_folder"), "{written}");
    }

    #[test]
    fn log_file_names_round_trip() {
        let day = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        assert_eq!(file_name(day), "kiroscribe-20260105.log");
        assert_eq!(day_of("kiroscribe-20260105.log"), Some(day));
        assert_eq!(day_of("kiroscribe-2026015.log"), None);
        assert_eq!(day_of("other-20260105.log"), None);
        assert!(valid_event_name("meeting.check"));
        assert!(!valid_event_name("Meeting check"));
    }

    /// 記録の件数が多い `meeting.check` でも、マイクの許可、Start か Stop が変わった記録、
    /// 録音セッションの名前・状態・件数・時刻は、ログのファイルと提出の zip の両方に残る。
    /// 会議の検出の記録に書いた Start と Stop も、zip に残る。
    /// 利用者の名前を含むパスは残らない。
    // [LOG-005][LOG-009][LOG-011][MTG-059]
    #[test]
    fn mic_diagnostics_survive_the_log_file_and_the_bundle() {
        use std::io::{Cursor, Read};

        use crate::debug_bundle::{build_bundle, BundleInput, Environment, LOG_DIR, MEETING_RECORD};
        use crate::meeting_record::MeetingRecorder;
        use crate::meetings::{MicUser, Observation};
        use crate::mic_store::{
            capture_report, usage_fields, CaptureSample, ConsentToken, MicChanges, MicConsent,
            MicEntry, MicStore, UsageLog,
        };

        let names = [
            "slack.exe",
            "discord.exe",
            "zoom.exe",
            "chrome.exe",
            "msedge.exe",
            "ms-teams.exe",
        ];
        let mut entries = Vec::new();
        for index in 0..24 {
            entries.push(MicEntry {
                id: format!(
                    r"C:\Users\山田 太郎\AppData\Local\app{index}\{}",
                    names[index % names.len()]
                ),
                last_start: 50 + index as u64,
                last_stop: Some(if index % 5 == 0 { 0 } else { 80 + index as u64 }),
            });
        }
        entries.push(MicEntry {
            id: r"C:\Users\山田 太郎\AppData\Local\VoiceHost\voicehost.exe".into(),
            last_start: 30,
            last_stop: Some(40),
        });
        let current = MicStore {
            opened: true,
            entries,
        };
        let mut changes = MicChanges::default();
        changes.observe(&MicStore {
            opened: true,
            entries: vec![],
        });
        changes.observe(&current);
        let (changed_total, changed) = changes.changed_entries(&current);
        assert!(changed_total > 8, "一覧を 8 件に切る前の件数");
        let consent = MicConsent {
            hkcu: ConsentToken::Allow,
            hkcu_non_packaged: ConsentToken::Deny,
            hklm: ConsentToken::Absent,
            hklm_non_packaged: ConsentToken::Unreadable,
        };
        let capture = capture_report(
            &[
                CaptureSample {
                    process: r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe".into(),
                    pid: Some(9),
                    state: 1,
                },
                CaptureSample {
                    process: r"C:\Users\山田 太郎\AppData\Local\Discord\Discord.exe".into(),
                    pid: Some(10),
                    state: 1,
                },
                CaptureSample {
                    process: "audacity.exe".into(),
                    pid: Some(3),
                    state: 0,
                },
                CaptureSample {
                    process: String::new(),
                    pid: Some(4),
                    state: 2,
                },
                CaptureSample {
                    process: "x".into(),
                    pid: None,
                    state: 9,
                },
                CaptureSample {
                    process: "audiodg.exe".into(),
                    pid: Some(0),
                    state: 0,
                },
            ],
            false,
            false,
        );
        let usage = usage_fields(UsageLog {
            store: Some(&current),
            now_ms: Some(1_700_000_000_000),
            changed: &changed,
            changed_total,
            consent: Some(&consent),
            capture: Some(&capture),
        });
        let mut fields = json!({
            "micInUse": [],
            "verdict": "noMicUse",
            "why": "マイクを使っているアプリがない",
            "app": null,
            "phase": "idle",
            "phaseApp": null,
            "browser": {
                "processes": [{
                    "exe": "chrome.exe",
                    "pid": 1,
                    "startedAt": "2026-12-02T00:00:00.000Z",
                    "helloVersion": "0.5.2"
                }]
            },
            "slack": {
                "mode": "log",
                "reason": null,
                "lineKind": "huddleState",
                "lineAt": "2026-12-02T00:00:00.000Z",
                "huddleState": "idle",
                "room": "join",
                "slackRunningBeforeJoin": false
            },
            "changed": true
        });
        for (key, value) in usage.as_object().unwrap() {
            fields[key] = value.clone();
        }
        assert!(
            count_values(&fields) > 64,
            "0.5.2 で診断の欄が空になったときと同じく、値の数が 64 を超える量にする"
        );

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.write(Level::Info, Source::App, "meeting.check", fields);
        let log_path = log.files()[0].clone();
        let written = fs::read_to_string(&log_path).unwrap();
        assert!(!written.contains("山田") && !written.contains("Users"), "{written}");
        let line: Value = serde_json::from_str(written.lines().next().unwrap()).unwrap();
        assert_diagnostics(&line["fields"]);

        let mut recorder = MeetingRecorder::default();
        let recorded = MicStore {
            opened: true,
            entries: vec![MicEntry {
                id: r"C:\Program Files\Discord\Discord.exe".into(),
                last_start: 111,
                last_stop: Some(0),
            }],
        };
        recorder.record_with_store(
            1_700_000_000_000,
            &Observation {
                mic_users: vec![MicUser {
                    id: r"C:\Program Files\Discord\Discord.exe".into(),
                    in_use: true,
                }],
                ..Observation::default()
            },
            None,
            Some(&recorded),
        );
        let record = recorder.export("0.5.2", None);
        let environment = Environment {
            app_version: "0.5.2".into(),
            os: "test".into(),
            os_build: None,
            arch: "x86_64".into(),
            created_at: "2026-12-02T07:26:00+09:00".into(),
            verbose_until: None,
            settings: None,
        };
        let (zip_bytes, names) = build_bundle(&BundleInput {
            log_files: &[log_path],
            environment: &environment,
            meeting_record: &record,
        })
        .unwrap();
        assert!(names.iter().any(|name| name.starts_with(&format!("{LOG_DIR}/"))));
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut zipped_log = String::new();
        archive
            .by_name(names.iter().find(|name| name.starts_with(&format!("{LOG_DIR}/"))).unwrap())
            .unwrap()
            .read_to_string(&mut zipped_log)
            .unwrap();
        let zipped_line: Value = serde_json::from_str(zipped_log.lines().next().unwrap()).unwrap();
        assert_diagnostics(&zipped_line["fields"]);
        assert!(!zipped_log.contains("山田") && !zipped_log.contains("Users"), "{zipped_log}");

        let mut record_text = String::new();
        archive
            .by_name(MEETING_RECORD)
            .unwrap()
            .read_to_string(&mut record_text)
            .unwrap();
        let stored: Value = serde_json::from_str(&record_text).unwrap();
        let users = stored["entries"][0]["signals"]["microphone"]["users"]
            .as_array()
            .unwrap();
        let discord = users
            .iter()
            .find(|user| user["app"] == "discord.exe")
            .expect("実行ファイルの名前");
        assert_eq!(discord["start"], "111");
        assert_eq!(discord["stop"], "0");
        assert!(!record_text.contains("Program Files") && !record_text.contains("山田"), "{record_text}");
    }

    fn assert_diagnostics(fields: &Value) {
        for key in ["hkcu", "hkcuNonPackaged", "hklm", "hklmNonPackaged"] {
            assert!(
                fields["micConsent"][key].as_str().is_some_and(|text| !text.is_empty()),
                "{key} が空: {fields}"
            );
        }
        assert!(fields["micStore"]["changedTotal"].as_u64().unwrap() > 8);
        let changed = fields["micStore"]["changed"].as_array().expect("changed");
        assert!(!changed.is_empty());
        assert!(
            changed.iter().any(|row| {
                row["name"] == "discord.exe"
                    && row["location"].as_str().is_some_and(|text| !text.is_empty())
                    && row["start"].as_str().is_some_and(|text| !text.is_empty())
                    && row["stop"].as_str().is_some_and(|text| !text.is_empty())
            }),
            "変わった記録の名前と時刻が残る: {}",
            fields["micStore"]["changed"]
        );
        let sessions = fields["captureSessions"]["sessions"].as_array().expect("sessions");
        assert!(!sessions.is_empty());
        assert!(
            sessions.iter().any(|row| {
                row["name"] == "discord.exe"
                    && row["state"] == "active"
                    && row["count"].as_u64() == Some(2)
            }),
            "録音セッションの名前と状態と件数が残る: {}",
            fields["captureSessions"]["sessions"]
        );
        assert!(fields["captureSessions"]["total"].as_u64().unwrap() >= 6);
        let entries = fields["micStore"]["entries"].as_array().expect("entries");
        assert!(entries.len() >= 24, "{}", entries.len());
        assert!(entries.iter().all(|row| {
            row["name"].as_str().is_some_and(|name| name.ends_with(".exe"))
                && row["start"].as_str().is_some_and(|start| !start.is_empty())
        }));
    }

    /// 調べるたびに変わる経過秒と、拡張機能の通知の時刻だけでは、ログに残る形は変わらない。
    /// 録音セッションの名前が変わったときは、値が多くても残った形が変わる。
    // [LOG-005][LOG-009]
    #[test]
    fn stable_fields_ignore_elapsed_time_and_keep_session_names() {
        let mut fields = json!({
            "confirmingMs": 10,
            "changed": false,
            "micStore": {
                "entries": [{
                    "name": "slack.exe",
                    "start": "1",
                    "stop": "2",
                    "sinceStartSec": 3,
                    "sinceStopSec": 4
                }]
            },
            "captureSessions": {
                "sessions": [{ "name": "discord.exe", "state": "active", "count": 1 }]
            },
            "browser": {
                "processes": [{
                    "exe": "chrome.exe",
                    "tabs": [{ "frames": [{ "host": "meet.google.com", "notifiedAtMs": 1 }] }]
                }]
            }
        });
        let before = stable_fields(&sanitize_value(fields.clone()));
        fields["confirmingMs"] = json!(999);
        fields["changed"] = json!(true);
        fields["micStore"]["entries"][0]["sinceStartSec"] = json!(50);
        fields["micStore"]["entries"][0]["sinceStopSec"] = json!(40);
        fields["browser"]["processes"][0]["tabs"][0]["frames"][0]["notifiedAtMs"] = json!(5_001);
        assert_eq!(stable_fields(&sanitize_value(fields.clone())), before);
        fields["captureSessions"]["sessions"][0]["name"] = json!("other.exe");
        let after = stable_fields(&sanitize_value(fields));
        assert_ne!(after, before);
        assert_eq!(after["captureSessions"]["sessions"][0]["name"], "other.exe");
    }
}
