//! 更新の記述（`update-statement/1`）を、ML-DSA-65（FIPS 204）で検証する。
//!
//! 署名を確かめてから本文を読む。照合の条件は呼び出し側の定数で決まり、配布先の情報では変えられない。

pub mod limited_fetch;

use aws_lc_rs::{
    digest::{digest, SHA512},
    signature::{UnparsedPublicKey, ML_DSA_65},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use semver::Version;
use serde_json::Value;

/// `latest.json` の大きさの上限。公開する側の検査も同じ値を使う。
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// 配布物の大きさの上限。
pub const MAX_ARTIFACT_BYTES: u64 = 200 * 1024 * 1024;
/// ML-DSA-65 の公開鍵の長さ。
pub const PUBLIC_KEY_BYTES: usize = 1952;

const FORMAT: &str = "update-statement/1";
const FIELDS: [&str; 9] = [
    "product", "channel", "version", "build", "os", "arch", "kind", "size", "sha512",
];
const MAX_STATEMENT_BYTES: usize = 1024;
const MAX_VERSION_LENGTH: usize = 64;
const MAX_SIGNATURES: usize = 3;
const SIGNATURE_BYTES: usize = 3309;

/// 断った理由。記録と表示には、この種類だけを使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `mldsa65` が無い、または base64・個数・長さが正しくない。
    Envelope,
    /// 埋め込んだ公開鍵のどれでも確かめられない。
    Signature,
    /// 署名は正しいが、この版が読める形式ではない。
    Format,
    Product,
    Channel,
    Target,
    /// 更新の情報が示す版と違う。
    VersionMismatch,
    NotNewer,
    Size,
    /// ダウンロードした配布物の大きさか SHA-512 が違う。
    Artifact,
}

/// アプリに埋め込む条件。
pub struct Policy {
    pub product: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    pub kind: &'static str,
    pub max_size: u64,
    /// どれか1本で合格すればよい。空なら、すべての更新を断る。
    pub public_keys: Vec<Vec<u8>>,
}

/// 検証に合格した記述。[`Policy::verify`] だけが返す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    raw: Vec<u8>,
    version: Version,
    size: u64,
    sha512: String,
}

impl Statement {
    pub fn version(&self) -> &Version {
        &self.version
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    /// 配布物のバイト列が、この記述のものか。
    pub fn check_artifact(&self, bytes: &[u8]) -> Result<(), Refusal> {
        let same = u64::try_from(bytes.len()) == Ok(self.size)
            && hex(digest(&SHA512, bytes).as_ref()) == self.sha512;
        same.then_some(()).ok_or(Refusal::Artifact)
    }
}

impl Policy {
    /// 更新の候補を検証する。
    ///
    /// `mldsa65` と `announced`（候補の版の文字列）は、同じ `latest.json` から取る。`current` は今の版。
    /// 新しさは、更新のプラグインと同じ [`Version`] の順序で比べる。
    pub fn verify(
        &self,
        mldsa65: Option<&Value>,
        announced: &str,
        current: &Version,
    ) -> Result<Statement, Refusal> {
        self.open(mldsa65, announced, Some(current))
    }

    /// 今と同じ版の `latest.json` で、この実行ファイルの公開鍵と検証処理が働くかを調べる。
    /// 結果は記録だけに使う。インストールに使える値は返さない。
    pub fn inspect(&self, mldsa65: Option<&Value>, current: &Version) -> Result<(), Refusal> {
        self.open(mldsa65, &current.to_string(), None).map(|_| ())
    }

