//! 拡張機能の ID。正は `browser-extension/manifest.json`。

use std::sync::OnceLock;

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::HostError;

const MANIFEST: &str = include_str!("../../../browser-extension/manifest.json");

#[derive(Debug)]
struct Ids {
    chromium: String,
    firefox: String,
}

pub fn chromium_extension_id() -> &'static str {
    ids().chromium.as_str()
}

pub fn firefox_extension_id() -> &'static str {
    ids().firefox.as_str()
}

fn ids() -> &'static Ids {
    static IDS: OnceLock<Ids> = OnceLock::new();
    IDS.get_or_init(|| {
        parse_manifest(MANIFEST).expect("browser-extension/manifest.json を読めません")
    })
}

fn parse_manifest(text: &str) -> Result<Ids, HostError> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| {
        HostError::with_codes(
            "buildManifest",
            "invalidData",
            "拡張機能のマニフェストが JSON ではありません",
        )
    })?;
    let key = value
        .get("key")
        .and_then(|key| key.as_str())
        .ok_or_else(|| {
            HostError::with_codes(
                "buildManifest",
                "invalidData",
                "拡張機能の key がありません",
            )
        })?;
    let firefox = value
        .pointer("/browser_specific_settings/gecko/id")
        .and_then(|id| id.as_str())
        .ok_or_else(|| {
            HostError::with_codes(
                "buildManifest",
                "invalidData",
                "Firefox 系の拡張機能の ID がありません",
            )
        })?;
    Ok(Ids {
        chromium: chromium_id_from_key(key)?,
        firefox: firefox.to_string(),
    })
}

/// Chromium 系の拡張機能の ID。
/// 公開鍵（SubjectPublicKeyInfo）の SHA-256 の先頭 16 バイトを、a から p の文字にする。
pub fn chromium_id_from_key(key: &str) -> Result<String, HostError> {
    let der = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .map_err(|_| {
            HostError::with_codes(
                "buildManifest",
                "invalidData",
                "拡張機能の key を読めません",
            )
        })?;
    let digest = Sha256::digest(der);
    let alphabet = b"abcdefghijklmnop";
    let mut id = String::with_capacity(32);
    for byte in &digest[..16] {
        id.push(alphabet[(byte >> 4) as usize] as char);
        id.push(alphabet[(byte & 0x0f) as usize] as char);
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chromium_id_comes_from_the_manifest_key() {
        assert_eq!(chromium_extension_id(), "ldlikfibapfckllmljjnjomcjpjhiilh");
        assert_eq!(firefox_extension_id(), "meeting-signals@kiroscribe.invalid");
    }

    #[test]
    fn extension_manifest_has_a_version() {
        let manifest: serde_json::Value = serde_json::from_str(MANIFEST).unwrap();
        let version = manifest["version"].as_str().unwrap_or("").trim();
        assert!(!version.is_empty());
    }

    #[test]
    fn data_dir_matches_the_app_identifier() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../../src-tauri/tauri.conf.json")).unwrap();
        assert_eq!(config["identifier"], crate::DATA_DIR);
    }

    #[test]
    fn manifest_parse_errors_report_build_manifest_codes() {
        let not_json = parse_manifest("{").unwrap_err();
        assert_eq!(not_json.log_codes(), ("buildManifest", "invalidData"));

        let missing_key =
            parse_manifest(r#"{"browser_specific_settings":{"gecko":{"id":"a@b"}}}"#).unwrap_err();
        assert_eq!(missing_key.log_codes(), ("buildManifest", "invalidData"));

        let missing_firefox = parse_manifest(r#"{"key":"AAAA"}"#).unwrap_err();
        assert_eq!(
            missing_firefox.log_codes(),
            ("buildManifest", "invalidData")
        );

        let invalid_key = chromium_id_from_key("%%%not-base64%%%").unwrap_err();
        assert_eq!(invalid_key.log_codes(), ("buildManifest", "invalidData"));
    }
}
