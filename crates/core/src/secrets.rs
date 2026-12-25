//! API キーの保存。
//!
//! Windows では「Windows 資格情報マネージャー」に保存し、平文ファイルには残さない。
//! Windows 以外（開発用の Linux など）は対象外プラットフォームのため、アプリデータフォルダの
//! ファイル（Unix では 0600）に保存する簡易実装で代替する。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::settings::{
    custom_base_url_origin, normalize_custom_base_url, Settings, TranscriptionProvider,
    MSG_INVALID_CUSTOM_URL,
};

/// 資格情報マネージャー上のサービス名。
pub const SERVICE_NAME: &str = "Kiroscribe";

/// 改名前（Kiroku）のサービス名。旧アプリで保存したキーの引き継ぎにだけ使う。
pub const LEGACY_SERVICE_NAME: &str = "Kiroku";

/// 「その他（OpenAI 互換）」で接続先 URL を保存する前にキーを保存しようとしたときの文。
pub const MSG_SAVE_CUSTOM_URL_FIRST: &str =
    "接続先 URL を保存してから、OpenAI 互換 API のキーを保存してください";

/// Windows 以外で使うファイルの名前（アプリデータフォルダの直下）。
#[cfg(any(not(windows), feature = "e2e"))]
const SECRETS_FILE: &str = "secrets.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// 文字起こし（OpenAI）
    OpenAi,
    /// 文字起こし（OpenRouter）
    OpenRouter,
    /// 文字起こし（その他・OpenAI 互換 API）
    Custom,
    /// 議事録生成・チャット・会議の相棒（Anthropic / Claude）
    Anthropic,
}

impl Provider {
    pub const ALL: [Provider; 4] = [
        Provider::OpenAi,
        Provider::OpenRouter,
        Provider::Custom,
        Provider::Anthropic,
    ];

    /// 旧アプリ（Kiroku）から引き継ぐ対象の区分。
    const LEGACY_ALL: [Provider; 2] = [Provider::OpenAi, Provider::Anthropic];

    /// 資格情報マネージャー上のアカウント名。
    pub fn account(self) -> &'static str {
        match self {
            Provider::OpenAi => "openai-api-key",
            Provider::OpenRouter => "openrouter-api-key",
            Provider::Custom => "custom-transcription-api-key",
            Provider::Anthropic => "anthropic-api-key",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Provider::OpenAi => "OpenAI",
            Provider::OpenRouter => "OpenRouter",
            Provider::Custom => "OpenAI 互換 API",
            Provider::Anthropic => "Anthropic",
        }
    }
}

pub trait SecretStore: Send + Sync {
    fn get(&self, provider: Provider) -> Result<Option<String>>;
    fn set(&self, provider: Provider, value: &str) -> Result<()>;
    fn delete(&self, provider: Provider) -> Result<()>;
    /// 保存先の説明（設定画面に表示する）。
    fn description(&self) -> &'static str;
}

/// 「その他（OpenAI 互換）」のキーと、そのキーを結び付けたオリジン（`https://<ホスト>[:<ポート>]`）。
/// 資格情報ストア内に一体で保存し、別のホストへ誤って送られることを防ぐ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BoundCustomSecret {
    origin: String,
    key: String,
}

fn get_bound_custom_secret(store: &dyn SecretStore) -> Result<Option<BoundCustomSecret>> {
    let Some(raw) = store.get(Provider::Custom)? else {
        return Ok(None);
    };
    let Ok(bound) = serde_json::from_str::<BoundCustomSecret>(&raw) else {
        return Ok(None);
    };
    if bound.origin.trim().is_empty() || bound.key.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(bound))
}

/// 画面に返すのは「設定済みかどうか」だけで、キーの値そのものは返さない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyStatus {
    pub openai: bool,
    pub openrouter: bool,
    pub custom: bool,
    pub anthropic: bool,
    pub storage: String,
}

pub fn api_key_status(store: &dyn SecretStore) -> Result<ApiKeyStatus> {
    Ok(ApiKeyStatus {
        openai: store.get(Provider::OpenAi)?.is_some(),
        openrouter: store.get(Provider::OpenRouter)?.is_some(),
        custom: get_bound_custom_secret(store)?.is_some(),
        anthropic: store.get(Provider::Anthropic)?.is_some(),
        storage: store.description().to_string(),
    })
}