    fn open(
        &self,
        mldsa65: Option<&Value>,
        announced: &str,
        newer_than: Option<&Version>,
    ) -> Result<Statement, Refusal> {
        let (raw, signatures) = envelope(mldsa65).ok_or(Refusal::Envelope)?;
        let signed = signatures.iter().any(|signature| {
            self.public_keys.iter().any(|key| {
                UnparsedPublicKey::new(&ML_DSA_65, key)
                    .verify(&raw, signature)
                    .is_ok()
            })
        });
        if !signed {
            return Err(Refusal::Signature);
        }
        let [product, channel, version, build, os, arch, kind, size, sha512] =
            parse(&raw).ok_or(Refusal::Format)?;
        let size = number(size).ok_or(Refusal::Format)?;
        if product != self.product {
            return Err(Refusal::Product);
        }
        if channel != "stable" {
            return Err(Refusal::Channel);
        }
        if (os, arch, kind) != (self.os, self.arch, self.kind) {
            return Err(Refusal::Target);
        }
        // デスクトップのビルド番号は 0 に固定している。
        if version != announced || build != "0" {
            return Err(Refusal::VersionMismatch);
        }
        let version = parse_version(version).ok_or(Refusal::Format)?;
        if newer_than.is_some_and(|current| version <= *current) {
            return Err(Refusal::NotNewer);
        }
        if size > self.max_size {
            return Err(Refusal::Size);
        }
        let sha512 = sha512.to_owned();
        Ok(Statement {
            raw,
            version,
            size,
            sha512,
        })
    }
}

/// 公開鍵のファイル（base64 の1行）を読む。末尾の改行は、LF でも CRLF でもよい。
pub fn public_key(text: &str) -> Option<Vec<u8>> {
    STANDARD
        .decode(text.trim_end())
        .ok()
        .filter(|raw| raw.len() == PUBLIC_KEY_BYTES)
}

fn envelope(value: Option<&Value>) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    let value = value?;
    // `STANDARD` は、末尾の `=` の過不足・空白・改行・余りのビットを断る。
    let raw = STANDARD.decode(value.get("statement")?.as_str()?).ok()?;
    let list = value.get("signatures")?.as_array()?;
    if raw.is_empty()
        || raw.len() > MAX_STATEMENT_BYTES
        || list.is_empty()
        || list.len() > MAX_SIGNATURES
    {
        return None;
    }
    let signatures = list
        .iter()
        .map(|item| {
            STANDARD
                .decode(item.as_str()?)
                .ok()
                .filter(|bytes| bytes.len() == SIGNATURE_BYTES)
        })
        .collect::<Option<Vec<_>>>()?;
    Some((raw, signatures))
}

/// 10 行を、決めた順番と規則のとおりに読む。1 文字でも違えば `None`。
fn parse(raw: &[u8]) -> Option<[&str; 9]> {
    if !raw
        .iter()
        .all(|&byte| byte == b'\n' || (0x20..=0x7e).contains(&byte))
    {
        return None;
    }
    let mut lines = std::str::from_utf8(raw)
        .ok()?
        .strip_suffix('\n')?
        .split('\n');
    if lines.next()? != FORMAT {
        return None;
    }
    let mut values = [""; 9];
    for (value, field) in values.iter_mut().zip(FIELDS) {
        *value = lines.next()?.strip_prefix(field)?.strip_prefix('=')?;
    }
    let [product, channel, version, build, os, arch, kind, size, sha512] = values;
    let valid = lines.next().is_none()
        && [product, channel, os, arch, kind]
            .iter()
            .all(|text| is_word(text))
        && parse_version(version).is_some()
        && number(build).is_some()
        && number(size).is_some_and(|size| size > 0)
        && sha512.len() == 128
        && sha512
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    valid.then_some(values)
}

fn is_word(text: &str) -> bool {
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    text.len() <= 32
        && text.bytes().next().is_some_and(alphanumeric)
        && text
            .bytes()
            .all(|byte| alphanumeric(byte) || byte == b'-' || byte == b'_')
}

/// 10 桁までの整数。符号と、先頭の余分な 0 を断る。
fn number(text: &str) -> Option<u64> {
    let canonical = !text.is_empty()
        && text.len() <= 10
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    canonical.then(|| text.parse().ok()).flatten()
}

/// SemVer 2.0.0 の `x.y.z` か `x.y.z-<プレリリース>`。ビルド情報（`+`）は断る。
fn parse_version(text: &str) -> Option<Version> {
    let version = Version::parse(text).ok()?;
    let valid = text.len() <= MAX_VERSION_LENGTH
        && version.build.is_empty()
        && [version.major, version.minor, version.patch]
            .iter()
            .all(|part| *part <= 999_999_999);
    valid.then_some(version)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                DIGITS[usize::from(byte >> 4)],
                DIGITS[usize::from(byte & 15)],
            ]
        })
        .map(char::from)
        .collect()
}