/// 保存済みの「その他（OpenAI 互換）」URL のオリジンに一致するキーがあるかも含めて状態を返す。
pub fn api_key_status_for_origin(
    store: &dyn SecretStore,
    custom_origin: Option<&str>,
) -> Result<ApiKeyStatus> {
    let custom = match custom_origin {
        Some(origin) => get_bound_custom_secret(store)?.is_some_and(|bound| bound.origin == origin),
        None => false,
    };
    Ok(ApiKeyStatus {
        openai: store.get(Provider::OpenAi)?.is_some(),
        openrouter: store.get(Provider::OpenRouter)?.is_some(),
        custom,
        anthropic: store.get(Provider::Anthropic)?.is_some(),
        storage: store.description().to_string(),
    })
}

/// キーを保存する。前後の空白を除き、空文字なら削除扱いにする。
pub fn set_api_key(store: &dyn SecretStore, provider: Provider, value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        store.delete(provider)
    } else {
        store.set(provider, value)
    }
}

/// 「その他（OpenAI 互換）」のキーを、接続先 URL のオリジンに結び付けて保存する。
/// 空文字なら削除扱いにする。
pub fn set_custom_api_key(store: &dyn SecretStore, origin: &str, value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        return store.delete(Provider::Custom);
    }
    let payload = serde_json::to_string(&BoundCustomSecret {
        origin: origin.to_string(),
        key: value.to_string(),
    })?;
    store.set(Provider::Custom, &payload)
}

/// 「その他（OpenAI 互換）」の保存済みキーが指定オリジンと一致しない場合に削除する。
/// 削除したときは `true` を返す。
pub fn delete_mismatched_custom_api_key(
    store: &dyn SecretStore,
    current_origin: Option<&str>,
) -> Result<bool> {
    let Some(raw) = store.get(Provider::Custom)? else {
        return Ok(false);
    };
    let matches_current = current_origin.is_some_and(|origin| {
        serde_json::from_str::<BoundCustomSecret>(&raw)
            .ok()
            .is_some_and(|bound| !bound.key.trim().is_empty() && bound.origin == origin)
    });
    if matches_current {
        return Ok(false);
    }
    store.delete(Provider::Custom)?;
    Ok(true)
}

/// API 呼び出し前にキーを取り出す。未設定ならユーザ向けのエラーにする。
pub fn require_api_key(store: &dyn SecretStore, provider: Provider) -> Result<String> {
    store
        .get(provider)?
        .filter(|key| !key.is_empty())
        .ok_or(CoreError::MissingApiKey(provider.label()))
}

/// 「その他（OpenAI 互換）」のキーを、指定オリジンと一致する場合だけ取り出す。
pub fn require_custom_api_key(store: &dyn SecretStore, origin: &str) -> Result<String> {
    get_bound_custom_secret(store)?
        .filter(|bound| bound.origin == origin)
        .map(|bound| bound.key)
        .ok_or(CoreError::MissingApiKey(Provider::Custom.label()))
}

/// 選択中の文字起こしの接続先に対応する API キーを取り出す。
/// OpenAI のキーは OpenAI にだけ、OpenRouter のキーは OpenRouter にだけ、
/// 「その他」のキーは結び付けたオリジンにだけ返す（SEC-004）。
pub fn require_transcription_api_key(
    store: &dyn SecretStore,
    settings: &Settings,
) -> Result<String> {
    match settings.transcription_provider {
        TranscriptionProvider::OpenAi => require_api_key(store, Provider::OpenAi),
        TranscriptionProvider::OpenRouter => require_api_key(store, Provider::OpenRouter),
        TranscriptionProvider::Custom => {
            let normalized = normalize_custom_base_url(&settings.transcription_base_url)?;
            let origin = custom_base_url_origin(&normalized)
                .ok_or_else(|| CoreError::Other(MSG_INVALID_CUSTOM_URL.into()))?;
            require_custom_api_key(store, &origin)
        }
    }
}

/// 旧ストアにあって新ストアにないキーを、新ストアへ保存し直す。引き継いだキーの数を返す。
///
/// 新ストアに既にあるキーは上書きしない。旧ストアのキーは消さない。
pub fn migrate_secrets(legacy: &dyn SecretStore, current: &dyn SecretStore) -> Result<usize> {
    let mut migrated = 0;
    for provider in Provider::LEGACY_ALL {
        if current.get(provider)?.is_some() {
            continue;
        }
        if let Some(value) = legacy.get(provider)?.filter(|key| !key.is_empty()) {
            current.set(provider, &value)?;
            migrated += 1;
        }
    }
    Ok(migrated)
}

/// テスト用のメモリ上のストア。
#[derive(Default)]
pub struct MemorySecretStore {
    values: Mutex<HashMap<Provider, String>>,
}

impl SecretStore for MemorySecretStore {
    fn get(&self, provider: Provider) -> Result<Option<String>> {
        Ok(self.values.lock().unwrap().get(&provider).cloned())
    }

    fn set(&self, provider: Provider, value: &str) -> Result<()> {
        self.values
            .lock()
            .unwrap()
            .insert(provider, value.to_string());
        Ok(())
    }

    fn delete(&self, provider: Provider) -> Result<()> {
        self.values.lock().unwrap().remove(&provider);
        Ok(())
    }

    fn description(&self) -> &'static str {
        "メモリ（テスト用）"
    }
}

/// Windows 以外の開発環境向け：JSON ファイルに保存する。
pub struct FileSecretStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileSecretStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn read_all(&self) -> Result<HashMap<Provider, String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(err) => Err(err.into()),
        }
    }

    fn write_all(&self, values: &HashMap<Provider, String>) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&self.path, serde_json::to_vec(values)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

impl SecretStore for FileSecretStore {
    fn get(&self, provider: Provider) -> Result<Option<String>> {
        let _guard = self.lock.lock().unwrap();
        Ok(self.read_all()?.get(&provider).cloned())
    }

    fn set(&self, provider: Provider, value: &str) -> Result<()> {
        let _guard = self.lock.lock().unwrap();
        let mut values = self.read_all()?;
        values.insert(provider, value.to_string());
        self.write_all(&values)
    }

    fn delete(&self, provider: Provider) -> Result<()> {
        let _guard = self.lock.lock().unwrap();
        let mut values = self.read_all()?;
        if values.remove(&provider).is_some() {
            self.write_all(&values)?;
        }
        Ok(())
    }

    fn description(&self) -> &'static str {
        "アプリデータフォルダのファイル（開発用）"
    }
}

#[cfg(windows)]
mod windows_store {
    use std::sync::OnceLock;

    use super::*;

    fn secret_error(err: keyring_core::Error) -> CoreError {
        CoreError::Secret(err.to_string())
    }

    /// Windows 資格情報マネージャーに保存するストア。
    pub struct CredentialManagerStore {
        service: String,
    }

    impl CredentialManagerStore {
        pub fn new() -> Result<Self> {
            Self::with_service(SERVICE_NAME)
        }

        /// サービス名を指定して作る（テストで本物のキーと衝突させないため）。
        pub fn with_service(service: &str) -> Result<Self> {
            static INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
            INIT.get_or_init(|| {
                let store =
                    windows_native_keyring_store::Store::new().map_err(|e| e.to_string())?;
                keyring_core::set_default_store(store);
                Ok(())
            })
            .clone()
            .map_err(CoreError::Secret)?;
            Ok(Self {
                service: service.to_string(),
            })
        }

        fn entry(&self, provider: Provider) -> Result<keyring_core::Entry> {
            keyring_core::Entry::new(&self.service, provider.account()).map_err(secret_error)
        }
    }

    impl SecretStore for CredentialManagerStore {
        fn get(&self, provider: Provider) -> Result<Option<String>> {
            match self.entry(provider)?.get_password() {
                Ok(value) => Ok(Some(value)),
                Err(keyring_core::Error::NoEntry) => Ok(None),
                Err(err) => Err(secret_error(err)),
            }
        }

        fn set(&self, provider: Provider, value: &str) -> Result<()> {
            self.entry(provider)?
                .set_password(value)
                .map_err(secret_error)
        }

        fn delete(&self, provider: Provider) -> Result<()> {
            match self.entry(provider)?.delete_credential() {
                Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
                Err(err) => Err(secret_error(err)),
            }
        }

        fn description(&self) -> &'static str {
            "Windows 資格情報マネージャー"
        }
    }
}

#[cfg(windows)]
pub use windows_store::CredentialManagerStore;

/// 実行環境に応じたストアを返す。`data_dir` は Windows 以外のフォールバック先。
///
/// E2E テスト用のビルド（feature `e2e`）では、Windows でも資格情報マネージャーに触れず、ファイルに保存する。
pub fn platform_store(data_dir: &Path) -> Result<Box<dyn SecretStore>> {
    #[cfg(all(windows, not(feature = "e2e")))]
    {
        let _ = data_dir;
        Ok(Box::new(CredentialManagerStore::new()?))
    }
    #[cfg(any(not(windows), feature = "e2e"))]
    {
        Ok(Box::new(FileSecretStore::new(data_dir.join(SECRETS_FILE))))
    }
}

/// 改名前（Kiroku）のアプリがキーを保存していたストア。
///
/// Windows では資格情報マネージャーの旧サービス名、Windows 以外では旧アプリのデータフォルダのファイル。
/// 旧アプリのデータフォルダを特定できないときは `None`。
pub fn legacy_platform_store(data_dir: &Path) -> Result<Option<Box<dyn SecretStore>>> {
    #[cfg(all(windows, not(feature = "e2e")))]
    {
        let _ = data_dir;
        Ok(Some(Box::new(CredentialManagerStore::with_service(
            LEGACY_SERVICE_NAME,
        )?)))
    }
    #[cfg(any(not(windows), feature = "e2e"))]
    {
        Ok(crate::legacy::legacy_data_dir(data_dir).map(|dir| {
            Box::new(FileSecretStore::new(dir.join(SECRETS_FILE))) as Box<dyn SecretStore>
        }))
    }
}

/// 改名前（Kiroku）のアプリで保存した API キーを、いまのストアへ引き継ぐ。引き継いだキーの数を返す。
pub fn migrate_legacy_api_keys(data_dir: &Path, current: &dyn SecretStore) -> Result<usize> {
    match legacy_platform_store(data_dir)? {
        Some(legacy) => migrate_secrets(legacy.as_ref(), current),
        None => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise(store: &dyn SecretStore) {
        assert_eq!(
            api_key_status(store).unwrap(),
            ApiKeyStatus {
                openai: false,
                openrouter: false,
                custom: false,
                anthropic: false,
                storage: store.description().to_string()
            }
        );
        assert!(matches!(
            require_api_key(store, Provider::Anthropic).unwrap_err(),
            CoreError::MissingApiKey("Anthropic")
        ));

        set_api_key(store, Provider::Anthropic, "  sk-ant-test  ").unwrap();
        assert_eq!(
            require_api_key(store, Provider::Anthropic).unwrap(),
            "sk-ant-test"
        );
        let status = api_key_status(store).unwrap();
        assert!(status.anthropic);
        assert!(!status.openai);

        // 空文字で保存すると削除になる
        set_api_key(store, Provider::Anthropic, "   ").unwrap();
        assert!(!api_key_status(store).unwrap().anthropic);
        // 存在しないキーの削除はエラーにしない
        store.delete(Provider::OpenAi).unwrap();
    }

    // [KEY-001][KEY-002]
    #[test]
    fn memory_store_behaviour() {
        exercise(&MemorySecretStore::default());
    }

    // [KEY-005][KEY-006]
    #[test]
    fn file_store_behaviour_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("secrets.json");
        let store = FileSecretStore::new(path.clone());
        exercise(&store);

        store.set(Provider::OpenAi, "sk-openai").unwrap();
        // 別インスタンスから読める（永続化されている）
        let reopened = FileSecretStore::new(path.clone());
        assert_eq!(
            reopened.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-openai")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    /// 本物の資格情報マネージャーを使う（Windows の CI で実行される）。
    /// 利用者のキーを上書きしないよう、テスト専用のサービス名を使う。
    // [KEY-004]
    #[cfg(windows)]
    #[test]
    fn credential_manager_store_behaviour() {
        let service = format!("Kiroscribe-test-{}", uuid::Uuid::new_v4());
        let store = CredentialManagerStore::with_service(&service).unwrap();
        exercise(&store);
        store.set(Provider::OpenAi, "sk-openai").unwrap();
        assert_eq!(
            store.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-openai")
        );
        store.delete(Provider::OpenAi).unwrap();
        assert_eq!(store.get(Provider::OpenAi).unwrap(), None);
    }

    /// 読み取りは接続先の名前、書き込みは値を資格情報マネージャーの上限より長くして失敗させる。
    // [KEY-007]
    #[cfg(windows)]
    #[test]
    fn credential_manager_failures_are_reported_as_store_errors() {
        let unreadable = CredentialManagerStore::with_service(&"x".repeat(40_000)).unwrap();
        let service = format!("Kiroscribe-test-{}", uuid::Uuid::new_v4());
        let store = CredentialManagerStore::with_service(&service).unwrap();
        for err in [
            unreadable.get(Provider::OpenAi).unwrap_err(),
            store.set(Provider::OpenAi, &"x".repeat(4_000)).unwrap_err(),
        ] {
            assert!(matches!(err, CoreError::Secret(_)), "{err:?}");
            assert!(
                err.to_string().starts_with("資格情報ストアのエラー: "),
                "{err}"
            );
        }
    }

    // [DAT-008]
    #[test]
    fn migrate_copies_only_keys_missing_from_the_current_store() {
        let legacy = MemorySecretStore::default();
        let current = MemorySecretStore::default();
        // 旧にも新にも何もなければ何もしない
        assert_eq!(migrate_secrets(&legacy, &current).unwrap(), 0);
        assert_eq!(current.get(Provider::OpenAi).unwrap(), None);

        legacy.set(Provider::OpenAi, "sk-old-openai").unwrap();
        legacy.set(Provider::Anthropic, "sk-old-anthropic").unwrap();
        // 新ストアに既にあるキーは上書きしない
        current
            .set(Provider::Anthropic, "sk-new-anthropic")
            .unwrap();

        assert_eq!(migrate_secrets(&legacy, &current).unwrap(), 1);
        assert_eq!(
            current.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-old-openai")
        );
        assert_eq!(
            current.get(Provider::Anthropic).unwrap().as_deref(),
            Some("sk-new-anthropic")
        );
        // 旧ストアのキーは消さない
        assert_eq!(
            legacy.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-old-openai")
        );
        // もう一度実行しても、引き継ぐものはない
        assert_eq!(migrate_secrets(&legacy, &current).unwrap(), 0);
    }

    /// Windows 以外: 旧アプリのデータフォルダ（`dev.kiroku.desktop`）のファイルから引き継ぐ。
    // [DAT-008]
    #[cfg(not(windows))]
    #[test]
    fn legacy_api_keys_move_from_the_legacy_data_dir() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("dev.kiroscribe.desktop");
        let legacy_file = root.path().join("dev.kiroku.desktop").join(SECRETS_FILE);
        let current = platform_store(&data_dir).unwrap();

        // 旧アプリのファイルがなければ何もしない（新しいファイルも作らない）
        assert_eq!(
            migrate_legacy_api_keys(&data_dir, current.as_ref()).unwrap(),
            0
        );
        assert!(!data_dir.join(SECRETS_FILE).exists());

        FileSecretStore::new(legacy_file.clone())
            .set(Provider::OpenAi, "sk-old-openai")
            .unwrap();
        assert_eq!(
            migrate_legacy_api_keys(&data_dir, current.as_ref()).unwrap(),
            1
        );
        assert_eq!(
            require_api_key(current.as_ref(), Provider::OpenAi).unwrap(),
            "sk-old-openai"
        );
        assert_eq!(current.get(Provider::Anthropic).unwrap(), None);
        // 旧アプリのファイルは残る
        assert_eq!(
            FileSecretStore::new(legacy_file)
                .get(Provider::OpenAi)
                .unwrap()
                .as_deref(),
            Some("sk-old-openai")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(data_dir.join(SECRETS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    /// 資格情報マネージャーの汎用資格情報を、keyring を通さずに Windows の API で直接読む。
    /// なければ `None`。返すのは（保存の種類、ユーザー名、パスワード）。パスワードは UTF-16 で入っている。
    #[cfg(windows)]
    fn read_generic_credential(target: &str) -> Option<(u32, String, String)> {
        use windows_sys::Win32::Security::Credentials::{
            CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC,
        };
        fn wide_to_string(ptr: *const u16) -> String {
            if ptr.is_null() {
                return String::new();
            }
            let len = (0..).take_while(|&i| unsafe { *ptr.add(i) } != 0).count();
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
        }
        let wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: wide は NUL で終わる文字列。成功したら credential は CredFree で返すまで有効
        if unsafe { CredReadW(wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
            return None;
        }
        let read = unsafe {
            let c = &*credential;
            let blob = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize);
            let utf16: Vec<u16> = blob
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            (
                c.Persist,
                wide_to_string(c.UserName),
                String::from_utf16_lossy(&utf16),
            )
        };
        unsafe { CredFree(credential as *const _) };
        Some(read)
    }

    /// 利用者が「資格情報マネージャー → Windows 資格情報」で見るとおりの汎用資格情報
    /// （インターネットやネットワークのアドレス「<アカウント>.<サービス>」）として保存され、
    /// 別のストア（＝アプリを起動し直したとき）からも読め、削除すると消えることを、Windows の API で直接確かめる。
    /// 本物のキーと衝突しないよう、サービス名だけテスト用にする（製品のサービス名は下のテストで確かめる）。
    // [KEY-004]
    #[cfg(windows)]
    #[test]
    fn keys_are_generic_credentials_in_the_credential_manager() {
        use windows_sys::Win32::Security::Credentials::CRED_PERSIST_ENTERPRISE;

        let service = format!("Kiroscribe-test-{}", uuid::Uuid::new_v4());
        let store = CredentialManagerStore::with_service(&service).unwrap();
        let openai = format!("openai-api-key.{service}");
        let openrouter = format!("openrouter-api-key.{service}");
        let custom = format!("custom-transcription-api-key.{service}");
        let anthropic = format!("anthropic-api-key.{service}");
        assert_eq!(read_generic_credential(&openai), None);

        store.set(Provider::OpenAi, "sk-openai-テスト").unwrap();
        store.set(Provider::OpenRouter, "sk-or-テスト").unwrap();
        set_custom_api_key(&store, "https://stt.example.com", "sk-custom-テスト").unwrap();
        store.set(Provider::Anthropic, "sk-ant-テスト").unwrap();
        let cleanup = || {
            let _ = store.delete(Provider::OpenAi);
            let _ = store.delete(Provider::OpenRouter);
            let _ = store.delete(Provider::Custom);
            let _ = store.delete(Provider::Anthropic);
        };
        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // サインインし直しても残る種類（エンタープライズ）で、アカウント名がユーザー名に入っている
            assert_eq!(
                read_generic_credential(&openai),
                Some((
                    CRED_PERSIST_ENTERPRISE,
                    "openai-api-key".into(),
                    "sk-openai-テスト".into()
                ))
            );
            assert_eq!(
                read_generic_credential(&openrouter),
                Some((
                    CRED_PERSIST_ENTERPRISE,
                    "openrouter-api-key".into(),
                    "sk-or-テスト".into()
                ))
            );
            assert!(read_generic_credential(&custom)
                .is_some_and(|(persist, user, _)| persist == CRED_PERSIST_ENTERPRISE
                    && user == "custom-transcription-api-key"));
            assert_eq!(
                read_generic_credential(&anthropic),
                Some((
                    CRED_PERSIST_ENTERPRISE,
                    "anthropic-api-key".into(),
                    "sk-ant-テスト".into()
                ))
            );
            // アプリを起動し直したのと同じく、新しく作ったストアからも読める
            let reopened = CredentialManagerStore::with_service(&service).unwrap();
            assert_eq!(
                reopened.get(Provider::OpenAi).unwrap().as_deref(),
                Some("sk-openai-テスト")
            );
            assert_eq!(
                reopened.get(Provider::OpenRouter).unwrap().as_deref(),
                Some("sk-or-テスト")
            );
            assert_eq!(
                require_custom_api_key(&reopened, "https://stt.example.com").unwrap(),
                "sk-custom-テスト"
            );
            assert_eq!(
                api_key_status_for_origin(&reopened, Some("https://stt.example.com")).unwrap(),
                ApiKeyStatus {
                    openai: true,
                    openrouter: true,
                    custom: true,
                    anthropic: true,
                    storage: "Windows 資格情報マネージャー".into(),
                }
            );
            // 削除すると、資格情報マネージャーからも消える
            reopened.delete(Provider::OpenAi).unwrap();
            assert_eq!(read_generic_credential(&openai), None);
            assert!(read_generic_credential(&openrouter).is_some());
            assert!(read_generic_credential(&custom).is_some());
            assert!(read_generic_credential(&anthropic).is_some());
        }));
        cleanup();
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
        assert_eq!(read_generic_credential(&openrouter), None);
        assert_eq!(read_generic_credential(&custom), None);
        assert_eq!(read_generic_credential(&anthropic), None);
    }

    /// 製品のビルドは、Windows では資格情報マネージャーに「Kiroscribe」の名前で保存する
    /// （ここでは読み書きしない。名前と保存先の表示だけを確かめる）。
    // [KEY-004]
    #[cfg(all(windows, not(feature = "e2e")))]
    #[test]
    fn the_product_stores_keys_in_the_credential_manager_as_kiroscribe() {
        let dir = tempfile::tempdir().unwrap();
        let store = platform_store(dir.path()).unwrap();
        assert_eq!(store.description(), "Windows 資格情報マネージャー");
        assert_eq!(SERVICE_NAME, "Kiroscribe");
        assert_eq!(Provider::OpenAi.account(), "openai-api-key");
        assert_eq!(Provider::OpenRouter.account(), "openrouter-api-key");
        assert_eq!(Provider::Custom.account(), "custom-transcription-api-key");
        assert_eq!(Provider::Anthropic.account(), "anthropic-api-key");
        assert!(
            !dir.path().join("secrets.json").exists(),
            "キーのファイルを作った"
        );
    }

    /// 本物の資格情報マネージャーで、サービス名をまたぐ引き継ぎを確かめる（Windows の CI で実行される）。
    // [DAT-008]
    #[cfg(windows)]
    #[test]
    fn credential_manager_keys_move_between_services() {
        let id = uuid::Uuid::new_v4();
        let legacy =
            CredentialManagerStore::with_service(&format!("Kiroscribe-test-legacy-{id}")).unwrap();
        let current =
            CredentialManagerStore::with_service(&format!("Kiroscribe-test-{id}")).unwrap();
        legacy.set(Provider::OpenAi, "sk-old-openai").unwrap();

        assert_eq!(migrate_secrets(&legacy, &current).unwrap(), 1);
        assert_eq!(
            current.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-old-openai")
        );
        assert_eq!(current.get(Provider::Anthropic).unwrap(), None);
        assert_eq!(
            legacy.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-old-openai")
        );

        legacy.delete(Provider::OpenAi).unwrap();
        current.delete(Provider::OpenAi).unwrap();
    }

    // [KEY-008][IPC-004]
    #[test]
    fn provider_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&Provider::OpenAi).unwrap(),
            "\"openai\""
        );
        assert_eq!(
            serde_json::to_string(&Provider::OpenRouter).unwrap(),
            "\"openrouter\""
        );
        assert_eq!(
            serde_json::to_string(&Provider::Custom).unwrap(),
            "\"custom\""
        );
        assert_eq!(
            serde_json::from_str::<Provider>("\"anthropic\"").unwrap(),
            Provider::Anthropic
        );
        assert_eq!(
            serde_json::from_str::<Provider>("\"openrouter\"").unwrap(),
            Provider::OpenRouter
        );
        assert_eq!(
            serde_json::from_str::<Provider>("\"custom\"").unwrap(),
            Provider::Custom
        );
        assert_eq!(Provider::OpenAi.account(), "openai-api-key");
        assert_eq!(Provider::OpenRouter.account(), "openrouter-api-key");
        assert_eq!(Provider::Custom.account(), "custom-transcription-api-key");
        assert_eq!(Provider::Anthropic.account(), "anthropic-api-key");
    }

    // [KEY-008][KEY-010][KEY-015][SEC-004]
    #[test]
    fn transcription_keys_are_isolated_and_custom_key_is_bound_to_origin() {
        let store = MemorySecretStore::default();
        set_api_key(&store, Provider::OpenAi, "sk-openai-only").unwrap();
        set_api_key(&store, Provider::OpenRouter, "sk-or-only").unwrap();
        set_custom_api_key(&store, "https://api-a.example.com", "sk-custom-a").unwrap();

        // 各接続先は自分のキーだけを取り出す（OpenAI のキーは他へ渡さない）
        let openai_settings = Settings::default();
        assert_eq!(
            require_transcription_api_key(&store, &openai_settings).unwrap(),
            "sk-openai-only"
        );
        let openrouter_settings = Settings {
            transcription_provider: TranscriptionProvider::OpenRouter,
            transcription_model: "openai/gpt-transcribe".into(),
            ..Default::default()
        };
        assert_eq!(
            require_transcription_api_key(&store, &openrouter_settings).unwrap(),
            "sk-or-only"
        );
        let custom_a = Settings {
            transcription_provider: TranscriptionProvider::Custom,
            transcription_base_url: "https://api-a.example.com/v1".into(),
            transcription_model: "whisper-1".into(),
            ..Default::default()
        };
        assert_eq!(
            require_transcription_api_key(&store, &custom_a).unwrap(),
            "sk-custom-a"
        );

        // 同じホストでパスだけ変えた場合は引き続き使える
        let custom_a_v2 = Settings {
            transcription_base_url: "https://api-a.example.com/v2".into(),
            ..custom_a.clone()
        };
        assert_eq!(
            require_transcription_api_key(&store, &custom_a_v2).unwrap(),
            "sk-custom-a"
        );

        // 別のホスト（または別のポート）では前のホスト用のキーを取り出せない
        for other_url in [
            "https://api-b.example.com/v1",
            "https://api-a.example.com:8443/v1",
        ] {
            let other = Settings {
                transcription_base_url: other_url.into(),
                ..custom_a.clone()
            };
            assert!(matches!(
                require_transcription_api_key(&store, &other).unwrap_err(),
                CoreError::MissingApiKey("OpenAI 互換 API")
            ));
            let status =
                api_key_status_for_origin(&store, custom_base_url_origin(other_url).as_deref())
                    .unwrap();
            assert!(!status.custom, "{other_url}");
            assert!(status.openai);
            assert!(status.openrouter);
        }

        // ホストが変わったときに不一致のキーを削除すると、OpenAI や OpenRouter のキーには影響しない
        assert!(
            !delete_mismatched_custom_api_key(&store, Some("https://api-a.example.com")).unwrap()
        );
        assert!(
            delete_mismatched_custom_api_key(&store, Some("https://api-b.example.com")).unwrap()
        );
        assert_eq!(store.get(Provider::Custom).unwrap(), None);
        assert_eq!(
            store.get(Provider::OpenAi).unwrap().as_deref(),
            Some("sk-openai-only")
        );
        assert_eq!(
            store.get(Provider::OpenRouter).unwrap().as_deref(),
            Some("sk-or-only")
        );

        // OpenRouter のキーを削除しても OpenAI のキーは残る
        set_api_key(&store, Provider::OpenRouter, "").unwrap();
        assert!(matches!(
            require_transcription_api_key(&store, &openrouter_settings).unwrap_err(),
            CoreError::MissingApiKey("OpenRouter")
        ));
        assert_eq!(
            require_transcription_api_key(&store, &openai_settings).unwrap(),
            "sk-openai-only"
        );
    }

    /// 前のホスト用のキーの削除に失敗しても新しいホストへは送らず、次の削除で成功すれば消える。
    // [KEY-015][KEY-016][SEC-004]
    #[test]
    fn failed_custom_key_delete_blocks_new_origin_and_succeeds_on_retry() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FailingDeleteStore {
            inner: MemorySecretStore,
            fail_custom_delete: AtomicBool,
        }

        impl SecretStore for FailingDeleteStore {
            fn get(&self, provider: Provider) -> Result<Option<String>> {
                self.inner.get(provider)
            }
            fn set(&self, provider: Provider, value: &str) -> Result<()> {
                self.inner.set(provider, value)
            }
            fn delete(&self, provider: Provider) -> Result<()> {
                if provider == Provider::Custom && self.fail_custom_delete.load(Ordering::SeqCst) {
                    return Err(CoreError::Secret("削除に失敗しました".into()));
                }
                self.inner.delete(provider)
            }
            fn description(&self) -> &'static str {
                self.inner.description()
            }
        }

        let store = FailingDeleteStore {
            inner: MemorySecretStore::default(),
            fail_custom_delete: AtomicBool::new(true),
        };
        set_custom_api_key(&store, "https://api-a.example.com", "sk-custom-a").unwrap();

        // 別のホスト向けの削除が失敗しても、残ったキーは新しいホストでは取り出せない
        let err = delete_mismatched_custom_api_key(&store, Some("https://api-b.example.com"))
            .unwrap_err();
        assert!(matches!(err, CoreError::Secret(_)), "{err:?}");
        assert!(store.get(Provider::Custom).unwrap().is_some());

        let custom_b = Settings {
            transcription_provider: TranscriptionProvider::Custom,
            transcription_base_url: "https://api-b.example.com/v1".into(),
            transcription_model: "whisper-1".into(),
            ..Default::default()
        };
        assert!(matches!(
            require_transcription_api_key(&store, &custom_b).unwrap_err(),
            CoreError::MissingApiKey("OpenAI 互換 API")
        ));
        assert!(
            !api_key_status_for_origin(&store, Some("https://api-b.example.com"))
                .unwrap()
                .custom
        );

        // 次の削除で障害が解消していれば削除に成功し、その後の呼び出しは何もしない
        store.fail_custom_delete.store(false, Ordering::SeqCst);
        assert!(
            delete_mismatched_custom_api_key(&store, Some("https://api-b.example.com")).unwrap()
        );
        assert_eq!(store.get(Provider::Custom).unwrap(), None);
        assert!(
            !delete_mismatched_custom_api_key(&store, Some("https://api-b.example.com")).unwrap()
        );
    }
}
